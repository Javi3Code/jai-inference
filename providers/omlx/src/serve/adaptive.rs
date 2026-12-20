//! The adaptive overload controller: pressure sampling, EWMA scoring and
//! AIMD adaptation of the limiter's effective limits.

use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::json;

use crate::config::{self, AdaptiveConfig};
use jai_inference_rate_limiter_adapter::RateLimiter;

use super::telemetry::ProxyStats;

/// One host pressure reading, in the shape the controller scores. Every
/// field is optional: `None` means unknown — never zero (the OS_monitor
/// hard rule). `stale` marks a reading served from the sampler's cache
/// after a failed call.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct PressureSample {
    pub(super) gpu_utilization_percent: Option<f64>,
    pub(super) vram_used_percent: Option<f64>,
    pub(super) memory_pressure_level: Option<u32>,
    pub(super) memory_pressure: Option<String>,
    pub(super) swap_used_percent: Option<f64>,
    pub(super) stale: bool,
}

impl PressureSample {
    /// True when the reading carries no host evidence at all: every signal
    /// unknown. The controller treats it as "no evidence" — never as zero
    /// pressure, never as high pressure.
    pub(super) fn is_unknown(&self) -> bool {
        self.gpu_utilization_percent.is_none()
            && self.vram_used_percent.is_none()
            && self.memory_pressure_level.is_none()
            && self.memory_pressure.is_none()
            && self.swap_used_percent.is_none()
    }
}

/// The injectable pressure sampler (S10): one host reading per call. The
/// default implementation shells out to the local OS_monitor JSON binary;
/// tests supply deterministic fakes. The Swift binary is never required at
/// build or test time.
pub(super) trait PressureSampler: Send + Sync {
    fn sample(&self) -> PressureSample;

    /// The resolved binary pathname this sampler shells out to, when it
    /// has one. The /stats `adaptive` section reports it so an operator can
    /// tell "no sampler configured" from "sampler configured but failing".
    /// The default is `None` — the deterministic test fakes have no binary.
    fn bin(&self) -> Option<&str> {
        None
    }
}

/// The injectable clock (S10): the control loop's only time source, so
/// tests advance time deterministically. Milliseconds since an arbitrary
/// epoch; only differences matter.
pub(super) trait Clock: Send + Sync {
    fn now_ms(&self) -> u64;
}

/// The production clock: wall milliseconds since the Unix epoch.
pub(super) struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }
}

/// The default sampler: shells out to the OS_monitor app
/// (`OSMonitorApp --system-stats --json`), parses the one-snapshot JSON
/// (T1 schema) and returns it. Best-effort by contract: any failure —
/// no binary configured, missing binary, non-zero exit, timeout,
/// unparseable output, foreign schema — serves the cached last good
/// reading (marked `stale`) or an all-unknown sample. Unknown is never
/// zero pressure. The bounded wait for one call is `timeout` (S4/T4:
/// `adaptive.sampler_timeout_secs`, default 2 s).
pub(super) struct OSMonitorSampler {
    /// The resolved binary pathname, or `None` when neither
    /// `adaptive.sampler_bin` nor `OMLX_OS_MONITOR_BIN` names one (advisory
    /// R1-002: no machine-specific default). `None` never spawns: every
    /// sample is unknown and the controller stays inert.
    bin: Option<String>,
    /// The bounded wait for one sampler call (S4/T4 config drift).
    timeout: Duration,
    last_good: Mutex<Option<PressureSample>>,
}

impl OSMonitorSampler {
    pub(super) fn new(bin: Option<String>) -> Self {
        Self {
            bin,
            timeout: config::DEFAULT_SAMPLER_TIMEOUT,
            last_good: Mutex::new(None),
        }
    }

    /// Set the bounded wait for one sampler call (S4/T4 config drift).
    pub(super) fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// One best-effort run: spawn, bounded wait, parse. `None` on any
    /// failure — including no configured binary — the caller falls back to
    /// the cache or unknown.
    pub(super) fn run(&self) -> Option<PressureSample> {
        let mut child = Command::new(self.bin.as_deref()?)
            .arg("--system-stats")
            .arg("--json")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .ok()?;
        // Bounded wait on the calling thread: poll until the deadline, then
        // kill. No helper thread, no unbounded block.
        let deadline = Instant::now() + self.timeout;
        loop {
            match child.try_wait().ok()? {
                Some(status) if status.success() => break,
                Some(_) => return None,
                None if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                None => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        let mut stdout = child.stdout.take()?;
        let mut text = String::new();
        std::io::Read::read_to_string(&mut stdout, &mut text).ok()?;
        parse_system_stats_json(&text)
    }
}

impl PressureSampler for OSMonitorSampler {
    fn bin(&self) -> Option<&str> {
        self.bin.as_deref()
    }

    fn sample(&self) -> PressureSample {
        // S12 (F12): the cache lock is never held across `run()` — a slow
        // sampler (up to `adaptive.sampler_timeout_secs`) must not block any
        // other reader of the last good reading, and its run must not extend
        // any lock hold. Snapshot the cache, run unlocked, store after.
        let cached = self
            .last_good
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        match self.run() {
            Some(sample) => {
                *self.last_good.lock().unwrap_or_else(|e| e.into_inner()) = Some(sample.clone());
                sample
            }
            None => cached
                .map(|sample| PressureSample {
                    stale: true,
                    ..sample
                })
                .unwrap_or_default(),
        }
    }
}

/// Resolve the sampler binary: the configured `adaptive.sampler_bin`
/// first, else the `OMLX_OS_MONITOR_BIN` environment override. There is
/// deliberately no machine-specific default (advisory R1-002): with
/// neither set the sampler is unavailable — every sample is unknown and
/// the controller stays inert, never zero pressure and never a startup
/// error. The /stats `adaptive` section reports the resolved pathname
/// (or `null`) together with the sampler health.
pub(super) fn resolve_sampler_bin(configured: Option<String>) -> Option<String> {
    configured
        .or_else(|| std::env::var("OMLX_OS_MONITOR_BIN").ok())
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// Parse one `osmonitor/system-stats` snapshot (T1 schema) into a
/// [`PressureSample`]. Keys are always present in the schema; a null (or
/// missing) key stays `None` — unknown, never 0. A foreign schema or junk
/// is not a reading.
pub(super) fn parse_system_stats_json(text: &str) -> Option<PressureSample> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    if value.get("schema")?.as_str()? != "osmonitor/system-stats" {
        return None;
    }
    let gpu = value.get("gpu");
    let memory = value.get("memory");
    let swap = value.get("swap");
    let number =
        |value: Option<&serde_json::Value>, key: &str| -> Option<f64> { value?.get(key)?.as_f64() };
    let swap_used = number(swap, "used_bytes");
    let swap_total = number(swap, "total_bytes");
    let swap_used_percent = match (swap_used, swap_total) {
        (Some(used), Some(total)) if total > 0.0 => Some(used / total * 100.0),
        _ => None,
    };
    Some(PressureSample {
        gpu_utilization_percent: number(gpu, "utilization_percent"),
        vram_used_percent: number(gpu, "memory_used_percent"),
        memory_pressure_level: memory
            .and_then(|memory| memory.get("pressure_level"))
            .and_then(|level| level.as_u64())
            .map(|level| level as u32),
        memory_pressure: memory
            .and_then(|memory| memory.get("pressure"))
            .and_then(|pressure| pressure.as_str())
            .map(str::to_string),
        swap_used_percent,
        stale: false,
    })
}

/// The bounded [0,1] signals the controller scores, one per input the
/// design names. `None` = unknown: the signal is excluded from the score
/// and its weight renormalizes away — unknown never becomes zero pressure.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct PressureSignals {
    pub(super) gpu: Option<f64>,
    pub(super) vram: Option<f64>,
    pub(super) memory: Option<f64>,
    pub(super) occupancy: Option<f64>,
    pub(super) queue: Option<f64>,
    pub(super) throughput: Option<f64>,
}

/// Build the bounded signals from one host reading plus the proxy's own
/// measurements (limiter occupancy, queue depth, token throughput). The
/// queue is always measurable: an empty queue is a real 0.0, not unknown.
///
/// The references are the configured points (S4/T4) that map the raw
/// readings onto [0,1]: the oldest parked waiter at `queue_wait_ref_ms`
/// (`adaptive.queue_wait_ref_ms`, default 5 s) is full queue pressure;
/// `throughput_ref_tokens_per_s` (`adaptive.throughput_ref_tokens_per_s`,
/// default 1000) completion tokens per second is full throughput pressure.
/// The score's weights (`adaptive.signal_weights`, default
/// [0.25, 0.2, 0.2, 0.2, 0.1, 0.05] in gpu, vram, memory, occupancy, queue,
/// throughput order) live with [`pressure_score`].
pub(super) fn pressure_signals(
    sample: &PressureSample,
    in_use: usize,
    max_concurrent: usize,
    oldest_wait_ms: Option<u64>,
    throughput: Option<f64>,
    queue_wait_ref_ms: f64,
    throughput_ref_tokens_per_s: f64,
) -> PressureSignals {
    let clamp01 = |value: f64| value.clamp(0.0, 1.0);
    // Memory pressure: the level (0 normal, 1 warn, 2 critical) maps onto
    // [0,1]; the word carries the signal when the level is null. A word
    // outside the known set is unknown — None, never a fabricated 0.0
    // (audit L2: unknown never zero).
    let memory = match sample.memory_pressure_level {
        Some(level) => Some(clamp01(level as f64 / 2.0)),
        None => sample
            .memory_pressure
            .as_deref()
            .and_then(|word| match word {
                "critical" => Some(1.0),
                "warn" => Some(0.5),
                _ => None,
            }),
    };
    PressureSignals {
        gpu: sample
            .gpu_utilization_percent
            .map(|percent| clamp01(percent / 100.0)),
        vram: sample
            .vram_used_percent
            .map(|percent| clamp01(percent / 100.0)),
        memory,
        occupancy: if max_concurrent == 0 {
            None
        } else {
            Some(clamp01(in_use as f64 / max_concurrent as f64))
        },
        queue: Some(clamp01(
            oldest_wait_ms.map(|ms| ms as f64).unwrap_or(0.0) / queue_wait_ref_ms,
        )),
        throughput: throughput.map(|rate| clamp01(rate / throughput_ref_tokens_per_s)),
    }
}

/// The weighted score over the signals present, or `None` when every
/// signal is unknown — never zero. The weights are the configured set
/// (S4/T4: `adaptive.signal_weights`, default [0.25, 0.2, 0.2, 0.2, 0.1,
/// 0.05] in gpu, vram, memory, occupancy, queue, throughput order); when a
/// signal is unknown its weight is redistributed over the signals present.
pub(super) fn pressure_score(signals: &PressureSignals, weights: [f64; 6]) -> Option<f64> {
    let values = [
        signals.gpu,
        signals.vram,
        signals.memory,
        signals.occupancy,
        signals.queue,
        signals.throughput,
    ];
    let mut weighted = 0.0;
    let mut weight = 0.0;
    for (value, slot) in values.iter().zip(weights) {
        if let Some(value) = value {
            weighted += slot * value.clamp(0.0, 1.0);
            weight += slot;
        }
    }
    if weight == 0.0 {
        None
    } else {
        Some(weighted / weight)
    }
}

/// The mutable controller state. The effective limits are NOT stored here:
/// the limiter's `Stats` is the source of truth, so an external `set_max_*`
/// call is never overwritten by a stale controller value.
#[derive(Default)]
pub(super) struct ControllerState {
    /// EWMA-smoothed pressure score; `None` until the first scored sample.
    ewma: Option<f64>,
    /// The last raw score, for the /stats section.
    last_raw_score: Option<f64>,
    /// Consecutive samples at or above the extreme threshold.
    extreme_count: u32,
    /// True while admissions are paused at the floor.
    paused: bool,
    /// True while a manual admin pause holds the floor: the control loop
    /// neither adapts nor lifts it until an explicit resume.
    manual_paused: bool,
    /// Wall ms of the last control tick (the interval gate).
    last_run_ms: Option<u64>,
    /// Control ticks executed (scored samples). An unknown sample is no
    /// evidence and does not count.
    ticks: u64,
    /// Baseline for the token-throughput delta: the cumulative completion
    /// total and the wall ms it was read at.
    last_tokens: Option<u64>,
    last_tokens_ms: Option<u64>,
    /// Fresh (non-cached) sampler readings observed so far (advisory
    /// R4-002): a reading is a fresh sample carrying at least one host
    /// signal. 0 means the sampler has never produced a usable reading —
    /// no binary configured, every call failed, or every parse all-unknown.
    /// The /stats sampler-health fields report it.
    sampler_readings: u64,
    /// True when the most recent observed sample was a cached replay — the
    /// most recent sampler call failed and the last good reading served it.
    sampler_stale: bool,
}

/// The adaptive overload controller (S4/T4). See the section comment above
/// for the design contract: EWMA-smoothed bounded signals, AIMD adaptation
/// within floor/ceiling bands, extreme-pressure pause by flooring the
/// limits (never the `set_enforced` kill switch), no thread of its own.
pub(super) struct AdaptiveController {
    config: AdaptiveConfig,
    sampler: Arc<dyn PressureSampler>,
    clock: Arc<dyn Clock>,
    limiter: Arc<RateLimiter>,
    /// The configured limits the bands are built around, read once at
    /// construction (the limiter is built from the config, so at
    /// construction the effective limits ARE the configured ones).
    base_concurrent: usize,
    base_rpm: Option<usize>,
    state: Mutex<ControllerState>,
    /// Non-blocking claim: at most one sample runs at a time; a concurrent
    /// trigger skips instead of queuing.
    sampling: AtomicBool,
}

impl AdaptiveController {
    pub(super) fn new(
        config: &AdaptiveConfig,
        sampler: Arc<dyn PressureSampler>,
        clock: Arc<dyn Clock>,
        limiter: Arc<RateLimiter>,
    ) -> Self {
        let stats = limiter.stats();
        Self {
            config: config.clone(),
            sampler,
            clock,
            limiter,
            base_concurrent: stats.max_concurrent,
            base_rpm: stats.rpm_limit,
            state: Mutex::new(ControllerState::default()),
            sampling: AtomicBool::new(false),
        }
    }

    /// One control-loop trigger, called on every admission and every /stats
    /// scrape. Gated by the interval and a non-blocking claim: within the
    /// interval, or while another thread is already sampling, the call
    /// returns without doing anything. The due tick per interval runs the
    /// sampler on the calling thread (up to `adaptive.sampler_timeout_secs`,
    /// default 2 s), so at
    /// most one admission or /stats scrape per interval can be delayed by
    /// up to ~2 s; opt-in, default off. A disabled controller is inert (S8).
    pub(super) fn tick(&self, stats: &ProxyStats) {
        if !self.config.enabled {
            return;
        }
        let now = self.clock.now_ms();
        let interval_ms = self.config.interval_secs.saturating_mul(1000);
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let due = match state.last_run_ms {
                None => true,
                Some(last) => now.saturating_sub(last) >= interval_ms,
            };
            if !due {
                return;
            }
            // Claim the interval slot before sampling: a failed or unknown
            // sample still consumes it, bounding the sampling rate.
            state.last_run_ms = Some(now);
        }
        // At most one sample at a time; a concurrent trigger skips.
        if self
            .sampling
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let sample = self.sampler.sample();
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            // Sampler health (advisory R4-002): a reading is a fresh sample
            // carrying host evidence. A failed call with no cache (the
            // unknown default) and an all-unknown parse both count as no
            // reading — the controller experiences no evidence either way.
            state.sampler_stale = sample.stale;
            if !sample.stale && !sample.is_unknown() {
                state.sampler_readings += 1;
            }
            self.run(&mut state, &sample, stats);
        }
        self.sampling.store(false, Ordering::Release);
    }

    /// One scored control tick: signals → EWMA → adapt. An all-unknown
    /// sample is no evidence: the score stays null, the EWMA does not move,
    /// and the limits never change (S10: unknown never fabricates high or
    /// low pressure).
    pub(super) fn run(
        &self,
        state: &mut ControllerState,
        sample: &PressureSample,
        stats: &ProxyStats,
    ) {
        // A manual admin pause holds the floor until an explicit resume:
        // the control loop neither adapts nor lifts it on its own.
        if state.manual_paused {
            return;
        }
        if sample.is_unknown() {
            return;
        }
        // The limiter's effective limits are the source of truth.
        let limiter_stats = self.limiter.stats();
        // Token throughput: the delta of the cumulative completion counter
        // since the previous scored tick, over the elapsed wall time.
        let now_ms = state.last_run_ms.unwrap_or(0);
        let completion = stats.cumulative_completion_tokens.load(Ordering::Relaxed);
        let throughput = match (state.last_tokens, state.last_tokens_ms) {
            (Some(last), Some(last_ms)) if now_ms > last_ms => {
                let delta = completion.saturating_sub(last);
                Some(delta as f64 / ((now_ms - last_ms) as f64 / 1000.0))
            }
            _ => None,
        };
        state.last_tokens = Some(completion);
        state.last_tokens_ms = Some(now_ms);

        let signals = pressure_signals(
            sample,
            limiter_stats.active,
            limiter_stats.max_concurrent,
            limiter_stats
                .oldest_wait
                .map(|wait| wait.as_millis() as u64),
            throughput,
            self.config.queue_wait_ref_ms,
            self.config.throughput_ref_tokens_per_s,
        );
        let Some(raw) = pressure_score(&signals, self.config.signal_weights) else {
            return; // every signal unknown: no evidence
        };
        state.last_raw_score = Some(raw);
        state.ewma = Some(match state.ewma {
            None => raw,
            Some(prev) => {
                let alpha = self.config.ewma_alpha.clamp(0.0, 1.0);
                alpha * raw + (1.0 - alpha) * prev
            }
        });
        let ewma = state.ewma.expect("just set");
        state.ticks += 1;

        // Extreme-pressure pause: N consecutive extreme samples floor the
        // limits. The pause is the floor band, NOT the kill switch.
        if ewma >= self.config.extreme_threshold {
            state.extreme_count = state.extreme_count.saturating_add(1);
            if state.extreme_count >= self.config.extreme_samples && !state.paused {
                state.paused = true;
                let rpm = self
                    .limiter
                    .stats()
                    .rpm_limit
                    .map(|_| self.config.pause_rpm.max(1));
                self.apply(1, rpm);
                return;
            }
        } else {
            state.extreme_count = 0;
        }

        if state.paused {
            // Stay paused until the pressure drops below the high
            // threshold, then resume at the floor band.
            if ewma < self.config.high_threshold {
                state.paused = false;
                state.extreme_count = 0;
                self.apply(self.concurrency_floor(), self.rpm_floor());
            }
            return;
        }

        // AIMD within the configured bands: multiplicative decrease when
        // the pressure is high, slow additive increase when it is low,
        // hold in between.
        let current = self.limiter.stats();
        let mut concurrency = current.max_concurrent;
        let mut rpm = current.rpm_limit;
        if ewma >= self.config.high_threshold {
            concurrency =
                ((concurrency as f64 * self.config.concurrency_decrease_factor) as usize).max(1);
            if let Some(current_rpm) = rpm {
                rpm = Some(
                    ((current_rpm as f64 * self.config.concurrency_decrease_factor) as usize)
                        .max(1),
                );
            }
        } else if ewma <= self.config.low_threshold {
            concurrency = concurrency.saturating_add(self.config.concurrency_step);
            if let Some(current_rpm) = rpm {
                rpm = Some(current_rpm.saturating_add(self.config.concurrency_step));
            }
        } else {
            return; // hold
        }
        concurrency = concurrency.clamp(self.concurrency_floor(), self.concurrency_ceiling());
        if let (Some(current_rpm), Some(floor), Some(ceiling)) =
            (rpm, self.rpm_floor(), self.rpm_ceiling())
        {
            rpm = Some(current_rpm.clamp(floor, ceiling));
        }
        self.apply(concurrency, rpm);
    }

    /// Push the effective limits to the limiter, only when they change. The
    /// limiter validates (zero is refused, nothing changes); a refused
    /// value is not retried — the next tick reads the limiter's truth again.
    pub(super) fn apply(&self, concurrency: usize, rpm: Option<usize>) {
        if self.limiter.stats().max_concurrent != concurrency {
            let _ = self.limiter.set_max_concurrent(concurrency.max(1));
        }
        if self.limiter.stats().rpm_limit != rpm {
            let _ = self.limiter.set_max_requests_per_minute(rpm);
        }
    }

    /// The /stats `adaptive` section (additive): the controller's current
    /// state — enabled, the EWMA-smoothed score, the effective limits, the
    /// pause state, the tick count and the sampler health (advisory
    /// R4-002: whether the sampler ever produced a reading and its current
    /// state, so an inert controller is never silent).
    pub(super) fn snapshot_section(&self) -> serde_json::Value {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let limiter_stats = self.limiter.stats();
        let sampler_status = if state.sampler_readings == 0 {
            "unavailable"
        } else if state.sampler_stale {
            "stale"
        } else {
            "ok"
        };
        json!({
            "enabled": true,
            "pressure_score": state.ewma,
            "raw_score": state.last_raw_score,
            "effective_max_concurrent": limiter_stats.max_concurrent,
            "effective_max_requests_per_minute": limiter_stats.rpm_limit,
            "paused": state.paused,
            "consecutive_extreme": state.extreme_count,
            "ticks": state.ticks,
            // Sampler health (advisory R4-002), additive after the
            // pre-existing fields: `sampler_bin` the resolved pathname
            // (`null` when neither `adaptive.sampler_bin` nor
            // `OMLX_OS_MONITOR_BIN` names one — advisory R1-002 removed
            // the machine-specific default), `sampler_status` the
            // operator-facing summary (`unavailable` = no fresh reading
            // ever produced, `stale` = the most recent call failed and the
            // cached last good reading served, `ok` = the most recent
            // sample was fresh), `sampler_readings` the count of fresh
            // (non-cached) samples carrying host evidence observed and
            // `sampler_stale` whether the most recent sample was a cached
            // replay.
            "sampler_bin": self.sampler.bin(),
            "sampler_status": sampler_status,
            "sampler_readings": state.sampler_readings,
            "sampler_stale": state.sampler_stale,
        })
    }

    pub(super) fn concurrency_floor(&self) -> usize {
        (self.base_concurrent * self.config.floor_percent / 100).max(1)
    }

    /// Manual pause (admin surface, ODD gateway-control-dashboard T2):
    /// force the controller's pause floor — concurrency 1, RPM the pause
    /// floor — and hold it until an explicit resume. Mirrors the
    /// extreme-pressure pause exactly, and deliberately never touches
    /// `set_enforced`: the kill switch DISABLES enforcement (every later
    /// acquire takes the shadow path), the opposite of pausing.
    pub(super) fn manual_pause(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.paused = true;
        state.manual_paused = true;
        let rpm = self
            .limiter
            .stats()
            .rpm_limit
            .map(|_| self.config.pause_rpm.max(1));
        self.apply(1, rpm);
    }

    /// Manual resume (admin surface, ODD gateway-control-dashboard T2):
    /// clear the pause so the next control tick recomputes the limits from
    /// the live evidence. The limits are not touched here — the
    /// controller's next tick reads the limiter's effective limits (the
    /// source of truth) and adapts from there.
    pub(super) fn manual_resume(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.paused = false;
        state.manual_paused = false;
        state.extreme_count = 0;
    }

    pub(super) fn concurrency_ceiling(&self) -> usize {
        (self.base_concurrent * self.config.ceiling_percent / 100).max(1)
    }

    pub(super) fn rpm_floor(&self) -> Option<usize> {
        self.base_rpm
            .map(|rpm| (rpm * self.config.floor_percent / 100).max(1))
    }

    pub(super) fn rpm_ceiling(&self) -> Option<usize> {
        self.base_rpm
            .map(|rpm| (rpm * self.config.ceiling_percent / 100).max(1))
    }
}

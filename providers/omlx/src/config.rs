//! Configuration resolution for the OMLX client.
//!
//! Three layers, first match wins:
//!
//! 1. explicit environment (`OMLX_BASE_URL`, `OMLX_API_KEY`)
//! 2. a machine-local config file, outside any git repository:
//!    `$OMLX_CONFIG`, else `~/ai_suite/configs/omlx/env.json`
//! 3. the OMLX server's own settings (`~/.omlx/settings.json`)
//!
//! The config file is plain JSON on purpose: `jq`, `yq` or `python3` can all read
//! it, and it never needs to live inside a project. Secrets are not duplicated:
//! `api_key_from` points at wherever the key already lives.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use crate::serve::loop_guard::LOOP_GUARD_HISTORY;

const DEFAULT_HOST: &str = "127.0.0.1";
const DEFAULT_PORT: u16 = 8000;

/// Connection attempt timeout. Loopback is either instant or refused.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Read timeout. Generous: a long generation keeps the socket open.
pub const READ_TIMEOUT: Duration = Duration::from_secs(600);

// The `serve` mechanics defaults (S4/T4 config drift): the historical
// literals of `serve.rs`, now configurable under `serve` in the config file
// or `OMLX_SERVE_JSON`. The defaults equal the literals exactly, so an
// unconfigured proxy behaves byte-identically to a build without the keys.
pub const DEFAULT_MAX_BODY_BYTES: usize = 64 * 1024 * 1024;
/// Response-stream tail kept in memory for usage extraction (32 KiB).
pub const DEFAULT_LOG_TAIL_BYTES: usize = 32 * 1024;
/// Size of the bounded recent /stats observability window.
pub const DEFAULT_STATS_WINDOW: usize = 64;
/// Completion tokens reserved when a request carries no `max_tokens`.
pub const DEFAULT_COMPLETION_RESERVE: u64 = 1024;
/// Width of the sliding token budget window: one minute, like RPM.
pub const DEFAULT_TOKEN_WINDOW: Duration = Duration::from_secs(60);
/// How often a blocked admission re-checks the token window.
pub const DEFAULT_TOKEN_POLL: Duration = Duration::from_millis(25);
/// How long a blocked token admission may wait for the budget before the
/// deadline admits it unreserved (S9/F3): finite and documented — a
/// disconnect or a flood can never park the thread forever — overridable
/// via `serve.token_wait_secs`.
pub const DEFAULT_TOKEN_WAIT: Duration = Duration::from_secs(30);
/// The dedicated inbound header deadline (S2/B2): how long the proxy waits
/// for the client's request head before answering 408 and closing. Bounds
/// the head wait only — the body keeps the `read_timeout` bound. Default
/// 60 s, mirroring nan's `NAN_PROXY_RESPONSE_HEADER_TIMEOUT` default
/// (`providers/nan/internal/relay/relay.go`). Overridable via
/// `serve.header_timeout_secs`.
pub const DEFAULT_HEADER_TIMEOUT: Duration = Duration::from_secs(60);
/// The per-read body-read deadline (S7, ODD jai-inference-audit-2026-12-20
/// T6): how long one read of the client's request body may block before the
/// proxy sheds the stalled client with its own classified 408. Finite by
/// default — the historical unbounded default is the defect the audit named
/// — and aligned with the per-chunk client write bound (`CLIENT_WRITE_TIMEOUT`,
/// 30 s). Independent of the header deadline: the head wait keeps
/// [`DEFAULT_HEADER_TIMEOUT`]. Overridable via `serve.read_timeout_secs`;
/// `0` is the explicit opt-out back to "wait indefinitely".
pub const DEFAULT_BODY_READ_TIMEOUT: Duration = Duration::from_secs(30);
/// The aggregate in-flight request-body budget (S10/F10): the bound on the
/// total request-body bytes the proxy buffers across all connections, so N
/// concurrent bodies cannot cost N × `DEFAULT_MAX_BODY_BYTES` resident. The
/// default covers four concurrent bodies at the per-request cap; a single
/// large request is unchanged. Overridable via
/// `serve.max_inflight_body_bytes`.
pub const DEFAULT_MAX_INFLIGHT_BODY_BYTES: usize = 256 * 1024 * 1024;
/// The concurrent-connection bound (S1, ODD audit-consolidation-4 T1): the
/// default number of live connections the proxy serves at once. It covers
/// the parked waiter queue (`limits.max_waiters`, default 128), the active
/// admissions (`limits.max_concurrent`, default 16) and the admin surface
/// (/healthz, /stats) with headroom. The admission queue bounds what
/// reaches upstream; this bound bounds the thread cost of the connections
/// themselves. `0` is the explicit opt-out back to the historical
/// unbounded behaviour; overridable via `serve.max_connections`.
pub const DEFAULT_MAX_CONNECTIONS: usize = 256;
/// The bounded retry policy for upstream failures (S3, ODD
/// omlx-retry-backoff): the defaults mirror nan's relay policy
/// (`providers/nan/internal/relay/relay.go:109-163`) — two additional
/// attempts, an upstream `Retry-After` honoured up to 30 s, and a capped
/// exponential backoff from 250 ms to 2 s. The path is OFF by default
/// (S1, review-external-0.2.0): `serve.retry.enabled: true` opens it, and
/// a caller `Idempotency-Key` still gates every retry. Overridable via
/// `serve.retry`.
pub const DEFAULT_RETRY_MAX_RETRIES: u64 = 2;
/// How long an upstream `Retry-After` may delay a retry.
pub const DEFAULT_RETRY_AFTER_CAP: Duration = Duration::from_secs(30);
/// The capped exponential backoff floor: the first retry waits in
/// `[0, base)` (full jitter).
pub const DEFAULT_RETRY_BACKOFF_BASE: Duration = Duration::from_millis(250);
/// The capped exponential backoff ceiling.
pub const DEFAULT_RETRY_BACKOFF_MAX: Duration = Duration::from_millis(2000);
/// How long one adaptive sampler call may block the control loop.
pub const DEFAULT_SAMPLER_TIMEOUT: Duration = Duration::from_secs(2);
/// The adaptive controller's signal weights, in `PressureSignals` field
/// order (gpu, vram, memory, occupancy, queue, throughput); they sum to 1.0.
pub const DEFAULT_SIGNAL_WEIGHTS: [f64; 6] = [0.25, 0.2, 0.2, 0.2, 0.1, 0.05];
/// The oldest parked waiter that maps onto full queue pressure (ms).
pub const DEFAULT_QUEUE_WAIT_REF_MS: f64 = 5_000.0;
/// The completion tokens per second that maps onto full throughput pressure.
pub const DEFAULT_THROUGHPUT_REF_TOKENS_PER_S: f64 = 1_000.0;

#[derive(Clone)]
pub struct Config {
    /// Full base URL as resolved, e.g. `http://127.0.0.1:8000/v1`.
    pub base_url: String,
    pub endpoint: Endpoint,
    pub api_key: Option<String>,
    /// Human-readable origin of each value; never contains the key itself.
    pub base_url_source: String,
    pub api_key_source: String,
    pub config_file: Option<PathBuf>,
    /// Default model for `chat`, when the config file names one.
    pub model: Option<String>,
    /// Endpoint names under the base URL.
    pub paths: Paths,
    /// Concurrency and rate limits for the proxy.
    pub limits: Limits,
    /// Settings for the `serve` subcommand.
    pub serve: ServeConfig,
}

/// Hand-written so the derived form never renders `api_key` in the clear:
/// the key shows up as a presence flag plus its length only.
impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("base_url", &self.base_url)
            .field("endpoint", &self.endpoint)
            .field(
                "api_key",
                &self
                    .api_key
                    .as_ref()
                    .map(|key| format!("<redacted, {} chars>", key.chars().count())),
            )
            .field("base_url_source", &self.base_url_source)
            .field("api_key_source", &self.api_key_source)
            .field("config_file", &self.config_file)
            .field("model", &self.model)
            .field("paths", &self.paths)
            .field("limits", &self.limits)
            .field("serve", &self.serve)
            .finish()
    }
}

/// The finite default waiter bound the proxy applies when
/// `limits.max_waiters` is unset (S9/F3): the config layer keeps `None` =
/// "unconfigured", and the proxy bounds its parked queue at this value, so
/// a flood or a disconnect can never park unbounded threads. A configured
/// bound — including `Some(0)`, "never park" — passes through untouched.
pub const DEFAULT_MAX_WAITERS: usize = 128;

/// Concurrency and rate limits for the proxy, layered like the rest:
/// environment (`OMLX_LIMITS_JSON`) > config file > defaults. The defaults
/// protect a local OMLX server without throttling a single user: bounded
/// concurrency, no RPM cap, and a slot TTL equal to the read timeout so a
/// live generation is never reclaimed as a zombie.
#[derive(Clone, Debug, PartialEq)]
pub struct Limits {
    /// Maximum requests forwarded upstream at the same time.
    pub max_concurrent: usize,
    /// Maximum requests per minute (sliding window). `None` = no rate cap.
    pub max_requests_per_minute: Option<usize>,
    /// Maximum estimated tokens per minute (sliding window), enforced by
    /// the proxy's token-aware admission (reserve/settle). `None` = disabled.
    pub max_tokens_per_minute: Option<usize>,
    /// How long a lease may be held before reclamation.
    pub slot_ttl: Duration,
    /// Bound on the parked waiter queue (R4). `None` (the default) is
    /// unbounded at this layer; `Some(n)` sheds a caller that would have to
    /// park into a full queue with 503 + `Retry-After: 1`; `Some(0)` never
    /// parks. S9/F3: the proxy applies [`DEFAULT_MAX_WAITERS`] when unset —
    /// `None` is this layer's "unconfigured" marker, never an unbounded
    /// queue in effect.
    pub max_waiters: Option<usize>,
    /// Enforcement mode (R6): `"enforce"` (the default) or `"shadow"`.
    /// An unknown value is rejected by [`Limits::try_adapter_config`]
    /// with an actionable message naming the key and its accepted values.
    pub mode: String,
    /// Fraction of admissions enforcement applies to, in permille (R6).
    /// Default `1000` (every admission); valid `0..=1000`, validated by
    /// the adapter builder. Values that do not fit a `u16` keep the
    /// default, like the other out-of-range inputs this layer ignores.
    pub enforce_permille: u16,
    /// The adaptive overload controller (S4/T4): opt-in, default off.
    /// When disabled the proxy behaves byte-identically to a build
    /// without the controller — no sampling, no limit adaptation, no
    /// `adaptive` section in /stats.
    pub adaptive: AdaptiveConfig,
    /// The loop guard (T2, S3/S4/S6): opt-in, default off. When disabled
    /// the proxy behaves byte-identically to a build without it — no
    /// signal evaluation, no action, no `loop_guard` section in /stats.
    pub loop_guard: LoopGuardConfig,
    /// The per-model limits map (S1, ODD omlx-per-model-limits T1): one
    /// entry per configured model id, keyed by the model id. Empty by
    /// default — today's behavior exactly: one default pool built from the
    /// top-level limits for every model (S3).
    pub models: BTreeMap<String, ModelLimits>,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_concurrent: 16,
            max_requests_per_minute: None,
            max_tokens_per_minute: None,
            slot_ttl: READ_TIMEOUT,
            max_waiters: None,
            mode: "enforce".to_string(),
            enforce_permille: 1000,
            adaptive: AdaptiveConfig::default(),
            loop_guard: LoopGuardConfig::default(),
            models: BTreeMap::new(),
        }
    }
}

/// The per-model limits override (S1, ODD omlx-per-model-limits T1): one
/// entry per configured model id inside `limits.models`. Each entry
/// overrides only the keys it names; every unnamed key — and an explicit
/// `null`, the conventional unset marker — inherits the top-level `limits`
/// value (S3). Across layers, an explicit `null` in the higher layer
/// resets the key (the model inherits the top-level value even when the
/// lower layer overrode it); an absent key keeps the lower layer's value
/// (R2-002). The value types mirror [`Limits`]: `max_concurrent`,
/// `max_requests_per_minute`, `max_tokens_per_minute` and `max_waiters`
/// are wrapped in `Option` so an entry can tell "named" from "not named".
#[derive(Clone, Debug, PartialEq, Default)]
pub struct ModelLimits {
    /// Maximum concurrent requests for this model. Mirrors
    /// [`Limits::max_concurrent`].
    pub max_concurrent: Option<usize>,
    /// Maximum requests per minute (sliding window) for this model.
    /// Mirrors [`Limits::max_requests_per_minute`].
    pub max_requests_per_minute: Option<usize>,
    /// Maximum estimated tokens per minute for this model. Mirrors
    /// [`Limits::max_tokens_per_minute`].
    pub max_tokens_per_minute: Option<usize>,
    /// Bound on the model's parked waiter queue. Mirrors
    /// [`Limits::max_waiters`].
    pub max_waiters: Option<usize>,
}

/// The adaptive overload controller's configuration (S4/T4), layered like
/// the rest of the limits: `OMLX_LIMITS_JSON` beats the config file's
/// `limits`, which beats the defaults. Out-of-range values are ignored
/// (the default kept), the style this layer already uses;
/// [`AdaptiveConfig::validate`] refuses a degenerate combination at
/// startup, naming the offending key.
#[derive(Clone, Debug, PartialEq)]
pub struct AdaptiveConfig {
    /// Opt-in switch. Default `false`: the controller is inert and the
    /// proxy behaves byte-identically to a build without it.
    pub enabled: bool,
    /// Minimum wall time between two control ticks, in seconds.
    pub interval_secs: u64,
    /// Floor of the adaptation band, as a percent of the configured limit
    /// (clamped to at least 1 slot).
    pub floor_percent: usize,
    /// Ceiling of the adaptation band, as a percent of the configured limit.
    pub ceiling_percent: usize,
    /// EWMA smoothing factor in `(0.0, 1.0]`: the weight of the newest
    /// score. Higher reacts faster, lower is smoother.
    pub ewma_alpha: f64,
    /// EWMA score at or above which the limits multiplicative-decrease.
    pub high_threshold: f64,
    /// EWMA score at or below which the limits additive-increase.
    pub low_threshold: f64,
    /// EWMA score at or above which a sample counts toward the extreme
    /// pause. Must be at or above `high_threshold`.
    pub extreme_threshold: f64,
    /// Consecutive extreme samples that trigger the pause.
    pub extreme_samples: u32,
    /// Additive-increase step, in slots (and RPM units) per tick.
    pub concurrency_step: usize,
    /// Multiplicative-decrease factor in `(0.0, 1.0]`: the fraction of the
    /// current limit kept after a decrease.
    pub concurrency_decrease_factor: f64,
    /// The small RPM floor the extreme pause sets (at least 1).
    pub pause_rpm: usize,
    /// The OS_monitor app the sampler shells out to: this config key
    /// first, then the `OMLX_OS_MONITOR_BIN` environment override. There
    /// is no machine-specific default; with neither set the sampler is
    /// unavailable — every sample unknown, the controller inert — and
    /// startup warns. The README documents the `/stats` sampler health
    /// fields.
    pub sampler_bin: Option<String>,
    /// How long one sampler call may block the control loop before it is
    /// killed (S4/T4). Default 2 seconds.
    pub sampler_timeout_secs: u64,
    /// The weight of each signal in the score, in `PressureSignals` field
    /// order (gpu, vram, memory, occupancy, queue, throughput) (S4/T4).
    /// They need not sum to 1.0 — the score renormalizes over the signals
    /// present — but at least one must be positive. Default
    /// [`DEFAULT_SIGNAL_WEIGHTS`].
    pub signal_weights: [f64; 6],
    /// The oldest parked waiter (ms) that maps onto full queue pressure
    /// (S4/T4). Default 5000.
    pub queue_wait_ref_ms: f64,
    /// The completion tokens per second that maps onto full throughput
    /// pressure (S4/T4). Default 1000.
    pub throughput_ref_tokens_per_s: f64,
}

impl Default for AdaptiveConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            interval_secs: 5,
            floor_percent: 50,
            ceiling_percent: 150,
            ewma_alpha: 0.3,
            high_threshold: 0.6,
            low_threshold: 0.25,
            extreme_threshold: 0.85,
            extreme_samples: 3,
            concurrency_step: 1,
            concurrency_decrease_factor: 0.75,
            pause_rpm: 1,
            sampler_bin: None,
            sampler_timeout_secs: 2,
            signal_weights: DEFAULT_SIGNAL_WEIGHTS,
            queue_wait_ref_ms: DEFAULT_QUEUE_WAIT_REF_MS,
            throughput_ref_tokens_per_s: DEFAULT_THROUGHPUT_REF_TOKENS_PER_S,
        }
    }
}

impl AdaptiveConfig {
    /// Refuse a degenerate adaptive configuration at startup, naming the
    /// offending key. Called by `serve` when the controller is enabled.
    pub fn validate(&self) -> Result<(), String> {
        if self.interval_secs == 0 {
            return Err("adaptive.interval_secs must be at least 1".to_string());
        }
        if self.floor_percent == 0 || self.floor_percent > 100 {
            return Err(format!(
                "adaptive.floor_percent must be between 1 and 100 (got {})",
                self.floor_percent
            ));
        }
        if self.ceiling_percent == 0 || self.ceiling_percent > 1000 {
            return Err(format!(
                "adaptive.ceiling_percent must be between 1 and 1000 (got {})",
                self.ceiling_percent
            ));
        }
        if self.floor_percent > self.ceiling_percent {
            return Err(format!(
                "adaptive.floor_percent ({}) must not exceed adaptive.ceiling_percent ({})",
                self.floor_percent, self.ceiling_percent
            ));
        }
        if !(self.ewma_alpha > 0.0 && self.ewma_alpha <= 1.0) {
            return Err(format!(
                "adaptive.ewma_alpha must be in (0.0, 1.0] (got {})",
                self.ewma_alpha
            ));
        }
        if !(0.0..=1.0).contains(&self.low_threshold)
            || !(0.0..=1.0).contains(&self.high_threshold)
            || !(0.0..=1.0).contains(&self.extreme_threshold)
        {
            return Err(format!(
                "adaptive thresholds must be in [0.0, 1.0] (low {}, high {}, extreme {})",
                self.low_threshold, self.high_threshold, self.extreme_threshold
            ));
        }
        if self.low_threshold > self.high_threshold {
            return Err(format!(
                "adaptive.low_threshold ({}) must not exceed adaptive.high_threshold ({})",
                self.low_threshold, self.high_threshold
            ));
        }
        if self.extreme_threshold < self.high_threshold {
            return Err(format!(
                "adaptive.extreme_threshold ({}) must be at least adaptive.high_threshold ({})",
                self.extreme_threshold, self.high_threshold
            ));
        }
        if self.extreme_samples == 0 {
            return Err("adaptive.extreme_samples must be at least 1".to_string());
        }
        if self.concurrency_step == 0 {
            return Err("adaptive.concurrency_step must be at least 1".to_string());
        }
        if !(self.concurrency_decrease_factor > 0.0 && self.concurrency_decrease_factor <= 1.0) {
            return Err(format!(
                "adaptive.concurrency_decrease_factor must be in (0.0, 1.0] (got {})",
                self.concurrency_decrease_factor
            ));
        }
        if self.pause_rpm == 0 {
            return Err("adaptive.pause_rpm must be at least 1".to_string());
        }
        if self.sampler_timeout_secs == 0 {
            return Err("adaptive.sampler_timeout_secs must be at least 1".to_string());
        }
        if self
            .signal_weights
            .iter()
            .any(|weight| !weight.is_finite() || *weight < 0.0)
            || self.signal_weights.iter().sum::<f64>() <= 0.0
        {
            return Err(
                "adaptive.signal_weights must hold six non-negative numbers with at least one positive".to_string(),
            );
        }
        if !(self.queue_wait_ref_ms.is_finite() && self.queue_wait_ref_ms > 0.0) {
            return Err(format!(
                "adaptive.queue_wait_ref_ms must be a positive number (got {})",
                self.queue_wait_ref_ms
            ));
        }
        if !(self.throughput_ref_tokens_per_s.is_finite() && self.throughput_ref_tokens_per_s > 0.0)
        {
            return Err(format!(
                "adaptive.throughput_ref_tokens_per_s must be a positive number (got {})",
                self.throughput_ref_tokens_per_s
            ));
        }
        Ok(())
    }
}

impl Limits {
    /// The configured model ids, in stable sorted order.
    pub fn model_ids(&self) -> Vec<String> {
        self.models.keys().cloned().collect()
    }

    /// The effective limits for a model id: the top-level limits with the
    /// model's overrides applied over them — only the keys the entry names
    /// move, every unnamed key inherits the top-level value (S3). A model
    /// absent from the map returns these top-level limits unchanged.
    pub fn limits_for_model(&self, model: &str) -> Limits {
        let mut limits = self.clone();
        if let Some(overrides) = self.models.get(model) {
            if let Some(max_concurrent) = overrides.max_concurrent {
                limits.max_concurrent = max_concurrent;
            }
            if let Some(rpm) = overrides.max_requests_per_minute {
                limits.max_requests_per_minute = Some(rpm);
            }
            if let Some(tpm) = overrides.max_tokens_per_minute {
                limits.max_tokens_per_minute = Some(tpm);
            }
            if let Some(max_waiters) = overrides.max_waiters {
                limits.max_waiters = Some(max_waiters);
            }
        }
        limits
    }

    /// Build the adapter config for a model id — the per-model overrides
    /// applied over the top-level limits — validating it like
    /// [`Self::try_adapter_config`]. A model absent from the map builds
    /// the same config the default pool builds (S3); the default pool
    /// itself stays [`Self::try_adapter_config`], unchanged.
    pub fn try_adapter_config_for_model(
        &self,
        model: &str,
    ) -> Result<jai_inference_rate_limiter_adapter::Config, String> {
        self.limits_for_model(model).try_adapter_config()
    }

    /// Build the adapter config from these limits, validating it.
    ///
    /// A degenerate limit — `max_concurrent` of 0, a zero `slot_ttl` — is
    /// an error naming the key and its accepted range, so `serve` surfaces
    /// it as a startup failure instead of panicking or building a pool
    /// that admits nothing forever. An unknown `mode` is rejected the same
    /// way, naming `"enforce"` and `"shadow"`; the adapter builder rejects
    /// an `enforce_permille` outside `0..=1000` naming the key.
    pub fn try_adapter_config(&self) -> Result<jai_inference_rate_limiter_adapter::Config, String> {
        let mode = match self.mode.as_str() {
            "enforce" => jai_inference_rate_limiter_adapter::Mode::Enforce,
            "shadow" => jai_inference_rate_limiter_adapter::Mode::Shadow,
            other => {
                return Err(format!(
                    "invalid limits configuration: mode must be \"enforce\" or \"shadow\" \
                     (got {other:?})"
                ))
            }
        };
        let mut builder = jai_inference_rate_limiter_adapter::Config::builder()
            .max_concurrent(self.max_concurrent)
            .slot_ttl(self.slot_ttl)
            .mode(mode)
            .enforce_permille(self.enforce_permille);
        if let Some(rpm) = self.max_requests_per_minute {
            builder = builder.max_requests_per_minute(rpm);
        }
        if let Some(max_waiters) = self.max_waiters {
            builder = builder.max_waiters(max_waiters);
        }
        builder
            .try_build()
            .map_err(|err| format!("invalid limits configuration: {err}"))
    }
}

/// The default break prompt the loop guard injects (S3): a short Spanish
/// interruption telling the agent to change strategy or summarize. The
/// operator may replace it with `limits.loop_guard.inject_prompt`.
pub const DEFAULT_LOOP_GUARD_INJECT_PROMPT: &str =
    "Detecté un bucle: repites la misma herramienta sin progreso. Cambia de estrategia o resume.";

/// The loop guard's configuration (T2, S3/S4/S6), layered like the rest of
/// the limits: `OMLX_LIMITS_JSON` beats the config file's `limits`, which
/// beats the defaults. Opt-in: disabled by default, the proxy behaves
/// byte-identically to a build without it.
///
/// A set-but-invalid value is refused with an error naming the key — never
/// silently defaulted (research discipline). The cross-field rules (a stop
/// threshold below the firing threshold, a repeat threshold below 2) belong
/// to the loop-guard constructors and are refused by
/// [`LoopGuardConfig::try_policy`] with the config key named.
#[derive(Clone, Debug, PartialEq)]
pub struct LoopGuardConfig {
    /// Opt-in switch. Default `false`: no signal is evaluated, no action
    /// fires, no `loop_guard` section appears in /stats.
    pub enabled: bool,
    /// The provider key the policy belongs to (loop-guard's per-provider
    /// registry axis). Default `"omlx"`.
    pub provider: String,
    /// The break prompt every selected detector carries (S3): the text the
    /// `Inject` action exposes to the client adapter, which decides how to
    /// deliver it. Default [`DEFAULT_LOOP_GUARD_INJECT_PROMPT`].
    pub inject_prompt: String,
    /// The opt-in declared-signature policy (T3b, S3): when `true`, a request
    /// without a declared `X-Omlx-Tool-Signature` header stays unknown (no
    /// signature hash) instead of signing with the request line — the
    /// detectors' unknown handling breaks the run instead of counting a false
    /// repeat. Default `false`: the request line keeps standing in for an
    /// unsigned request, the legacy behavior unchanged.
    pub require_tool_signature: bool,
    /// The selected detectors: a present block selects the detector, an
    /// absent one leaves it out. Evaluation order is fixed —
    /// repeat-signature, burn-rate, no-progress, cycle — and the first
    /// non-Observe verdict wins.
    pub detectors: LoopGuardDetectors,
}

impl Default for LoopGuardConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            provider: "omlx".to_string(),
            inject_prompt: DEFAULT_LOOP_GUARD_INJECT_PROMPT.to_string(),
            require_tool_signature: false,
            detectors: LoopGuardDetectors::default(),
        }
    }
}

/// The detector selection: one optional block per detector. A present block
/// selects the detector; an absent one leaves it out of the policy.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct LoopGuardDetectors {
    /// The repeat-signature detector block, when selected.
    pub repeat_signature: Option<RepeatSignatureConfig>,
    /// The burn-rate detector block, when selected.
    pub burn_rate: Option<BurnRateConfig>,
    /// The no-progress detector block, when selected.
    pub no_progress: Option<NoProgressConfig>,
    /// The cycle detector block, when selected (ODD loop-guard-adapter T2):
    /// the additive structural cycle detector (A-B-A-B and longer cycles),
    /// appended after no-progress in the evaluation order.
    pub cycle: Option<CycleConfig>,
}

/// The repeat-signature detector's configuration: N consecutive identical
/// tool signatures. Defaults: threshold 3, no stop threshold.
#[derive(Clone, Debug, PartialEq)]
pub struct RepeatSignatureConfig {
    /// Consecutive identical signatures that trigger `Inject`. Default 3;
    /// the loop-guard constructor refuses a value below 2.
    pub threshold: usize,
    /// Consecutive identical signatures that trigger `Stop`. `None` (the
    /// default) never stops; the constructor refuses a value below
    /// `threshold`.
    pub stop_after: Option<usize>,
}

impl Default for RepeatSignatureConfig {
    fn default() -> Self {
        Self {
            threshold: 3,
            stop_after: None,
        }
    }
}

/// The burn-rate detector's configuration: input tokens accumulated over a
/// window without a new signature. Defaults: a 60-second window, 100000
/// tokens.
#[derive(Clone, Debug, PartialEq)]
pub struct BurnRateConfig {
    /// The window width in seconds. Default 60.
    pub window_secs: u64,
    /// Input tokens in the window that trigger `Inject`. Default 100000.
    pub max_tokens_in: u64,
    /// Tokens that trigger `Stop`. `None` (the default) never stops; the
    /// constructor refuses a value below `max_tokens_in`.
    pub stop_after: Option<u64>,
}

impl Default for BurnRateConfig {
    fn default() -> Self {
        Self {
            window_secs: 60,
            max_tokens_in: 100_000,
            stop_after: None,
        }
    }
}

/// The no-progress detector's configuration: turn/tool spans that grow past
/// a limit while the tool signature stays unchanged. Defaults: 50 turns,
/// 100 tool calls.
#[derive(Clone, Debug, PartialEq)]
pub struct NoProgressConfig {
    /// Turns without a signature change that trigger `Inject`. Default 50.
    pub max_turn_span: u64,
    /// Tool calls without a signature change that trigger `Inject`.
    /// Default 100.
    pub max_tool_span: u64,
    /// Span that triggers `Stop`. `None` (the default) never stops; the
    /// constructor refuses a value below either span limit.
    pub stop_after: Option<u64>,
}

impl Default for NoProgressConfig {
    fn default() -> Self {
        Self {
            max_turn_span: 50,
            max_tool_span: 100,
            stop_after: None,
        }
    }
}

/// The cycle detector's configuration: structural cycles (A-B-A-B and
/// longer) over the signature history. Defaults: min repetitions 2, max
/// period 4, no stop threshold (ODD loop-guard-adapter T2, S3).
#[derive(Clone, Debug, PartialEq)]
pub struct CycleConfig {
    /// Consecutive repetitions of the cycle that trigger `Inject`. Default
    /// 2; the loop-guard constructor refuses a value below 2.
    pub min_repetitions: usize,
    /// The longest cycle period detected. Default 4; the loop-guard
    /// constructor refuses a value below 2.
    pub max_period: usize,
    /// Repetitions that trigger `Stop`. `None` (the default) never stops;
    /// the constructor refuses a value below `min_repetitions`.
    pub stop_after: Option<usize>,
}

impl Default for CycleConfig {
    fn default() -> Self {
        Self {
            min_repetitions: 2,
            max_period: 4,
            stop_after: None,
        }
    }
}

impl LoopGuardConfig {
    /// Build the loop-guard policy from this configuration: one detector per
    /// selected block, in the fixed evaluation order (repeat-signature,
    /// burn-rate, no-progress, cycle — ODD loop-guard-adapter T2 appends
    /// cycle after no-progress), each carrying [`Self::inject_prompt`].
    ///
    /// The loop-guard constructors validate the thresholds; a degenerate
    /// value is refused with an error naming the config key and the
    /// constructor's own message — never silently defaulted. An enabled
    /// guard with no detector block builds an observe-only policy (pure
    /// telemetry: nothing fires).
    pub fn try_policy(&self) -> Result<loop_guard::LoopPolicy, String> {
        let prompt = self.inject_prompt.clone();
        let mut builder = loop_guard::LoopPolicy::builder(&self.provider);
        if let Some(config) = &self.detectors.repeat_signature {
            builder = builder.add_detector(
                loop_guard::RepeatSignatureDetector::new(
                    config.threshold,
                    prompt.clone(),
                    config.stop_after,
                )
                .map_err(|err| {
                    format!("invalid loop_guard configuration: repeat_signature: {err}")
                })?,
            );
        }
        if let Some(config) = &self.detectors.burn_rate {
            builder = builder.add_detector(
                loop_guard::BurnRateDetector::new(
                    Duration::from_secs(config.window_secs),
                    config.max_tokens_in,
                    prompt.clone(),
                    config.stop_after,
                )
                .map_err(|err| format!("invalid loop_guard configuration: burn_rate: {err}"))?,
            );
        }
        if let Some(config) = &self.detectors.no_progress {
            builder = builder.add_detector(
                loop_guard::NoProgressDetector::new(
                    config.max_turn_span,
                    config.max_tool_span,
                    prompt.clone(),
                    config.stop_after,
                )
                .map_err(|err| format!("invalid loop_guard configuration: no_progress: {err}"))?,
            );
        }
        // The cycle detector is appended AFTER the existing detectors, so the
        // evaluation order ends with cycle (S1: the existing detectors' order
        // is unchanged). The builder records the constructor's configuration
        // error and [`LoopPolicyBuilder::try_build`] surfaces it — the same
        // named startup refusal as the other detectors.
        if let Some(config) = &self.detectors.cycle {
            builder = builder.cycle(
                config.min_repetitions,
                config.max_period,
                prompt,
                config.stop_after,
            );
        }
        let policy = builder
            .try_build()
            .map_err(|err| format!("invalid loop_guard configuration: {err}"))?;
        // ODD loop-guard-adapter T5 (S3/S8): the proxy retains
        // LOOP_GUARD_HISTORY (64) signal entries BEFORE the current
        // signal, and the cycle detector's prerequisite — its
        // min_history — is max_period * min_repetitions - 1 (the current
        // signal is the one entry beyond the history). The block is
        // refused when the prerequisite exceeds the retained history —
        // prerequisite > 64, i.e. product > 65 — and accepted when the
        // prerequisite fits it: prerequisite <= 64, i.e. product <= 65.
        // Without the check the selected detector would be gated out
        // forever while /stats listed it active (advisory R3-001/R4-1).
        // checked_mul keeps the detail honest for any min_repetitions
        // (R2-001/R2-004): an overflowing product is refused with a
        // saturation statement, never a false equality. The
        // constructors' own bounds (>= 2, <= MAX_PERIOD, stop_after >=
        // min_repetitions) were refused above, so the crate's
        // max_period <= MAX_PERIOD error surfaces first and cleanly.
        if let Some(config) = &self.detectors.cycle {
            match config.max_period.checked_mul(config.min_repetitions) {
                Some(product) => {
                    // Both factors are >= 2 (the constructor bounds were
                    // refused above), so the product is >= 4 and the
                    // prerequisite never underflows.
                    let prerequisite = product - 1;
                    if prerequisite > LOOP_GUARD_HISTORY {
                        return Err(format!(
                            "invalid loop_guard configuration: cycle: min_repetitions * max_period - 1 must fit the {LOOP_GUARD_HISTORY}-entry loop-guard history (max_period * min_repetitions at most 65) (got {} * {} = {}, prerequisite {prerequisite})",
                            config.min_repetitions, config.max_period, product
                        ));
                    }
                }
                None => {
                    // The product itself overflows: the prerequisite
                    // exceeds every finite history bound. Refuse with a
                    // saturation statement — never a false equality.
                    return Err(format!(
                        "invalid loop_guard configuration: cycle: min_repetitions * max_period - 1 must fit the {LOOP_GUARD_HISTORY}-entry loop-guard history (max_period * min_repetitions at most 65) (got {} * {} (overflows))",
                        config.min_repetitions, config.max_period
                    ));
                }
            }
        }
        Ok(policy)
    }
}

/// Refuse a set-but-invalid loop_guard value, naming the key and the
/// accepted shape (research discipline: never a silent fallback).
fn refuse_loop_guard_key(key: &str, value: &Value, accepted: &str) -> String {
    format!("invalid loop_guard configuration: {key} must be {accepted} (got {value})")
}

/// Apply one `loop_guard` object over the defaults. Every key is optional
/// (the default kept); a value that is set but invalid is refused with a
/// named error. Unknown keys are refused too — a typo'd detector name must
/// not silently disable the detector the operator meant to select.
fn apply_loop_guard(guard: &mut LoopGuardConfig, value: &Value) -> Result<(), String> {
    let Some(object) = value.as_object() else {
        return Err(format!(
            "invalid loop_guard configuration: loop_guard must be a JSON object (got {value})"
        ));
    };
    for key in object.keys() {
        if !matches!(
            key.as_str(),
            "enabled"
                | "provider"
                | "inject_prompt"
                | "require_tool_signature"
                | "repeat_signature"
                | "burn_rate"
                | "no_progress"
                | "cycle"
        ) {
            return Err(format!(
                "invalid loop_guard configuration: unknown key {key:?} (accepted: enabled, provider, inject_prompt, require_tool_signature, repeat_signature, burn_rate, no_progress, cycle)"
            ));
        }
    }
    if let Some(enabled) = value.get("enabled") {
        guard.enabled = enabled
            .as_bool()
            .ok_or_else(|| refuse_loop_guard_key("enabled", enabled, "a boolean"))?;
    }
    if let Some(provider) = value.get("provider") {
        let text = provider
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .ok_or_else(|| refuse_loop_guard_key("provider", provider, "a non-empty string"))?;
        guard.provider = text.to_string();
    }
    if let Some(prompt) = value.get("inject_prompt") {
        let text = prompt
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .ok_or_else(|| refuse_loop_guard_key("inject_prompt", prompt, "a non-empty string"))?;
        guard.inject_prompt = text.to_string();
    }
    if let Some(require) = value.get("require_tool_signature") {
        guard.require_tool_signature = require
            .as_bool()
            .ok_or_else(|| refuse_loop_guard_key("require_tool_signature", require, "a boolean"))?;
    }
    if let Some(detector) = value.get("repeat_signature") {
        guard.detectors.repeat_signature = Some(apply_repeat_signature(detector)?);
    }
    if let Some(detector) = value.get("burn_rate") {
        guard.detectors.burn_rate = Some(apply_burn_rate(detector)?);
    }
    if let Some(detector) = value.get("no_progress") {
        guard.detectors.no_progress = Some(apply_no_progress(detector)?);
    }
    if let Some(detector) = value.get("cycle") {
        guard.detectors.cycle = Some(apply_cycle(detector)?);
    }
    Ok(())
}

/// Read one detector block: must be a JSON object; unknown keys are refused
/// with the accepted key list named.
fn loop_guard_detector_block<'a>(
    value: &'a Value,
    key: &str,
    accepted: &[&str],
) -> Result<&'a serde_json::Map<String, Value>, String> {
    let Some(object) = value.as_object() else {
        return Err(format!(
            "invalid loop_guard configuration: {key} must be a JSON object (got {value})"
        ));
    };
    for name in object.keys() {
        if !accepted.contains(&name.as_str()) {
            return Err(format!(
                "invalid loop_guard configuration: unknown key {name:?} in {key} (accepted: {})",
                accepted.join(", ")
            ));
        }
    }
    Ok(object)
}

/// Read one optional positive-integer detector key; a value that is set but
/// not a positive integer is refused with a named error. `null` reads as
/// absent (the default kept).
fn loop_guard_optional_u64(
    object: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<u64>, String> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .filter(|n| *n >= 1)
            .map(Some)
            .ok_or_else(|| refuse_loop_guard_key(key, value, "a positive integer")),
    }
}

fn apply_repeat_signature(value: &Value) -> Result<RepeatSignatureConfig, String> {
    let object =
        loop_guard_detector_block(value, "repeat_signature", &["threshold", "stop_after"])?;
    let mut config = RepeatSignatureConfig::default();
    if let Some(threshold) = loop_guard_optional_u64(object, "threshold")? {
        config.threshold = threshold as usize;
    }
    if let Some(stop) = loop_guard_optional_u64(object, "stop_after")? {
        config.stop_after = Some(stop as usize);
    }
    Ok(config)
}

fn apply_burn_rate(value: &Value) -> Result<BurnRateConfig, String> {
    let object = loop_guard_detector_block(
        value,
        "burn_rate",
        &["window_secs", "max_tokens_in", "stop_after"],
    )?;
    let mut config = BurnRateConfig::default();
    if let Some(window) = loop_guard_optional_u64(object, "window_secs")? {
        config.window_secs = window;
    }
    if let Some(max) = loop_guard_optional_u64(object, "max_tokens_in")? {
        config.max_tokens_in = max;
    }
    if let Some(stop) = loop_guard_optional_u64(object, "stop_after")? {
        config.stop_after = Some(stop);
    }
    Ok(config)
}

fn apply_no_progress(value: &Value) -> Result<NoProgressConfig, String> {
    let object = loop_guard_detector_block(
        value,
        "no_progress",
        &["max_turn_span", "max_tool_span", "stop_after"],
    )?;
    let mut config = NoProgressConfig::default();
    if let Some(span) = loop_guard_optional_u64(object, "max_turn_span")? {
        config.max_turn_span = span;
    }
    if let Some(span) = loop_guard_optional_u64(object, "max_tool_span")? {
        config.max_tool_span = span;
    }
    if let Some(stop) = loop_guard_optional_u64(object, "stop_after")? {
        config.stop_after = Some(stop);
    }
    Ok(config)
}

/// Apply the `cycle` block (ODD loop-guard-adapter T2, S3): a present block
/// selects the detector; the keys keep their documented defaults when absent
/// (`min_repetitions` 2, `max_period` 4, `stop_after` unset). The shape
/// rules refuse a set-but-invalid value naming the key; the cross-field
/// rules (`min_repetitions >= 2`, `max_period >= 2`, `stop_after >=
/// min_repetitions`) belong to the loop-guard constructor and are refused by
/// [`LoopGuardConfig::try_policy`] with the config key named.
fn apply_cycle(value: &Value) -> Result<CycleConfig, String> {
    let object = loop_guard_detector_block(
        value,
        "cycle",
        &["min_repetitions", "max_period", "stop_after"],
    )?;
    let mut config = CycleConfig::default();
    if let Some(min) = loop_guard_optional_u64(object, "min_repetitions")? {
        config.min_repetitions = min as usize;
    }
    if let Some(period) = loop_guard_optional_u64(object, "max_period")? {
        config.max_period = period as usize;
    }
    if let Some(stop) = loop_guard_optional_u64(object, "stop_after")? {
        config.stop_after = Some(stop as usize);
    }
    Ok(config)
}

/// Settings for `serve`, layered like the rest: a `"serve"` object in the
/// config file (or `OMLX_SERVE_JSON` in the environment) over the defaults.
/// CLI flags beat both.
#[derive(Clone, Debug, PartialEq)]
pub struct ServeConfig {
    /// Port the proxy listens on.
    pub port: u16,
    /// Maximum concurrent connections the proxy accepts at once. Finite by
    /// default ([`DEFAULT_MAX_CONNECTIONS`], 256) — the historical
    /// unbounded default is the defect the audit named: beyond the limit a
    /// connection is answered 503 in the proxy's overload shape instead of
    /// spawning unbounded threads. `None` is the explicit opt-out via `0`:
    /// the unbounded one-thread-per-connection behaviour an operator can
    /// still choose. An explicit `null` in the config is the conventional
    /// unset marker: the default is kept, the value is not refused.
    pub max_connections: Option<usize>,
    /// Per-read body-read deadline (S7, ODD jai-inference-audit-2026-12-20
    /// T6): how long one read of the client's request body may block before
    /// the proxy sheds the stalled client with its own classified 408.
    /// Finite by default ([`DEFAULT_BODY_READ_TIMEOUT`], 30 s) — the
    /// historical unbounded default is the defect the audit named. The bound
    /// is per read, never per body: a legitimately slow client whose chunks
    /// each arrive promptly is unaffected. Independent of the header
    /// deadline ([`Self::header_timeout`], S2/B2, head wait only). `None` is
    /// the explicit opt-out via `0`: the body read waits indefinitely, the
    /// historical behaviour an operator can still choose.
    pub read_timeout: Option<Duration>,
    /// The dedicated inbound header deadline (S2/B2): how long a client may
    /// take to send its request head before the proxy answers 408 and
    /// closes. The head wait only — the body keeps [`Self::read_timeout`].
    /// Default [`DEFAULT_HEADER_TIMEOUT`].
    pub header_timeout: Duration,
    /// Maximum inbound request body the proxy accepts (S4/T4): beyond it a
    /// request is refused with 413. Default [`DEFAULT_MAX_BODY_BYTES`].
    pub max_body_bytes: usize,
    /// Response-stream tail kept in memory for the best-effort usage
    /// extraction and the tok/s estimate (S4/T4). Default
    /// [`DEFAULT_LOG_TAIL_BYTES`].
    pub log_tail_bytes: usize,
    /// Size of the bounded recent /stats observability window (S4/T4).
    /// Default [`DEFAULT_STATS_WINDOW`].
    pub stats_window: usize,
    /// Completion tokens reserved when a request carries no `max_tokens`
    /// (S4/T4). Default [`DEFAULT_COMPLETION_RESERVE`].
    pub default_completion_reserve: u64,
    /// Width of the sliding token budget window (S4/T4). Default
    /// [`DEFAULT_TOKEN_WINDOW`].
    pub token_window: Duration,
    /// How often a blocked admission re-checks the token window (S4/T4).
    /// Default [`DEFAULT_TOKEN_POLL`].
    pub token_poll: Duration,
    /// How long a blocked token admission may wait for the budget before
    /// the deadline admits it unreserved (S9/F3). Default
    /// [`DEFAULT_TOKEN_WAIT`].
    pub token_wait: Duration,
    /// Aggregate in-flight request-body budget (S10/F10): the bound on the
    /// total request-body bytes buffered across all connections, so
    /// concurrent large bodies cannot exhaust memory. Default
    /// [`DEFAULT_MAX_INFLIGHT_BODY_BYTES`].
    pub max_inflight_body_bytes: usize,
    /// The bounded retry policy for upstream failures (S3, ODD
    /// omlx-retry-backoff). Default [`ServeRetryConfig::default`].
    pub retry: ServeRetryConfig,
}

impl Default for ServeConfig {
    fn default() -> Self {
        Self {
            port: 8082,
            max_connections: Some(DEFAULT_MAX_CONNECTIONS),
            read_timeout: Some(DEFAULT_BODY_READ_TIMEOUT),
            header_timeout: DEFAULT_HEADER_TIMEOUT,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
            log_tail_bytes: DEFAULT_LOG_TAIL_BYTES,
            stats_window: DEFAULT_STATS_WINDOW,
            default_completion_reserve: DEFAULT_COMPLETION_RESERVE,
            token_window: DEFAULT_TOKEN_WINDOW,
            token_poll: DEFAULT_TOKEN_POLL,
            token_wait: DEFAULT_TOKEN_WAIT,
            max_inflight_body_bytes: DEFAULT_MAX_INFLIGHT_BODY_BYTES,
            retry: ServeRetryConfig::default(),
        }
    }
}

/// The bounded retry policy for upstream failures (S3, ODD
/// omlx-retry-backoff): retry triggers are upstream 5XX responses except
/// 501/505 and transport failures (connection refused/reset/EOF), except
/// the proxy's own header deadline which stays single-attempt. The retry
/// path opens only for a request that carries a syntactically valid
/// `Idempotency-Key` header (ODD jai-inference-audit-2026-12-20 S3): a
/// missing or invalid key means a single attempt. The path is OFF by
/// default (S1, review-external-0.2.0) — `serve.retry.enabled: true`
/// opens it. Configured under `serve.retry` (config file or
/// `OMLX_SERVE_JSON`); the remaining defaults mirror nan's relay policy.
#[derive(Clone, Debug, PartialEq)]
pub struct ServeRetryConfig {
    /// Opt-in switch: `false` (the default, S1 review-external-0.2.0)
    /// keeps the historical single-attempt behaviour byte-identically.
    /// Default `false`.
    pub enabled: bool,
    /// Additional attempts after the first; `0` disables the retry path
    /// explicitly. Default [`DEFAULT_RETRY_MAX_RETRIES`].
    pub max_retries: u64,
    /// How long an upstream `Retry-After` may delay a retry. Default
    /// [`DEFAULT_RETRY_AFTER_CAP`].
    pub retry_after_cap: Duration,
    /// The capped exponential backoff floor (full jitter over `[0, base)`
    /// on the first retry). Default [`DEFAULT_RETRY_BACKOFF_BASE`].
    pub backoff_base: Duration,
    /// The capped exponential backoff ceiling. Default
    /// [`DEFAULT_RETRY_BACKOFF_MAX`].
    pub backoff_max: Duration,
}

impl Default for ServeRetryConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_retries: DEFAULT_RETRY_MAX_RETRIES,
            retry_after_cap: DEFAULT_RETRY_AFTER_CAP,
            backoff_base: DEFAULT_RETRY_BACKOFF_BASE,
            backoff_max: DEFAULT_RETRY_BACKOFF_MAX,
        }
    }
}

/// Resolve serve settings from an optional environment object and config
/// file. Pure: no IO, testable. Environment wins per-field over the file.
/// The env object carries the `serve` object itself; the nested
/// `{"serve": {...}}` shape is accepted too.
///
/// The pre-existing keys keep the layer's historical style: an out-of-range
/// value is ignored and the default kept. The S4/T4 mechanics keys
/// (`max_body_bytes`, `log_tail_bytes`, `stats_window`,
/// `default_completion_reserve`, `token_window_secs`, `token_poll_ms`), the
/// S9/S10 admission keys (`token_wait_secs`, `max_inflight_body_bytes`), the
/// S2 header deadline (`header_timeout_secs`), the S7 body-read deadline
/// (`read_timeout_secs`) and the S1 connection bound (`max_connections`) are
/// stricter: a value that is set but invalid is
/// refused with an error naming the key, never silently defaulted (audit #8
/// discipline).
fn decide_serve(env: Option<&Value>, file: Option<&Value>) -> Result<ServeConfig, String> {
    let mut serve = ServeConfig::default();
    if let Some(value) = file.and_then(|value| value.get("serve")) {
        apply_serve(&mut serve, value)?;
    }
    if let Some(value) = env {
        apply_serve(&mut serve, value.get("serve").unwrap_or(value))?;
    }
    Ok(serve)
}

/// A set-but-invalid mechanics value is refused, naming the key and the
/// accepted shape. The pre-existing keys keep the ignore style and never
/// reach this helper.
fn refuse_serve_key(key: &str, value: &Value, accepted: &str) -> String {
    format!("invalid serve configuration: {key} must be {accepted} (got {value})")
}

/// Read one positive-integer mechanics key; a value that is set but not a
/// positive integer is refused with a named error.
fn positive_serve_u64(value: &Value, key: &str) -> Result<u64, String> {
    match value.as_u64() {
        Some(n) if n >= 1 => Ok(n),
        _ => Err(refuse_serve_key(key, value, "a positive integer")),
    }
}

fn apply_serve(serve: &mut ServeConfig, value: &Value) -> Result<(), String> {
    if let Some(port) = value.get("port").and_then(Value::as_u64) {
        if (1..=65535).contains(&port) {
            serve.port = port as u16;
        }
    }
    // S1 (ODD audit-consolidation-4 T1): the connection bound joins the
    // strict keys — a set-but-invalid value is refused, never silently
    // defaulted. `0` stays the explicit opt-out: `None` means "unbounded",
    // the historical behaviour an operator can still choose. An explicit
    // `null` is the conventional unset marker (R4-CONN-GATE-NULL-REFUSAL):
    // it keeps the default instead of being refused.
    if let Some(raw) = value.get("max_connections") {
        if !raw.is_null() {
            let max = raw.as_u64().ok_or_else(|| {
                refuse_serve_key(
                    "max_connections",
                    raw,
                    "a non-negative integer (0 disables the bound)",
                )
            })?;
            serve.max_connections = if max == 0 { None } else { Some(max as usize) };
        }
    }
    // S7 (ODD jai-inference-audit-2026-12-20 T6): the body-read deadline
    // joins the strict keys — a set-but-invalid value is refused, never
    // silently defaulted. `0` stays the explicit opt-out: `None` means
    // "wait indefinitely", the historical behaviour an operator can still
    // choose.
    if let Some(raw) = value.get("read_timeout_secs") {
        let secs = raw.as_u64().ok_or_else(|| {
            refuse_serve_key(
                "read_timeout_secs",
                raw,
                "a non-negative integer (0 disables the bound)",
            )
        })?;
        serve.read_timeout = if secs == 0 {
            None
        } else {
            Some(Duration::from_secs(secs))
        };
    }
    // The S4/T4 mechanics keys: set-but-invalid is refused, never defaulted.
    if let Some(n) = value.get("max_body_bytes") {
        serve.max_body_bytes = positive_serve_u64(n, "max_body_bytes")? as usize;
    }
    if let Some(n) = value.get("log_tail_bytes") {
        serve.log_tail_bytes = positive_serve_u64(n, "log_tail_bytes")? as usize;
    }
    if let Some(n) = value.get("stats_window") {
        serve.stats_window = positive_serve_u64(n, "stats_window")? as usize;
    }
    if let Some(n) = value.get("default_completion_reserve") {
        serve.default_completion_reserve = positive_serve_u64(n, "default_completion_reserve")?;
    }
    if let Some(n) = value.get("token_window_secs") {
        serve.token_window = Duration::from_secs(positive_serve_u64(n, "token_window_secs")?);
    }
    if let Some(n) = value.get("token_poll_ms") {
        serve.token_poll = Duration::from_millis(positive_serve_u64(n, "token_poll_ms")?);
    }
    // The S9/S10 admission keys: the same discipline — set-but-invalid is
    // refused, never defaulted.
    if let Some(n) = value.get("token_wait_secs") {
        serve.token_wait = Duration::from_secs(positive_serve_u64(n, "token_wait_secs")?);
    }
    if let Some(n) = value.get("max_inflight_body_bytes") {
        serve.max_inflight_body_bytes = positive_serve_u64(n, "max_inflight_body_bytes")? as usize;
    }
    // The S2 header deadline: the same discipline — set-but-invalid is
    // refused, never defaulted.
    if let Some(n) = value.get("header_timeout_secs") {
        serve.header_timeout = Duration::from_secs(positive_serve_u64(n, "header_timeout_secs")?);
    }
    // The S3 retry keys: the same discipline — set-but-invalid is refused,
    // never defaulted.
    if let Some(retry) = value.get("retry") {
        apply_serve_retry(&mut serve.retry, retry)?;
    }
    Ok(())
}

/// Apply the `serve.retry` object: a set-but-invalid value is refused with
/// an error naming the key, like the other mechanics keys. `max_retries`
/// accepts `0` — the explicit "never retry" configuration; the duration
/// keys stay positive integers.
fn apply_serve_retry(retry: &mut ServeRetryConfig, value: &Value) -> Result<(), String> {
    let Some(object) = value.as_object() else {
        return Err(refuse_serve_key("retry", value, "an object of retry keys"));
    };
    if let Some(enabled) = object.get("enabled") {
        retry.enabled = enabled
            .as_bool()
            .ok_or_else(|| refuse_serve_key("retry.enabled", enabled, "a boolean"))?;
    }
    if let Some(max) = object.get("max_retries") {
        retry.max_retries = max
            .as_u64()
            .ok_or_else(|| refuse_serve_key("retry.max_retries", max, "a non-negative integer"))?;
    }
    if let Some(cap) = object.get("retry_after_cap_secs") {
        retry.retry_after_cap =
            Duration::from_secs(positive_serve_u64(cap, "retry.retry_after_cap_secs")?);
    }
    if let Some(base) = object.get("backoff_base_ms") {
        retry.backoff_base =
            Duration::from_millis(positive_serve_u64(base, "retry.backoff_base_ms")?);
    }
    if let Some(max) = object.get("backoff_max_ms") {
        retry.backoff_max = Duration::from_millis(positive_serve_u64(max, "retry.backoff_max_ms")?);
    }
    Ok(())
}

/// Resolve limits from an optional environment object and config file.
/// Pure: no IO, testable. Environment wins per-field over the file.
/// The env object carries the `limits` object itself; the nested
/// `{"limits": {...}}` shape is accepted too.
///
/// The S4/T4 adaptive tunables (`sampler_timeout_secs`, `signal_weights`,
/// `queue_wait_ref_ms`, `throughput_ref_tokens_per_s`) refuse a value that
/// is set but invalid with an error naming the key; the pre-existing keys
/// keep the layer's historical ignore style.
fn decide_limits(env: Option<&Value>, file: Option<&Value>) -> Result<Limits, String> {
    let mut limits = Limits::default();
    if let Some(value) = file.and_then(|value| value.get("limits")) {
        apply_limits(&mut limits, value)?;
    }
    if let Some(value) = env {
        apply_limits(&mut limits, value.get("limits").unwrap_or(value))?;
    }
    // An enabled loop guard is validated up front: the detectors' own
    // constructors refuse a degenerate threshold combination with a named
    // error, so a bad config never reaches the proxy (research discipline:
    // set-but-invalid is refused, never silently defaulted). A disabled
    // guard is never validated — an inert block cannot break startup.
    if limits.loop_guard.enabled {
        limits.loop_guard.try_policy()?;
    }
    Ok(limits)
}

fn apply_limits(limits: &mut Limits, value: &Value) -> Result<(), String> {
    if let Some(n) = value.get("max_concurrent").and_then(Value::as_u64) {
        limits.max_concurrent = n as usize;
    }
    if let Some(rpm) = value.get("max_requests_per_minute").and_then(Value::as_u64) {
        limits.max_requests_per_minute = Some(rpm as usize);
    }
    if let Some(tpm) = value.get("max_tokens_per_minute").and_then(Value::as_u64) {
        limits.max_tokens_per_minute = Some(tpm as usize);
    }
    if let Some(secs) = value.get("slot_ttl_secs").and_then(Value::as_u64) {
        limits.slot_ttl = Duration::from_secs(secs);
    }
    // R6 wiring (S9): the queue bound, the enforcement mode and the
    // enforce fraction, layered like the rest. An unknown mode string is
    // kept as-is and rejected by `try_adapter_config` with an actionable
    // message; a permille that does not fit a `u16` keeps the default,
    // like the other out-of-range inputs this layer ignores.
    if let Some(waiters) = value.get("max_waiters").and_then(Value::as_u64) {
        limits.max_waiters = Some(waiters as usize);
    }
    if let Some(mode) = value.get("mode").and_then(Value::as_str) {
        limits.mode = mode.to_string();
    }
    if let Some(permille) = value.get("enforce_permille").and_then(Value::as_u64) {
        if permille <= u16::MAX as u64 {
            limits.enforce_permille = permille as u16;
        }
    }
    // The adaptive controller block (S4/T4), layered like the rest.
    if let Some(adaptive) = value.get("adaptive") {
        apply_adaptive(&mut limits.adaptive, adaptive)?;
    }
    // The loop-guard block (T2, S3/S4/S6), layered like the rest.
    if let Some(guard) = value.get("loop_guard") {
        apply_loop_guard(&mut limits.loop_guard, guard)?;
    }
    // The per-model limits map (S1, ODD omlx-per-model-limits T1),
    // layered like the rest: the environment's `models` object applies
    // per model and per key above the file's map.
    if let Some(models) = value.get("models") {
        apply_models(&mut limits.models, models)?;
    }
    Ok(())
}

/// Apply the `models` object: one entry per configured model id, merged
/// per model and per key over what the previous layer declared (the
/// environment layers above the file like every other limit key). Every
/// shape defect is refused naming the key — never silently defaulted
/// (the `limits.adaptive`/`limits.loop_guard` new-key style).
fn apply_models(models: &mut BTreeMap<String, ModelLimits>, value: &Value) -> Result<(), String> {
    let Some(object) = value.as_object() else {
        return Err(format!(
            "invalid limits configuration: limits.models must be a JSON object of model ids (got {value})"
        ));
    };
    for (model, entry) in object {
        if model.trim().is_empty() {
            return Err(format!(
                "invalid limits configuration: limits.models must not carry an empty model id (got {entry})"
            ));
        }
        let Some(entry_object) = entry.as_object() else {
            return Err(format!(
                "invalid limits configuration: limits.models.{model} must be a JSON object of limit keys (got {entry})"
            ));
        };
        for key in entry_object.keys() {
            if !matches!(
                key.as_str(),
                "max_concurrent"
                    | "max_requests_per_minute"
                    | "max_tokens_per_minute"
                    | "max_waiters"
            ) {
                return Err(format!(
                    "invalid limits configuration: unknown key {key:?} in limits.models.{model} (accepted: max_concurrent, max_requests_per_minute, max_tokens_per_minute, max_waiters)"
                ));
            }
        }
        let limits = models.entry(model.clone()).or_default();
        apply_model_limits(limits, entry_object, model)?;
    }
    Ok(())
}

/// Apply one model entry over the entry the previous layer declared. A
/// named key overrides; an absent key keeps the lower layer's value; an
/// explicit `null` is the documented reset (R2-002/R3-001): it clears the
/// key so the model inherits the top-level value even when the lower layer
/// overrode it — `Option<usize>` alone conflates "unset" and "skip", and
/// the null must clear, not skip. A set-but-invalid value is refused
/// naming `limits.models.<model>.<key>`.
fn apply_model_limits(
    limits: &mut ModelLimits,
    object: &serde_json::Map<String, Value>,
    model: &str,
) -> Result<(), String> {
    if let Some(value) = object.get("max_concurrent") {
        limits.max_concurrent = if value.is_null() {
            None
        } else {
            Some(model_nonnegative_u64(value, model, "max_concurrent")?)
        };
    }
    if let Some(value) = object.get("max_requests_per_minute") {
        limits.max_requests_per_minute = if value.is_null() {
            None
        } else {
            Some(model_nonnegative_u64(
                value,
                model,
                "max_requests_per_minute",
            )?)
        };
    }
    if let Some(value) = object.get("max_tokens_per_minute") {
        limits.max_tokens_per_minute = if value.is_null() {
            None
        } else {
            Some(model_nonnegative_u64(
                value,
                model,
                "max_tokens_per_minute",
            )?)
        };
    }
    if let Some(value) = object.get("max_waiters") {
        limits.max_waiters = if value.is_null() {
            None
        } else {
            Some(model_nonnegative_u64(value, model, "max_waiters")?)
        };
    }
    Ok(())
}

/// Read one per-model limit value; a value that is set but not a
/// non-negative integer is refused naming `limits.models.<model>.<key>`
/// (the new-key style: never silently defaulted).
fn model_nonnegative_u64(value: &Value, model: &str, key: &str) -> Result<usize, String> {
    value.as_u64().map(|n| n as usize).ok_or_else(|| {
        format!(
            "invalid limits configuration: limits.models.{model}.{key} must be a non-negative integer (got {value})"
        )
    })
}

/// Apply one `adaptive` object over the defaults. Out-of-range values are
/// ignored (the default kept), the style this layer already uses; the
/// combination is validated by [`AdaptiveConfig::validate`] at startup.
/// The S4/T4 tunables are stricter: a value that is set but invalid is
/// refused with an error naming the key (audit #8 discipline).
fn apply_adaptive(adaptive: &mut AdaptiveConfig, value: &Value) -> Result<(), String> {
    if let Some(enabled) = value.get("enabled").and_then(Value::as_bool) {
        adaptive.enabled = enabled;
    }
    if let Some(secs) = value.get("interval_secs").and_then(Value::as_u64) {
        if secs >= 1 {
            adaptive.interval_secs = secs;
        }
    }
    if let Some(percent) = value.get("floor_percent").and_then(Value::as_u64) {
        if (1..=100).contains(&percent) {
            adaptive.floor_percent = percent as usize;
        }
    }
    if let Some(percent) = value.get("ceiling_percent").and_then(Value::as_u64) {
        if (1..=1000).contains(&percent) {
            adaptive.ceiling_percent = percent as usize;
        }
    }
    if let Some(alpha) = value.get("ewma_alpha").and_then(Value::as_f64) {
        if alpha > 0.0 && alpha <= 1.0 {
            adaptive.ewma_alpha = alpha;
        }
    }
    if let Some(threshold) = value.get("high_threshold").and_then(Value::as_f64) {
        if (0.0..=1.0).contains(&threshold) {
            adaptive.high_threshold = threshold;
        }
    }
    if let Some(threshold) = value.get("low_threshold").and_then(Value::as_f64) {
        if (0.0..=1.0).contains(&threshold) {
            adaptive.low_threshold = threshold;
        }
    }
    if let Some(threshold) = value.get("extreme_threshold").and_then(Value::as_f64) {
        if (0.0..=1.0).contains(&threshold) {
            adaptive.extreme_threshold = threshold;
        }
    }
    if let Some(samples) = value.get("extreme_samples").and_then(Value::as_u64) {
        if samples >= 1 && samples <= u32::MAX as u64 {
            adaptive.extreme_samples = samples as u32;
        }
    }
    if let Some(step) = value.get("concurrency_step").and_then(Value::as_u64) {
        if step >= 1 {
            adaptive.concurrency_step = step as usize;
        }
    }
    if let Some(factor) = value
        .get("concurrency_decrease_factor")
        .and_then(Value::as_f64)
    {
        if factor > 0.0 && factor <= 1.0 {
            adaptive.concurrency_decrease_factor = factor;
        }
    }
    if let Some(rpm) = value.get("pause_rpm").and_then(Value::as_u64) {
        if rpm >= 1 {
            adaptive.pause_rpm = rpm as usize;
        }
    }
    if let Some(bin) = value.get("sampler_bin").and_then(Value::as_str) {
        let bin = bin.trim();
        if !bin.is_empty() {
            adaptive.sampler_bin = Some(bin.to_string());
        }
    }
    // The S4/T4 tunables: set-but-invalid is refused, never defaulted.
    if let Some(n) = value.get("sampler_timeout_secs") {
        match n.as_u64() {
            Some(secs) if secs >= 1 => adaptive.sampler_timeout_secs = secs,
            _ => {
                return Err(format!(
                    "invalid adaptive configuration: sampler_timeout_secs must be a positive integer (got {n})"
                ))
            }
        }
    }
    if let Some(weights) = value.get("signal_weights") {
        let Some(array) = weights.as_array() else {
            return Err(format!(
                "invalid adaptive configuration: signal_weights must be an array of 6 numbers (got {weights})"
            ));
        };
        if array.len() != 6 {
            return Err(format!(
                "invalid adaptive configuration: signal_weights must hold exactly 6 numbers, one per signal in gpu, vram, memory, occupancy, queue, throughput order (got {})",
                array.len()
            ));
        }
        let mut parsed = [0.0f64; 6];
        let mut sum = 0.0;
        for (slot, weight) in parsed.iter_mut().zip(array) {
            let Some(weight) = weight.as_f64() else {
                return Err(format!(
                    "invalid adaptive configuration: signal_weights must hold numbers (got {weights})"
                ));
            };
            if !weight.is_finite() || weight < 0.0 {
                return Err(format!(
                    "invalid adaptive configuration: signal_weights must hold non-negative numbers (got {weights})"
                ));
            }
            *slot = weight;
            sum += weight;
        }
        if sum <= 0.0 {
            return Err(
                "invalid adaptive configuration: signal_weights must hold at least one positive number".to_string(),
            );
        }
        adaptive.signal_weights = parsed;
    }
    if let Some(reference) = value.get("queue_wait_ref_ms") {
        match reference.as_f64() {
            Some(ms) if ms.is_finite() && ms > 0.0 => adaptive.queue_wait_ref_ms = ms,
            _ => {
                return Err(format!(
                    "invalid adaptive configuration: queue_wait_ref_ms must be a positive number (got {reference})"
                ))
            }
        }
    }
    if let Some(reference) = value.get("throughput_ref_tokens_per_s") {
        match reference.as_f64() {
            Some(rate) if rate.is_finite() && rate > 0.0 => {
                adaptive.throughput_ref_tokens_per_s = rate
            }
            _ => {
                return Err(format!(
                    "invalid adaptive configuration: throughput_ref_tokens_per_s must be a positive number (got {reference})"
                ))
            }
        }
    }
    Ok(())
}

/// Endpoint names under the base URL. They are OpenAI's defaults, but a server
/// that names them differently only needs a config file, never a code change.
#[derive(Clone, Debug, PartialEq)]
pub struct Paths {
    pub models: String,
    pub chat: String,
}

impl Default for Paths {
    fn default() -> Self {
        Self {
            models: "/models".to_string(),
            chat: "/chat/completions".to_string(),
        }
    }
}

impl Paths {
    fn from_file(file: Option<&Value>) -> Self {
        let defaults = Paths::default();
        let pick = |key: &str, fallback: &str| {
            let pointer = format!("/paths/{key}");
            file.and_then(|value| value.pointer(pointer.as_str()))
                .and_then(Value::as_str)
                .map(|text| text.trim().to_string())
                .filter(|text| !text.is_empty())
                .unwrap_or_else(|| fallback.to_string())
        };
        Paths {
            models: pick("models", &defaults.models),
            chat: pick("chat", &defaults.chat),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Endpoint {
    pub host: String,
    pub port: u16,
    /// Path prefix without trailing slash, e.g. `/v1`. May be empty.
    pub path: String,
}

impl Endpoint {
    pub fn joined(&self, suffix: &str) -> String {
        format!("{}{}", self.path, suffix)
    }

    pub fn authority(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }
}

fn env_nonempty(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn home() -> Option<PathBuf> {
    env_nonempty("HOME").map(PathBuf::from)
}

/// Default location of the machine-local config, outside any repository.
pub fn default_config_path() -> Option<PathBuf> {
    home().map(|home| {
        home.join("ai_suite")
            .join("configs")
            .join("omlx")
            .join("env.json")
    })
}

/// The config file in effect, if any: explicit `OMLX_CONFIG`, else the default
/// path when it exists.
pub fn config_path() -> Option<PathBuf> {
    if let Some(explicit) = env_nonempty("OMLX_CONFIG") {
        return Some(PathBuf::from(explicit));
    }
    let candidate = default_config_path()?;
    if candidate.is_file() {
        Some(candidate)
    } else {
        None
    }
}

pub fn settings_path() -> PathBuf {
    match env_nonempty("OMLX_SETTINGS_PATH") {
        Some(path) => PathBuf::from(path),
        None => match home() {
            Some(home) => home.join(".omlx").join("settings.json"),
            None => PathBuf::from(".omlx/settings.json"),
        },
    }
}

fn read_json(path: &Path, what: &str) -> Result<Value, String> {
    let text = fs::read_to_string(path)
        .map_err(|err| format!("cannot read {what} {}: {err}", path.display()))?;
    if text.trim().is_empty() {
        return Err(format!("{what} {} is empty", path.display()));
    }
    serde_json::from_str(&text)
        .map_err(|err| format!("{what} {} is not valid JSON: {err}", path.display()))
}

fn load_settings() -> Result<Option<Value>, String> {
    let path = settings_path();
    if !path.is_file() {
        return Ok(None);
    }
    read_json(&path, "settings file").map(Some)
}

fn no_config_error() -> String {
    let location = default_config_path()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "~/ai_suite/configs/omlx/env.json".to_string());
    format!(
        "no OMLX server configured: neither OMLX_BASE_URL nor {location} nor {} provides one\n  hint: run `bash/init-config.sh`, or export OMLX_BASE_URL=http://{DEFAULT_HOST}:{DEFAULT_PORT}/v1 (and OMLX_API_KEY=<key>)",
        settings_path().display()
    )
}

/// Where the key comes from, decided without touching the secret itself.
#[derive(Clone, Debug, PartialEq)]
enum KeyChoice {
    Missing,
    Literal(String, String),
    FromFile(String, String),
}

fn text_of(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
}

/// Decide base URL and key origin from already-loaded inputs. Pure: no IO, so
/// every precedence combination is testable.
fn decide(
    env_base_url: Option<&str>,
    env_api_key: Option<&str>,
    file: Option<&Value>,
    settings: Option<&Value>,
    config_path: Option<&Path>,
    settings_path: &Path,
) -> Result<(String, String, KeyChoice), String> {
    let (base_url, base_url_source) = if let Some(url) = env_base_url {
        (url.trim().to_string(), "OMLX_BASE_URL".to_string())
    } else if let Some(url) = file.and_then(|value| text_of(value, "base_url")) {
        let source = config_path
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "config file".to_string());
        (url, source)
    } else if let Some(value) = settings {
        let host = value
            .pointer("/server/host")
            .and_then(Value::as_str)
            .unwrap_or(DEFAULT_HOST);
        let port = value
            .pointer("/server/port")
            .and_then(Value::as_u64)
            .map(|port| port as u16)
            .unwrap_or(DEFAULT_PORT);
        (
            format!("http://{host}:{port}/v1"),
            settings_path.display().to_string(),
        )
    } else {
        return Err(no_config_error());
    };

    let file_source = config_path
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "config file".to_string());
    let key = if let Some(key) = env_api_key {
        KeyChoice::Literal(key.trim().to_string(), "OMLX_API_KEY".to_string())
    } else if let Some(key) = file.and_then(|value| text_of(value, "api_key")) {
        KeyChoice::Literal(key, file_source.clone())
    } else if let Some(spec) = file.and_then(|value| text_of(value, "api_key_from")) {
        KeyChoice::FromFile(spec, file_source)
    } else if let Some(key) = settings
        .and_then(|value| value.pointer("/auth/api_key"))
        .and_then(Value::as_str)
        .map(|key| key.trim().to_string())
        .filter(|key| !key.is_empty())
    {
        KeyChoice::Literal(key, settings_path.display().to_string())
    } else {
        KeyChoice::Missing
    };

    Ok((base_url, base_url_source, key))
}

/// Resolve `"<path>#<json-pointer>"`, or a plain file whose whole content is the
/// secret. A leading `~/` is expanded so the spec stays readable.
pub fn resolve_key_from(spec: &str) -> Result<String, String> {
    let (raw_path, pointer) = match spec.split_once('#') {
        Some((path, pointer)) => (path, Some(pointer)),
        None => (spec, None),
    };
    let expanded = if let Some(rest) = raw_path.trim().strip_prefix("~/") {
        match home() {
            Some(home) => home.join(rest),
            None => {
                return Err(format!(
                    "cannot expand ~ in api_key_from {spec:?}: HOME is not set"
                ))
            }
        }
    } else {
        PathBuf::from(raw_path.trim())
    };
    let text = fs::read_to_string(&expanded).map_err(|err| {
        format!(
            "api_key_from {spec:?}: cannot read {}: {err}",
            expanded.display()
        )
    })?;
    match pointer {
        None => {
            let key = text.trim().to_string();
            if key.is_empty() {
                return Err(format!(
                    "api_key_from {spec:?}: {} is empty",
                    expanded.display()
                ));
            }
            Ok(key)
        }
        Some(pointer) => {
            let value: Value = serde_json::from_str(&text).map_err(|err| {
                format!(
                    "api_key_from {spec:?}: {} is not valid JSON: {err}",
                    expanded.display()
                )
            })?;
            let pointer = if pointer.starts_with('/') {
                pointer.to_string()
            } else {
                format!("/{pointer}")
            };
            value
                .pointer(&pointer)
                .and_then(Value::as_str)
                .map(|key| key.trim().to_string())
                .filter(|key| !key.is_empty())
                .ok_or_else(|| {
                    format!(
                        "api_key_from {spec:?}: {} has no string at {pointer}",
                        expanded.display()
                    )
                })
        }
    }
}

pub fn resolve() -> Result<Config, String> {
    let path = config_path();
    let file = match &path {
        Some(path) => Some(read_json(path, "config file")?),
        None => None,
    };
    let settings = load_settings()?;
    let env_base_url = env_nonempty("OMLX_BASE_URL");
    let env_api_key = env_nonempty("OMLX_API_KEY");
    let settings_path = settings_path();

    let (base_url, base_url_source, key_choice) = decide(
        env_base_url.as_deref(),
        env_api_key.as_deref(),
        file.as_ref(),
        settings.as_ref(),
        path.as_deref(),
        &settings_path,
    )?;

    let (api_key, api_key_source) = match key_choice {
        KeyChoice::Missing => (None, "missing".to_string()),
        KeyChoice::Literal(key, source) => (Some(key), source),
        KeyChoice::FromFile(spec, source) => {
            (Some(resolve_key_from(&spec)?), format!("{source} ({spec})"))
        }
    };

    // A literal key in the config file deserves a mode check: warn, never
    // fail — the file is machine-local and the operator may have a reason.
    warn_insecure_config_file(path.as_deref(), file.as_ref());

    let endpoint = parse_base_url_checked(&base_url, allow_insecure_base_url()?)?;
    let model = file.as_ref().and_then(|value| text_of(value, "model"));
    let paths = Paths::from_file(file.as_ref());

    let limits_env =
        env_nonempty("OMLX_LIMITS_JSON").and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
    let limits = decide_limits(limits_env.as_ref(), file.as_ref())?;

    let serve_env =
        env_nonempty("OMLX_SERVE_JSON").and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
    let serve = decide_serve(serve_env.as_ref(), file.as_ref())?;

    Ok(Config {
        base_url,
        endpoint,
        api_key,
        base_url_source,
        api_key_source,
        config_file: path,
        model,
        paths,
        limits,
        serve,
    })
}

/// Set `model` in an existing config file, atomically and keeping its mode.
/// Used by `setup`; never creates a file with invented values.
pub fn set_model_in_file(path: &Path, model: &str) -> Result<(), String> {
    let mut value: Value = if path.is_file() {
        read_json(path, "config file")?
    } else {
        return Err(format!("no config file at {}", path.display()));
    };
    let object = value
        .as_object_mut()
        .ok_or_else(|| format!("{} is not a JSON object", path.display()))?;
    object.insert("model".to_string(), Value::String(model.to_string()));
    let rendered = serde_json::to_string_pretty(&value)
        .map_err(|err| format!("cannot serialize the config: {err}"))?;

    let mode = fs::metadata(path).ok().map(|meta| {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o777
    });
    let temporary = path.with_extension("json.tmp");
    fs::write(&temporary, format!("{rendered}\n"))
        .map_err(|err| format!("cannot write {}: {err}", temporary.display()))?;
    if let Some(mode) = mode {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&temporary, fs::Permissions::from_mode(mode));
    }
    fs::rename(&temporary, path)
        .map_err(|err| format!("cannot replace {}: {err}", path.display()))?;
    Ok(())
}

/// Environment opt-in for cleartext upstream URLs. Off by default: an API
/// key must never travel in cleartext off this machine.
///
/// Only an explicit affirmative value counts (`1`, `true`, `yes`, `on`;
/// case-insensitive, surrounding whitespace ignored); `0`, `false`, `no` and
/// `off` explicitly turn it back off. Any other non-empty value is a typo or
/// a placeholder and is refused (see `validate_insecure_opt_in`), never
/// silently honoured.
fn is_insecure_opt_in(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// Refuse a non-empty environment value that is neither an accepted
/// affirmative value nor an explicit negative, with a message naming both.
fn validate_insecure_opt_in(value: &str) -> Result<(), String> {
    let trimmed = value.trim().to_ascii_lowercase();
    if trimmed.is_empty()
        || matches!(trimmed.as_str(), "0" | "false" | "no" | "off")
        || is_insecure_opt_in(value)
    {
        return Ok(());
    }
    Err(format!(
        "{ALLOW_INSECURE_ENV}={value:?} is not an accepted opt-in value: the accepted affirmative values are 1, true, yes and on (case-insensitive, surrounding whitespace ignored); 0, false, no and off explicitly turn it off. Any other value is refused instead of silently enabling cleartext"
    ))
}

/// True when the environment explicitly opted into cleartext `http://`
/// (`OMLX_ALLOW_INSECURE_BASE_URL`). An absent or empty variable means no
/// override; a non-empty value that is neither an accepted affirmative value
/// nor an explicit negative is an error, not a silent enable.
pub fn allow_insecure_base_url() -> Result<bool, String> {
    match env_nonempty(ALLOW_INSECURE_ENV) {
        Some(value) => validate_insecure_opt_in(&value).map(|()| is_insecure_opt_in(&value)),
        None => Ok(false),
    }
}

/// Environment variable that permits cleartext `http://` base URLs to
/// non-loopback hosts. Named in the crate's `OMLX_*` style, documented in
/// the README next to `OMLX_BASE_URL`.
pub const ALLOW_INSECURE_ENV: &str = "OMLX_ALLOW_INSECURE_BASE_URL";

/// Validate a base URL under the default policy: plain `http://` is accepted
/// only for a loopback host (`localhost`, `127.0.0.0/8`, `::1`). Any other
/// plain-http host is refused with the override named, because the request
/// line would otherwise carry `Authorization: Bearer <key>` in cleartext.
///
/// `https://` stays refused: this client has no TLS stack and speaks plain
/// TCP only, so accepting an https URL would either fail to connect or —
/// worse — send the API key in cleartext to a port that expects TLS.
/// What follows from that: a remote non-loopback host is reachable only
/// over plain `http://` with the explicit opt-in, cleartext key included.
pub fn parse_base_url(raw: &str) -> Result<Endpoint, String> {
    parse_base_url_checked(raw, false)
}

/// The policy-carrying parse. `allow_insecure` admits plain `http://` to any
/// host; without it, only loopback hosts are admitted.
pub fn parse_base_url_checked(raw: &str, allow_insecure: bool) -> Result<Endpoint, String> {
    let trimmed = raw.trim();
    let trimmed = trimmed.trim_end_matches('/');
    let rest = trimmed
        .strip_prefix("http://")
        .ok_or_else(|| {
            format!(
                "unsupported base URL {raw:?}: https:// is not supported — this client has no TLS stack and speaks plain TCP only, so it cannot reach a TLS port. A remote non-loopback host is reachable only over plain http:// with {ALLOW_INSECURE_ENV}=1, which sends the API key in cleartext; loopback hosts need no opt-in"
            )
        })?;
    let (authority, path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, ""),
    };
    if authority.is_empty() {
        return Err(format!("invalid base URL {raw:?}: missing host"));
    }
    if authority.contains('@') {
        return Err(format!(
            "invalid base URL {raw:?}: userinfo (user:pass@host) is not accepted — credentials belong in OMLX_API_KEY or the config file's api_key/api_key_from"
        ));
    }
    let (host, port) = split_host_port(authority, raw)?;
    if !allow_insecure && !is_loopback_host(&host) {
        return Err(format!(
            "refusing base URL {raw:?}: plain http:// to non-loopback host {host:?} would send the API key in cleartext; override with {ALLOW_INSECURE_ENV}=1 or point at a loopback host"
        ));
    }
    Ok(Endpoint {
        host,
        port,
        path: path.to_string(),
    })
}

/// Split an authority into host and port. An IPv6 literal keeps its brackets
/// (`[::1]:8000`): they are what makes the `Host` header unambiguous, and
/// the resolver strips them at connect time.
fn split_host_port(authority: &str, raw: &str) -> Result<(String, u16), String> {
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, tail) = rest.split_once(']').ok_or_else(|| {
            format!("invalid base URL {raw:?}: unterminated IPv6 literal {authority:?}")
        })?;
        if host.is_empty() {
            return Err(format!("invalid base URL {raw:?}: empty IPv6 literal"));
        }
        let port = match tail {
            "" => 80,
            tail => {
                let port = tail.strip_prefix(':').ok_or_else(|| {
                    format!("invalid base URL {raw:?}: garbage after IPv6 literal {authority:?}")
                })?;
                port.parse::<u16>()
                    .map_err(|_| format!("invalid base URL {raw:?}: bad port {port:?}"))?
            }
        };
        return Ok((format!("[{host}]"), port));
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => {
            if host.contains(':') {
                return Err(format!(
                    "invalid base URL {raw:?}: bare IPv6 addresses must be bracketed, like http://[::1]:8000/v1"
                ));
            }
            let port = port
                .parse::<u16>()
                .map_err(|_| format!("invalid base URL {raw:?}: bad port {port:?}"))?;
            (host.to_string(), port)
        }
        None => (authority.to_string(), 80),
    };
    if host.is_empty() {
        return Err(format!("invalid base URL {raw:?}: missing host"));
    }
    Ok((host, port))
}

/// Loopback means `localhost`, any `127.0.0.0/8` address or `::1`, with or
/// without brackets.
fn is_loopback_host(host: &str) -> bool {
    let bare = host
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(host);
    if bare.eq_ignore_ascii_case("localhost") {
        return true;
    }
    bare.parse::<std::net::IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

/// True when the config file carries a literal `api_key` (not `api_key_from`,
/// which points elsewhere and never duplicates the secret).
fn file_has_literal_key(file: Option<&Value>) -> bool {
    file.and_then(|value| text_of(value, "api_key")).is_some()
}

/// The warning to print when the config file that carries a literal `api_key`
/// is group/other accessible. Unix-gated so non-unix targets still compile.
#[cfg(unix)]
fn insecure_mode_warning(path: &Path) -> Option<String> {
    use std::os::unix::fs::PermissionsExt;
    let mode = fs::metadata(path).ok()?.permissions().mode() & 0o077;
    if mode == 0 {
        return None;
    }
    Some(format!(
        "config file {} is group/other accessible (mode & 0o077 = {:o}) and carries a literal api_key — run: chmod 600 {}",
        path.display(),
        mode,
        path.display()
    ))
}

/// Warn (never fail) about a world-readable config file holding a literal key.
#[cfg(unix)]
fn warn_insecure_config_file(path: Option<&Path>, file: Option<&Value>) {
    if path.is_none() || !file_has_literal_key(file) {
        return;
    }
    let path = path.unwrap();
    if let Some(warning) = insecure_mode_warning(path) {
        eprintln!("omlx-client: {warning}");
    }
}

/// Non-unix targets: no mode to check.
#[cfg(not(unix))]
fn warn_insecure_config_file(_path: Option<&Path>, _file: Option<&Value>) {}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn settings() -> Value {
        json!({"server": {"host": "192.0.2.10", "port": 9100}, "auth": {"api_key": "from-settings"}})
    }

    fn decide_with(
        env_base: Option<&str>,
        env_key: Option<&str>,
        file: Option<&Value>,
        settings: Option<&Value>,
    ) -> (String, String, KeyChoice) {
        decide(
            env_base,
            env_key,
            file,
            settings,
            Some(Path::new("/tmp/env.json")),
            Path::new("/tmp/settings.json"),
        )
        .unwrap()
    }

    #[test]
    fn environment_beats_everything() {
        let file = json!({"base_url": "http://file:1234/v1", "api_key": "from-file"});
        let (url, url_source, key) = decide_with(
            Some("http://env:1/v1"),
            Some("from-env"),
            Some(&file),
            Some(&settings()),
        );
        assert_eq!(url, "http://env:1/v1");
        assert_eq!(url_source, "OMLX_BASE_URL");
        assert_eq!(
            key,
            KeyChoice::Literal("from-env".into(), "OMLX_API_KEY".into())
        );
    }

    #[test]
    fn config_file_beats_settings() {
        let file = json!({"base_url": "http://file:1234/v1", "api_key": "from-file"});
        let (url, url_source, key) = decide_with(None, None, Some(&file), Some(&settings()));
        assert_eq!(url, "http://file:1234/v1");
        assert_eq!(url_source, "/tmp/env.json");
        assert_eq!(
            key,
            KeyChoice::Literal("from-file".into(), "/tmp/env.json".into())
        );
    }

    #[test]
    fn settings_are_the_last_resort() {
        let (url, url_source, key) = decide_with(None, None, None, Some(&settings()));
        assert_eq!(url, "http://192.0.2.10:9100/v1");
        assert_eq!(url_source, "/tmp/settings.json");
        assert_eq!(
            key,
            KeyChoice::Literal("from-settings".into(), "/tmp/settings.json".into())
        );
    }

    #[test]
    fn env_key_combines_with_file_base_url() {
        let file = json!({"base_url": "http://file:1234/v1"});
        let (url, _, key) = decide_with(None, Some("from-env"), Some(&file), Some(&settings()));
        assert_eq!(url, "http://file:1234/v1");
        assert_eq!(
            key,
            KeyChoice::Literal("from-env".into(), "OMLX_API_KEY".into())
        );
    }

    #[test]
    fn api_key_from_is_deferred_to_the_file() {
        let file = json!({"base_url": "http://file:1/v1", "api_key_from": "~/.omlx/settings.json#/auth/api_key"});
        let (_, _, key) = decide_with(None, None, Some(&file), None);
        assert_eq!(
            key,
            KeyChoice::FromFile(
                "~/.omlx/settings.json#/auth/api_key".into(),
                "/tmp/env.json".into()
            )
        );
    }

    #[test]
    fn missing_configuration_explains_itself() {
        let err = decide(
            None,
            None,
            None,
            None,
            None,
            Path::new("/tmp/settings.json"),
        )
        .unwrap_err();
        assert!(err.contains("OMLX_BASE_URL"), "{err}");
        assert!(err.contains("env.json"), "{err}");
        assert!(err.contains("init-config.sh"), "{err}");
    }

    #[test]
    fn missing_key_is_reported_as_missing_not_as_empty() {
        let file = json!({"base_url": "http://file:1/v1"});
        let (_, _, key) = decide_with(None, None, Some(&file), None);
        assert_eq!(key, KeyChoice::Missing);
    }

    #[test]
    fn parses_url_with_path_and_port() {
        let endpoint = parse_base_url("http://127.0.0.1:8000/v1").unwrap();
        assert_eq!(
            endpoint,
            Endpoint {
                host: "127.0.0.1".into(),
                port: 8000,
                path: "/v1".into()
            }
        );
        assert_eq!(endpoint.joined("/models"), "/v1/models");
        assert_eq!(endpoint.authority(), "127.0.0.1:8000");
    }

    #[test]
    fn trims_trailing_slash() {
        let endpoint = parse_base_url("http://localhost:9100/v1/").unwrap();
        assert_eq!(endpoint.path, "/v1");
        assert_eq!(endpoint.port, 9100);
    }

    #[test]
    fn defaults_port_and_path() {
        // Non-loopback needs the explicit opt-in; the port/path defaults are
        // what this test is about.
        let endpoint = parse_base_url_checked("http://omlx.local", true).unwrap();
        assert_eq!(endpoint.port, 80);
        assert_eq!(endpoint.path, "");
        assert_eq!(endpoint.joined("/models"), "/models");
    }

    #[test]
    fn rejects_https_with_explanation() {
        let err = parse_base_url("https://127.0.0.1:8000/v1").unwrap_err();
        assert!(err.contains("http://"), "{err}");
        // The refusal states WHY (no TLS stack) and what follows (a remote
        // non-loopback host is only reachable over plain http, cleartext).
        assert!(err.contains("no TLS stack"), "{err}");
        assert!(err.contains(ALLOW_INSECURE_ENV), "{err}");
    }

    #[test]
    fn rejects_bad_port() {
        assert!(parse_base_url("http://127.0.0.1:notaport/v1").is_err());
    }

    #[test]
    fn base_url_matrix_accepts_loopback_plain_http() {
        for raw in [
            "http://localhost:8000/v1",
            "http://LOCALHOST:8000/v1",
            "http://127.0.0.1:8000/v1",
            "http://127.9.8.7:8000/v1",
            "http://[::1]:8000/v1",
        ] {
            assert!(parse_base_url(raw).is_ok(), "{raw} must be accepted");
        }
    }

    #[test]
    fn base_url_matrix_refuses_cleartext_to_non_loopback_with_the_override_named() {
        for raw in [
            "http://omlx.local/v1",
            "http://192.0.2.10:9100/v1",
            "http://[2001:db8::1]/v1",
        ] {
            let err = parse_base_url(raw).unwrap_err();
            assert!(err.contains("OMLX_ALLOW_INSECURE_BASE_URL"), "{raw}: {err}");
            assert!(err.contains("cleartext"), "{raw}: {err}");
        }
        // The opt-in admits the same URLs.
        assert!(parse_base_url_checked("http://omlx.local/v1", true).is_ok());
    }

    #[test]
    fn base_url_matrix_rejects_userinfo() {
        let err = parse_base_url("http://user:pass@127.0.0.1:8000/v1").unwrap_err();
        assert!(err.contains("userinfo"), "{err}");
        assert!(parse_base_url_checked("http://user@omlx.local/v1", true).is_err());
    }

    #[test]
    fn base_url_matrix_handles_ipv6_literals() {
        let endpoint = parse_base_url("http://[::1]:8000/v1").unwrap();
        // The brackets stay: they make the Host header unambiguous.
        assert_eq!(endpoint.host, "[::1]");
        assert_eq!(endpoint.port, 8000);
        assert_eq!(endpoint.authority(), "[::1]:8000");
        let endpoint = parse_base_url("http://[::1]").unwrap();
        assert_eq!(endpoint.port, 80);
        assert!(
            parse_base_url("http://[::1").is_err(),
            "unterminated literal"
        );
        assert!(
            parse_base_url("http://[]:8000/v1").is_err(),
            "empty literal"
        );
        assert!(
            parse_base_url("http://::1:8000/v1").is_err(),
            "bare IPv6 must be bracketed"
        );
    }

    #[test]
    fn the_insecure_opt_in_is_explicit() {
        assert!(!is_insecure_opt_in(""));
        assert!(!is_insecure_opt_in("0"));
        assert!(!is_insecure_opt_in("false"));
        assert!(!is_insecure_opt_in("no"));
        assert!(!is_insecure_opt_in("off"));
        assert!(is_insecure_opt_in("1"));
        assert!(is_insecure_opt_in("true"));
        assert!(is_insecure_opt_in("YES"));
    }

    #[test]
    fn the_insecure_opt_in_refuses_typos_and_placeholders() {
        // A placeholder or typo must not silently enable cleartext: only an
        // explicit affirmative value counts.
        assert!(!is_insecure_opt_in("changeme"));
        assert!(!is_insecure_opt_in("ture"));
        assert!(!is_insecure_opt_in("1x"));
        // The existing affirmative case stays affirmative.
        assert!(is_insecure_opt_in("1"));
        assert!(is_insecure_opt_in("true"));
        assert!(is_insecure_opt_in("YES"));
    }

    #[test]
    fn the_insecure_opt_in_refusal_names_the_accepted_values() {
        let err = validate_insecure_opt_in("changeme").unwrap_err();
        assert!(err.contains(ALLOW_INSECURE_ENV), "{err}");
        // The refusal names the accepted affirmative values.
        assert!(err.contains("1") && err.contains("true"), "{err}");
        assert!(err.contains("yes") && err.contains("on"), "{err}");
        // Explicit negatives and the empty value stay valid refusals.
        assert!(validate_insecure_opt_in("").is_ok());
        assert!(validate_insecure_opt_in("0").is_ok());
        assert!(validate_insecure_opt_in("false").is_ok());
        assert!(validate_insecure_opt_in("off").is_ok());
        // Affirmative values: case-insensitive, whitespace-tolerant.
        assert!(validate_insecure_opt_in("1").is_ok());
        assert!(validate_insecure_opt_in(" TRUE ").is_ok());
        assert!(validate_insecure_opt_in("Yes").is_ok());
    }

    #[test]
    fn debug_redacts_the_api_key() {
        let secret = "sk-super-secret-1234567890";
        let config = Config {
            base_url: "http://127.0.0.1:8000/v1".into(),
            endpoint: parse_base_url("http://127.0.0.1:8000/v1").unwrap(),
            api_key: Some(secret.into()),
            base_url_source: "OMLX_BASE_URL".into(),
            api_key_source: "OMLX_API_KEY".into(),
            config_file: None,
            model: None,
            paths: Paths::default(),
            limits: Limits::default(),
            serve: ServeConfig::default(),
        };
        let rendered = format!("{config:?}");
        // The invariant: the secret's content never appears in `Debug`,
        // while its presence and length may. Every expectation derives
        // from the secret's own content, not from whatever formatting
        // happens to be produced (a hard-coded "N chars" assertion just
        // pins the current rendering and goes stale with it).
        assert!(!rendered.contains(secret), "{rendered}");
        assert!(!rendered.contains("super-secret"), "{rendered}");
        assert!(!rendered.contains("1234567890"), "{rendered}");
        // Length may appear; derive it from the secret, never hard-code it.
        let length = secret.chars().count().to_string();
        assert!(rendered.contains(&length), "length may show: {rendered}");
        // Without a key the field renders as absent, still no leak.
        let mut without = config.clone();
        without.api_key = None;
        let rendered = format!("{without:?}");
        assert!(!rendered.contains(secret), "{rendered}");
    }

    #[cfg(unix)]
    #[test]
    fn warns_only_when_the_config_file_is_group_or_other_accessible() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("omlx-perm-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("env.json");
        fs::write(&path, "{}").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(
            insecure_mode_warning(&path).is_none(),
            "0600 must stay silent"
        );
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let warning = insecure_mode_warning(&path).expect("0644 must warn");
        assert!(warning.contains("chmod 600"), "{warning}");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o666)).unwrap();
        assert!(insecure_mode_warning(&path).is_some(), "0666 must warn");
        fs::remove_file(&path).unwrap();
        fs::remove_dir(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn the_mode_check_only_cares_about_literal_keys_in_the_file() {
        let file = json!({"api_key": "literal"});
        assert!(file_has_literal_key(Some(&file)));
        let via_pointer = json!({"api_key_from": "~/secret"});
        assert!(!file_has_literal_key(Some(&via_pointer)));
        assert!(!file_has_literal_key(None));
    }

    #[test]
    fn paths_default_to_the_openai_names() {
        let paths = Paths::from_file(None);
        assert_eq!(paths.models, "/models");
        assert_eq!(paths.chat, "/chat/completions");
    }

    #[test]
    fn paths_can_be_overridden_one_by_one() {
        let file = json!({"paths": {"models": "/catalog", "chat": "/complete"}});
        let paths = Paths::from_file(Some(&file));
        assert_eq!(paths.models, "/catalog");
        assert_eq!(paths.chat, "/complete");
    }

    #[test]
    fn blank_path_names_fall_back_to_the_default() {
        let file = json!({"paths": {"models": "   "}});
        assert_eq!(Paths::from_file(Some(&file)).models, "/models");
    }

    #[test]
    fn default_config_path_lives_outside_repositories() {
        if let Some(path) = default_config_path() {
            assert!(
                path.ends_with("ai_suite/configs/omlx/env.json"),
                "{}",
                path.display()
            );
        }
    }

    #[test]
    fn limits_default_to_the_prior_wiring_contract() {
        let limits = Limits::default();
        assert_eq!(limits.max_concurrent, 16);
        assert_eq!(limits.max_requests_per_minute, None);
        // Token-aware admission is opt-in: no token budget by default.
        assert_eq!(limits.max_tokens_per_minute, None);
        // The slot TTL equals the read timeout: a live generation is never a zombie.
        assert_eq!(limits.slot_ttl, READ_TIMEOUT);
    }

    #[test]
    fn token_budget_layers_like_the_rest_of_the_limits() {
        // Default: disabled.
        assert_eq!(Limits::default().max_tokens_per_minute, None);
        // Config file supplies it.
        let file = json!({"limits": {"max_tokens_per_minute": 4000}});
        assert_eq!(
            decide_limits(None, Some(&file))
                .unwrap()
                .max_tokens_per_minute,
            Some(4000)
        );
        // Environment wins per field; untouched fields survive from the file.
        let env = json!({"max_tokens_per_minute": 2000});
        let limits = decide_limits(Some(&env), Some(&file)).unwrap();
        assert_eq!(limits.max_tokens_per_minute, Some(2000));
        // Environment alone over the default.
        assert_eq!(
            decide_limits(Some(&env), None)
                .unwrap()
                .max_tokens_per_minute,
            Some(2000)
        );
    }

    #[test]
    fn limits_come_from_the_config_file() {
        let file = json!({"limits": {"max_concurrent": 4, "max_requests_per_minute": 30, "slot_ttl_secs": 60}});
        let limits = decide_limits(None, Some(&file)).unwrap();
        assert_eq!(limits.max_concurrent, 4);
        assert_eq!(limits.max_requests_per_minute, Some(30));
        assert_eq!(limits.slot_ttl, Duration::from_secs(60));
    }

    #[test]
    fn limits_environment_beats_file_per_field() {
        let file = json!({"limits": {"max_concurrent": 4, "max_requests_per_minute": 30}});
        let env = json!({"limits": {"max_concurrent": 2}});
        let limits = decide_limits(Some(&env), Some(&file)).unwrap();
        assert_eq!(limits.max_concurrent, 2);
        // Untouched fields survive from the file.
        assert_eq!(limits.max_requests_per_minute, Some(30));
    }

    #[test]
    fn limits_environment_accepts_the_bare_object_too() {
        // OMLX_LIMITS_JSON carries the limits object itself.
        let file = json!({"limits": {"max_concurrent": 4}});
        let env = json!({"max_concurrent": 2, "max_requests_per_minute": 30});
        let limits = decide_limits(Some(&env), Some(&file)).unwrap();
        assert_eq!(limits.max_concurrent, 2);
        assert_eq!(limits.max_requests_per_minute, Some(30));
    }

    #[test]
    fn limits_environment_beats_defaults() {
        let env = json!({"limits": {"max_concurrent": 0}});
        let limits = decide_limits(Some(&env), None).unwrap();
        assert_eq!(limits.max_concurrent, 0);
    }

    #[test]
    fn limits_file_beats_defaults() {
        let file = json!({"limits": {"max_concurrent": 0}});
        let limits = decide_limits(None, Some(&file)).unwrap();
        assert_eq!(limits.max_concurrent, 0);
    }

    /// R6 wiring: the limits object gains `max_waiters`, `mode` and
    /// `enforce_permille`, layered like the rest (env > file > defaults)
    /// and passed through to the adapter config.
    #[test]
    fn r6_limits_round_trip_through_the_layers() {
        // Defaults: unbounded queue, enforce mode, full permille.
        let limits = Limits::default();
        assert_eq!(limits.max_waiters, None);
        assert_eq!(limits.mode, "enforce");
        assert_eq!(limits.enforce_permille, 1000);
        let config = limits
            .try_adapter_config()
            .expect("the defaults build a valid adapter config");
        assert_eq!(
            config.mode,
            jai_inference_rate_limiter_adapter::Mode::Enforce
        );
        assert_eq!(config.enforce_permille, 1000);
        assert_eq!(config.max_waiters, None);

        // The config file supplies all three.
        let file = json!({"limits": {
            "max_waiters": 3,
            "mode": "shadow",
            "enforce_permille": 500
        }});
        let limits = decide_limits(None, Some(&file)).unwrap();
        assert_eq!(limits.max_waiters, Some(3));
        assert_eq!(limits.mode, "shadow");
        assert_eq!(limits.enforce_permille, 500);
        let config = limits.try_adapter_config().expect("valid limits");
        assert_eq!(
            config.mode,
            jai_inference_rate_limiter_adapter::Mode::Shadow
        );
        assert_eq!(config.enforce_permille, 500);
        assert_eq!(config.max_waiters, Some(3));

        // Environment wins per field; untouched fields survive from the file.
        let env = json!({"limits": {"mode": "enforce", "enforce_permille": 250}});
        let limits = decide_limits(Some(&env), Some(&file)).unwrap();
        assert_eq!(limits.mode, "enforce");
        assert_eq!(limits.enforce_permille, 250);
        assert_eq!(
            limits.max_waiters,
            Some(3),
            "an absent env key keeps the file value"
        );

        // The bare env object shape works too.
        let env = json!({"max_waiters": 0, "mode": "shadow"});
        let limits = decide_limits(Some(&env), None).unwrap();
        assert_eq!(limits.max_waiters, Some(0));
        assert_eq!(limits.mode, "shadow");
    }

    /// An unknown mode is refused with an actionable message naming the key
    /// and its accepted values; the permille boundaries 0 and 1000 stay
    /// valid and out-of-range values are refused naming the key.
    #[test]
    fn r6_limits_validation_names_the_offending_key() {
        let limits = Limits {
            mode: "silently".to_string(),
            ..Limits::default()
        };
        let err = limits
            .try_adapter_config()
            .expect_err("an unknown mode must be rejected");
        assert!(err.contains("mode"), "{err}");
        assert!(err.contains("enforce"), "{err}");
        assert!(err.contains("shadow"), "{err}");
        assert!(err.contains("silently"), "{err}");

        // The permille is validated by the adapter builder, which names the
        // key; the boundaries remain valid.
        let limits = Limits {
            enforce_permille: 1001,
            ..Limits::default()
        };
        let err = limits
            .try_adapter_config()
            .expect_err("an out-of-range permille must be rejected");
        assert!(err.contains("enforce_permille"), "{err}");
        for ok in [0u16, 1000] {
            let limits = Limits {
                enforce_permille: ok,
                ..Limits::default()
            };
            limits
                .try_adapter_config()
                .expect("the permille boundary is valid");
        }
    }

    #[test]
    fn serve_defaults_to_8082() {
        let serve = decide_serve(None, None).unwrap();
        assert_eq!(serve, ServeConfig::default());
        assert_eq!(serve.port, 8082);
    }

    #[test]
    fn serve_port_comes_from_the_config_file() {
        let file = json!({"serve": {"port": 9100}});
        assert_eq!(decide_serve(None, Some(&file)).unwrap().port, 9100);
    }

    #[test]
    fn serve_environment_beats_file() {
        let file = json!({"serve": {"port": 9100}});
        let env = json!({"serve": {"port": 9200}});
        assert_eq!(decide_serve(Some(&env), Some(&file)).unwrap().port, 9200);
        // The bare object shape works too.
        let env = json!({"port": 9300});
        assert_eq!(decide_serve(Some(&env), Some(&file)).unwrap().port, 9300);
    }

    #[test]
    fn serve_ignores_out_of_range_ports() {
        let file = json!({"serve": {"port": 0}});
        assert_eq!(decide_serve(None, Some(&file)).unwrap().port, 8082);
        let file = json!({"serve": {"port": 70000}});
        assert_eq!(decide_serve(None, Some(&file)).unwrap().port, 8082);
    }

    /// The connection bound layers like the rest (S1, ODD
    /// audit-consolidation-4 T1): the finite default, config file supplies
    /// it, environment wins per field, and `0` is the explicit opt-out back
    /// to the historical unbounded behaviour.
    #[test]
    fn serve_connection_limit_layers_like_the_rest() {
        assert_eq!(
            ServeConfig::default().max_connections,
            Some(256),
            "the default is 256"
        );
        let file = json!({"serve": {"max_connections": 64}});
        assert_eq!(
            decide_serve(None, Some(&file)).unwrap().max_connections,
            Some(64)
        );
        let env = json!({"max_connections": 32});
        assert_eq!(
            decide_serve(Some(&env), Some(&file))
                .unwrap()
                .max_connections,
            Some(32)
        );
        // The bare object shape works too.
        let env = json!({"max_connections": 16});
        assert_eq!(
            decide_serve(Some(&env), None).unwrap().max_connections,
            Some(16)
        );
        // Zero is the explicit opt-out: the historical unbounded behaviour.
        let file = json!({"serve": {"max_connections": 0}});
        assert_eq!(
            decide_serve(None, Some(&file)).unwrap().max_connections,
            None
        );
    }

    /// S1 (ODD audit-consolidation-4 T1): `serve.max_connections` joins the
    /// strict keys — a set-but-invalid value is refused at startup with an
    /// error naming the key, never silently defaulted. `0` stays a valid
    /// value (the explicit opt-out). An explicit `null` is the conventional
    /// unset marker and is not refused (R4-CONN-GATE-NULL-REFUSAL).
    #[test]
    fn the_connection_bound_is_refused_when_set_but_invalid() {
        for bad in [json!(-1), json!("soon"), json!(1.5)] {
            let file = json!({"serve": {"max_connections": bad}});
            let err =
                decide_serve(None, Some(&file)).expect_err("a set-but-invalid value is refused");
            assert!(err.contains("max_connections"), "{bad}: {err}");
        }
        // Zero is valid: the explicit "unbounded" opt-out.
        let file = json!({"serve": {"max_connections": 0}});
        assert_eq!(
            decide_serve(None, Some(&file)).unwrap().max_connections,
            None
        );
    }

    /// R4-CONN-GATE-NULL-REFUSAL: an explicit `null` for
    /// `serve.max_connections` is the conventional unset marker — the
    /// default (256) is kept, the value is not refused. Every other
    /// set-but-invalid value is still refused (see the test above).
    #[test]
    fn serve_max_connections_null_means_unset() {
        // File layer: null keeps the default.
        let file = json!({"serve": {"max_connections": null}});
        assert_eq!(
            decide_serve(None, Some(&file)).unwrap().max_connections,
            Some(256),
            "an explicit null means unset: the default 256 is kept"
        );
        // Env layer: the same.
        let env = json!({"max_connections": null});
        assert_eq!(
            decide_serve(Some(&env), None).unwrap().max_connections,
            Some(256)
        );
        // A null does not shadow a real env value.
        let env = json!({"max_connections": 32});
        assert_eq!(
            decide_serve(Some(&env), Some(&file))
                .unwrap()
                .max_connections,
            Some(32)
        );
    }

    /// S4/T4: the adaptive controller block layers like the rest of the
    /// limits (env > file > defaults) and defaults to disabled — byte-
    /// identical proxy behavior until an operator opts in.
    #[test]
    fn adaptive_config_layers_and_defaults_to_disabled() {
        // Default: disabled, with bounded defaults.
        let adaptive = AdaptiveConfig::default();
        assert!(!adaptive.enabled);
        assert_eq!(adaptive.interval_secs, 5);
        assert_eq!(adaptive.floor_percent, 50);
        assert_eq!(adaptive.ceiling_percent, 150);
        assert!((adaptive.ewma_alpha - 0.3).abs() < f64::EPSILON);
        assert!((adaptive.high_threshold - 0.6).abs() < f64::EPSILON);
        assert!((adaptive.low_threshold - 0.25).abs() < f64::EPSILON);
        assert!((adaptive.extreme_threshold - 0.85).abs() < f64::EPSILON);
        assert_eq!(adaptive.extreme_samples, 3);
        assert_eq!(adaptive.concurrency_step, 1);
        assert!((adaptive.concurrency_decrease_factor - 0.75).abs() < f64::EPSILON);
        assert_eq!(adaptive.pause_rpm, 1);
        assert_eq!(adaptive.sampler_bin, None);

        // The config file supplies the block.
        let file = json!({"limits": {"adaptive": {"enabled": true, "interval_secs": 10, "floor_percent": 60}}});
        let limits = decide_limits(None, Some(&file)).unwrap();
        assert!(limits.adaptive.enabled);
        assert_eq!(limits.adaptive.interval_secs, 10);
        assert_eq!(limits.adaptive.floor_percent, 60);
        // Untouched fields keep their defaults.
        assert_eq!(limits.adaptive.ceiling_percent, 150);

        // Environment wins per field; untouched fields survive from the file.
        let env = json!({"adaptive": {"enabled": true, "ewma_alpha": 0.5}});
        let limits = decide_limits(Some(&env), Some(&file)).unwrap();
        assert!((limits.adaptive.ewma_alpha - 0.5).abs() < f64::EPSILON);
        assert_eq!(
            limits.adaptive.interval_secs, 10,
            "an absent env key keeps the file value"
        );

        // Out-of-range values are ignored, defaults kept (this layer's style).
        let file = json!({"limits": {"adaptive": {
            "interval_secs": 0,
            "floor_percent": 0,
            "ceiling_percent": 0,
            "ewma_alpha": 0.0,
            "extreme_samples": 0
        }}});
        let adaptive = decide_limits(None, Some(&file)).unwrap().adaptive;
        assert_eq!(adaptive.interval_secs, 5);
        assert_eq!(adaptive.floor_percent, 50);
        assert_eq!(adaptive.ceiling_percent, 150);
        assert!((adaptive.ewma_alpha - 0.3).abs() < f64::EPSILON);
        assert_eq!(adaptive.extreme_samples, 3);
    }

    /// S4/T4: the adaptive block validates like the rest — a degenerate
    /// configuration is refused with a message naming the offending key.
    #[test]
    fn adaptive_validation_names_the_offending_key() {
        let adaptive = AdaptiveConfig {
            enabled: true,
            ..AdaptiveConfig::default()
        };
        adaptive.validate().expect("the defaults are valid");

        let adaptive = AdaptiveConfig {
            floor_percent: 150,
            ..AdaptiveConfig::default()
        };
        let err = adaptive.validate().unwrap_err();
        assert!(err.contains("floor_percent"), "{err}");

        let adaptive = AdaptiveConfig {
            ceiling_percent: 40,
            ..AdaptiveConfig::default()
        };
        let err = adaptive.validate().unwrap_err();
        assert!(err.contains("ceiling_percent"), "{err}");

        let adaptive = AdaptiveConfig {
            low_threshold: 0.9,
            ..AdaptiveConfig::default()
        };
        let err = adaptive.validate().unwrap_err();
        assert!(err.contains("low_threshold"), "{err}");

        let adaptive = AdaptiveConfig {
            extreme_threshold: 0.5,
            ..AdaptiveConfig::default()
        };
        let err = adaptive.validate().unwrap_err();
        assert!(err.contains("extreme_threshold"), "{err}");

        let adaptive = AdaptiveConfig {
            extreme_samples: 0,
            ..AdaptiveConfig::default()
        };
        let err = adaptive.validate().unwrap_err();
        assert!(err.contains("extreme_samples"), "{err}");

        let adaptive = AdaptiveConfig {
            concurrency_decrease_factor: 0.0,
            ..AdaptiveConfig::default()
        };
        let err = adaptive.validate().unwrap_err();
        assert!(err.contains("concurrency_decrease_factor"), "{err}");

        let adaptive = AdaptiveConfig {
            pause_rpm: 0,
            ..AdaptiveConfig::default()
        };
        let err = adaptive.validate().unwrap_err();
        assert!(err.contains("pause_rpm"), "{err}");
    }

    /// S4/T4 config drift: the serve mechanics literals (body cap, log
    /// tail, stats window, completion reserve, token window/poll) become
    /// config keys whose defaults equal today's literals — byte-identical
    /// behavior until configured — layered env > file > defaults like the
    /// rest, and a set-but-invalid value is refused with a named error.
    #[test]
    fn serve_mechanics_defaults_equal_the_historical_literals() {
        let serve = ServeConfig::default();
        assert_eq!(serve.max_body_bytes, 64 * 1024 * 1024);
        assert_eq!(serve.log_tail_bytes, 32 * 1024);
        assert_eq!(serve.stats_window, 64);
        assert_eq!(serve.default_completion_reserve, 1024);
        assert_eq!(serve.token_window, Duration::from_secs(60));
        assert_eq!(serve.token_poll, Duration::from_millis(25));
    }

    #[test]
    fn serve_mechanics_keys_layer_env_over_file_over_defaults() {
        let file = json!({"serve": {
            "max_body_bytes": 1024,
            "log_tail_bytes": 512,
            "stats_window": 8,
            "default_completion_reserve": 256,
            "token_window_secs": 30,
            "token_poll_ms": 5
        }});
        let serve = decide_serve(None, Some(&file)).expect("the file values are valid");
        assert_eq!(serve.max_body_bytes, 1024);
        assert_eq!(serve.log_tail_bytes, 512);
        assert_eq!(serve.stats_window, 8);
        assert_eq!(serve.default_completion_reserve, 256);
        assert_eq!(serve.token_window, Duration::from_secs(30));
        assert_eq!(serve.token_poll, Duration::from_millis(5));
        // Environment wins per field; untouched fields survive from the file.
        let env = json!({"max_body_bytes": 2048});
        let serve = decide_serve(Some(&env), Some(&file)).expect("the env value is valid");
        assert_eq!(serve.max_body_bytes, 2048);
        assert_eq!(serve.stats_window, 8);
        // The bare env object shape works too, over the defaults.
        let env = json!({"stats_window": 4});
        let serve = decide_serve(Some(&env), None).expect("the env value is valid");
        assert_eq!(serve.stats_window, 4);
        assert_eq!(serve.max_body_bytes, 64 * 1024 * 1024);
    }

    #[test]
    fn serve_mechanics_refuse_a_set_but_invalid_value_with_a_named_error() {
        // Zero, a negative number and a non-number are all refused, each
        // message naming the offending key — never a silent fallback.
        for (key, bad) in [
            ("max_body_bytes", json!(0)),
            ("max_body_bytes", json!("big")),
            ("log_tail_bytes", json!(-1)),
            ("stats_window", json!(0)),
            ("default_completion_reserve", json!(0)),
            ("token_window_secs", json!(0)),
            ("token_poll_ms", json!(0)),
            ("token_poll_ms", json!(null)),
        ] {
            let file = json!({"serve": {key: bad}});
            let err = decide_serve(None, Some(&file)).unwrap_err();
            assert!(err.contains(key), "{key}={bad}: {err}");
        }
        // The environment refuses the same way.
        let env = json!({"max_body_bytes": 0});
        let err = decide_serve(Some(&env), None).unwrap_err();
        assert!(err.contains("max_body_bytes"), "{err}");
    }

    /// S9 (F3): `serve.token_wait_secs` is set-but-invalid refused with an
    /// error naming the key, like the other mechanics keys — never silently
    /// defaulted. The finite default and the layering are pinned by
    /// `the_token_wait_deadline_layers_like_the_mechanics_keys`.
    #[test]
    fn the_token_wait_deadline_is_refused_when_set_but_invalid() {
        for bad in [json!(0), json!(-1), json!("soon"), json!(null)] {
            let file = json!({"serve": {"token_wait_secs": bad}});
            let err =
                decide_serve(None, Some(&file)).expect_err("a set-but-invalid value is refused");
            assert!(err.contains("token_wait_secs"), "{bad}: {err}");
        }
    }

    /// S10 (F10): `serve.max_inflight_body_bytes` is set-but-invalid refused
    /// with an error naming the key — never silently defaulted. The finite
    /// default and the layering are pinned by
    /// `the_inflight_body_budget_layers_like_the_mechanics_keys`.
    #[test]
    fn the_inflight_body_budget_is_refused_when_set_but_invalid() {
        for bad in [json!(0), json!(-1), json!("big"), json!(null)] {
            let file = json!({"serve": {"max_inflight_body_bytes": bad}});
            let err =
                decide_serve(None, Some(&file)).expect_err("a set-but-invalid value is refused");
            assert!(err.contains("max_inflight_body_bytes"), "{bad}: {err}");
        }
    }

    /// S9 (F3): the token-wait deadline defaults finite, layers env > file >
    /// defaults like the rest — a fine adapter moves the deadline without a
    /// rebuild.
    #[test]
    fn the_token_wait_deadline_layers_like_the_mechanics_keys() {
        let serve = decide_serve(None, None).unwrap();
        assert_eq!(serve.token_wait, DEFAULT_TOKEN_WAIT);
        assert!(
            serve.token_wait <= Duration::from_secs(60),
            "the default is finite"
        );
        let file = json!({"serve": {"token_wait_secs": 5}});
        assert_eq!(
            decide_serve(None, Some(&file)).unwrap().token_wait,
            Duration::from_secs(5)
        );
        let env = json!({"token_wait_secs": 2});
        assert_eq!(
            decide_serve(Some(&env), Some(&file)).unwrap().token_wait,
            Duration::from_secs(2),
            "the env beats the file"
        );
    }

    /// S10 (F10): the aggregate in-flight body budget defaults finite —
    /// at least one full per-request body cap, so a single large request
    /// is unchanged — layers env > file > defaults, and a configured value
    /// shrinks or grows it without a rebuild.
    #[test]
    fn the_inflight_body_budget_layers_like_the_mechanics_keys() {
        let serve = decide_serve(None, None).unwrap();
        assert_eq!(
            serve.max_inflight_body_bytes,
            DEFAULT_MAX_INFLIGHT_BODY_BYTES
        );
        assert!(
            serve.max_inflight_body_bytes >= DEFAULT_MAX_BODY_BYTES,
            "the default budget covers at least one full body cap: a single large request is unchanged"
        );
        let file = json!({"serve": {"max_inflight_body_bytes": 1048576}});
        assert_eq!(
            decide_serve(None, Some(&file))
                .unwrap()
                .max_inflight_body_bytes,
            1048576
        );
        let env = json!({"max_inflight_body_bytes": 524288});
        assert_eq!(
            decide_serve(Some(&env), Some(&file))
                .unwrap()
                .max_inflight_body_bytes,
            524288,
            "the env beats the file"
        );
    }

    /// S1 (review-external-0.2.0): the retry path is OFF by default — it
    /// must be explicitly enabled (`serve.retry.enabled: true`) and a
    /// caller Idempotency-Key still gates every retry the config opens.
    /// The remaining defaults still mirror nan's relay: two additional
    /// attempts, `Retry-After` capped at 30 s, capped exponential backoff
    /// 250 ms → 2 s.
    #[test]
    fn the_retry_policy_is_off_by_default() {
        let serve = decide_serve(None, None).unwrap();
        assert!(!serve.retry.enabled, "the retry path is off by default");
        assert_eq!(serve.retry.max_retries, DEFAULT_RETRY_MAX_RETRIES);
        assert_eq!(serve.retry.retry_after_cap, DEFAULT_RETRY_AFTER_CAP);
        assert_eq!(serve.retry.backoff_base, DEFAULT_RETRY_BACKOFF_BASE);
        assert_eq!(serve.retry.backoff_max, DEFAULT_RETRY_BACKOFF_MAX);
    }

    /// S3: `serve.retry` layers env > file > defaults like the rest of the
    /// serve keys — a nested object under `serve`, the bare env object
    /// shape works too.
    #[test]
    fn the_retry_policy_layers_like_the_serve_keys() {
        let file = json!({"serve": {"retry": {"max_retries": 5, "backoff_base_ms": 100}}});
        let serve = decide_serve(None, Some(&file)).unwrap();
        assert_eq!(serve.retry.max_retries, 5);
        assert_eq!(serve.retry.backoff_base, Duration::from_millis(100));
        assert!(
            !serve.retry.enabled,
            "the untouched keys keep their defaults"
        );
        // Environment wins per field; the nested `serve` shape works too.
        let env = json!({"serve": {"retry": {"max_retries": 0}}});
        let serve = decide_serve(Some(&env), Some(&file)).unwrap();
        assert_eq!(serve.retry.max_retries, 0, "the env beats the file");
        assert_eq!(
            serve.retry.backoff_base,
            Duration::from_millis(100),
            "the file survives"
        );
    }

    /// S3: a set-but-invalid `serve.retry` value is refused with an error
    /// naming the key — never silently defaulted. `max_retries: 0` is the
    /// valid explicit disable; a non-object `retry` is refused too.
    #[test]
    fn the_retry_policy_is_refused_when_set_but_invalid() {
        for (retry, key) in [
            (json!({"enabled": "yes"}), "retry.enabled"),
            (json!({"max_retries": -1}), "retry.max_retries"),
            (json!({"max_retries": "many"}), "retry.max_retries"),
            (
                json!({"retry_after_cap_secs": 0}),
                "retry.retry_after_cap_secs",
            ),
            (json!({"backoff_base_ms": 0}), "retry.backoff_base_ms"),
            (json!({"backoff_max_ms": null}), "retry.backoff_max_ms"),
        ] {
            let file = json!({"serve": {"retry": retry}});
            let err =
                decide_serve(None, Some(&file)).expect_err("a set-but-invalid value is refused");
            assert!(err.contains(key), "{retry}: {err}");
        }
        let file = json!({"serve": {"retry": 5}});
        let err = decide_serve(None, Some(&file)).unwrap_err();
        assert!(err.contains("retry"), "{err}");
        // The environment refuses the same way.
        let env = json!({"retry": {"enabled": "yes"}});
        let err = decide_serve(Some(&env), None).unwrap_err();
        assert!(err.contains("retry.enabled"), "{err}");
        // `max_retries: 0` is the valid explicit disable.
        let file = json!({"serve": {"retry": {"max_retries": 0}}});
        assert_eq!(
            decide_serve(None, Some(&file)).unwrap().retry.max_retries,
            0
        );
    }

    /// S2 (B2): `serve.header_timeout_secs` is set-but-invalid refused with
    /// an error naming the key — never silently defaulted. The finite 60 s
    /// default and the layering are pinned by
    /// `the_header_deadline_layers_like_the_mechanics_keys`.
    #[test]
    fn the_header_deadline_is_refused_when_set_but_invalid() {
        for bad in [json!(0), json!(-1), json!("soon"), json!(null)] {
            let file = json!({"serve": {"header_timeout_secs": bad}});
            let err =
                decide_serve(None, Some(&file)).expect_err("a set-but-invalid value is refused");
            assert!(err.contains("header_timeout_secs"), "{bad}: {err}");
        }
    }

    /// S2 (B2): the inbound header deadline defaults finite — 60 s, mirroring
    /// nan's response-header default — and layers env > file > defaults like
    /// the rest of the mechanics keys.
    #[test]
    fn the_header_deadline_layers_like_the_mechanics_keys() {
        let serve = decide_serve(None, None).unwrap();
        assert_eq!(serve.header_timeout, DEFAULT_HEADER_TIMEOUT);
        assert_eq!(
            serve.header_timeout,
            Duration::from_secs(60),
            "the default is 60 s"
        );
        let file = json!({"serve": {"header_timeout_secs": 5}});
        assert_eq!(
            decide_serve(None, Some(&file)).unwrap().header_timeout,
            Duration::from_secs(5)
        );
        let env = json!({"header_timeout_secs": 2});
        assert_eq!(
            decide_serve(Some(&env), Some(&file))
                .unwrap()
                .header_timeout,
            Duration::from_secs(2),
            "the env beats the file"
        );
    }

    /// S4/T4 config drift: the adaptive controller's tunables (sampler
    /// timeout, signal weights, reference points) join the `adaptive`
    /// block with defaults equal to today's literals; invalid values are
    /// refused with a named error.
    #[test]
    fn adaptive_tunables_default_to_the_historical_literals() {
        let adaptive = AdaptiveConfig::default();
        assert_eq!(adaptive.sampler_timeout_secs, 2);
        assert_eq!(adaptive.signal_weights, [0.25, 0.2, 0.2, 0.2, 0.1, 0.05]);
        assert!((adaptive.queue_wait_ref_ms - 5_000.0).abs() < f64::EPSILON);
        assert!((adaptive.throughput_ref_tokens_per_s - 1_000.0).abs() < f64::EPSILON);
    }

    #[test]
    fn adaptive_tunables_layer_env_over_file_and_refuse_invalid_values() {
        let file = json!({"limits": {"adaptive": {
            "sampler_timeout_secs": 5,
            "signal_weights": [0.5, 0.1, 0.1, 0.1, 0.1, 0.1],
            "queue_wait_ref_ms": 2_000.0,
            "throughput_ref_tokens_per_s": 500.0
        }}});
        let adaptive = decide_limits(None, Some(&file))
            .expect("the file values are valid")
            .adaptive;
        assert_eq!(adaptive.sampler_timeout_secs, 5);
        assert_eq!(adaptive.signal_weights, [0.5, 0.1, 0.1, 0.1, 0.1, 0.1]);
        assert!((adaptive.queue_wait_ref_ms - 2_000.0).abs() < f64::EPSILON);
        assert!((adaptive.throughput_ref_tokens_per_s - 500.0).abs() < f64::EPSILON);
        // Environment wins per field.
        let env = json!({"adaptive": {"sampler_timeout_secs": 1}});
        let adaptive = decide_limits(Some(&env), Some(&file))
            .expect("the env value is valid")
            .adaptive;
        assert_eq!(adaptive.sampler_timeout_secs, 1);
        assert_eq!(adaptive.queue_wait_ref_ms, 2_000.0);

        // A set-but-invalid value is refused, naming the key.
        for (bad, key) in [
            (json!({"sampler_timeout_secs": 0}), "sampler_timeout_secs"),
            (
                json!({"sampler_timeout_secs": "soon"}),
                "sampler_timeout_secs",
            ),
            (
                json!({"signal_weights": [0.1, 0.1, 0.1, 0.1, 0.1]}),
                "signal_weights",
            ),
            (
                json!({"signal_weights": [0.0, 0.0, 0.0, 0.0, 0.0, 0.0]}),
                "signal_weights",
            ),
            (
                json!({"signal_weights": [-0.1, 0.2, 0.2, 0.2, 0.1, 0.05]}),
                "signal_weights",
            ),
            (json!({"signal_weights": "heavy"}), "signal_weights"),
            (json!({"queue_wait_ref_ms": 0}), "queue_wait_ref_ms"),
            (
                json!({"throughput_ref_tokens_per_s": -1.0}),
                "throughput_ref_tokens_per_s",
            ),
        ] {
            let file = json!({"limits": {"adaptive": bad}});
            let err = decide_limits(None, Some(&file)).unwrap_err();
            assert!(err.contains(key), "{bad}: {err}");
        }
    }

    #[test]
    fn adaptive_tunable_validation_names_the_offending_key() {
        let adaptive = AdaptiveConfig {
            sampler_timeout_secs: 0,
            ..AdaptiveConfig::default()
        };
        let err = adaptive.validate().unwrap_err();
        assert!(err.contains("sampler_timeout_secs"), "{err}");

        let adaptive = AdaptiveConfig {
            signal_weights: [0.0; 6],
            ..AdaptiveConfig::default()
        };
        let err = adaptive.validate().unwrap_err();
        assert!(err.contains("signal_weights"), "{err}");

        let adaptive = AdaptiveConfig {
            queue_wait_ref_ms: 0.0,
            ..AdaptiveConfig::default()
        };
        let err = adaptive.validate().unwrap_err();
        assert!(err.contains("queue_wait_ref_ms"), "{err}");

        let adaptive = AdaptiveConfig {
            throughput_ref_tokens_per_s: 0.0,
            ..AdaptiveConfig::default()
        };
        let err = adaptive.validate().unwrap_err();
        assert!(err.contains("throughput_ref_tokens_per_s"), "{err}");
    }

    /// S7 (ODD jai-inference-audit-2026-12-20 T6): the body-read deadline
    /// defaults FINITE — 30 s, aligned with the per-chunk client write
    /// bound — and layers env > file > defaults like the rest. `0` keeps
    /// its documented meaning: the explicit opt-out back to "wait
    /// indefinitely". The historical unbounded default is the defect the
    /// audit named ("el timeout histórico de lectura del cuerpo, que puede
    /// estar desactivado"); a prompt client is unaffected by the finite
    /// default.
    #[test]
    fn serve_read_timeout_layers_like_the_rest_and_zero_disables() {
        // Default: finite — the effective bound an unconfigured proxy runs
        // with.
        assert_eq!(
            ServeConfig::default().read_timeout,
            Some(DEFAULT_BODY_READ_TIMEOUT)
        );
        assert_eq!(
            ServeConfig::default().read_timeout,
            Some(Duration::from_secs(30)),
            "the default is 30 s"
        );
        let file = json!({"serve": {"read_timeout_secs": 30}});
        assert_eq!(
            decide_serve(None, Some(&file)).unwrap().read_timeout,
            Some(Duration::from_secs(30))
        );
        // Environment wins per field.
        let env = json!({"serve": {"read_timeout_secs": 5}});
        assert_eq!(
            decide_serve(Some(&env), Some(&file)).unwrap().read_timeout,
            Some(Duration::from_secs(5))
        );
        // Zero turns the bound back off — the explicit opt-out.
        let env = json!({"read_timeout_secs": 0});
        assert_eq!(
            decide_serve(Some(&env), Some(&file)).unwrap().read_timeout,
            None
        );
    }

    /// S7 (ODD jai-inference-audit-2026-12-20 T6): `serve.read_timeout_secs`
    /// joins the strict keys — a set-but-invalid value is refused at startup
    /// with an error naming the key, never silently defaulted. `0` stays a
    /// valid value (the explicit opt-out).
    #[test]
    fn the_body_read_deadline_is_refused_when_set_but_invalid() {
        for bad in [json!(-1), json!("soon"), json!(null), json!(1.5)] {
            let file = json!({"serve": {"read_timeout_secs": bad}});
            let err =
                decide_serve(None, Some(&file)).expect_err("a set-but-invalid value is refused");
            assert!(err.contains("read_timeout_secs"), "{bad}: {err}");
        }
        // Zero is valid: the explicit "wait indefinitely" opt-out.
        let file = json!({"serve": {"read_timeout_secs": 0}});
        assert_eq!(decide_serve(None, Some(&file)).unwrap().read_timeout, None);
    }

    /// T2 (S3/S4/S6): the loop-guard block layers like the rest of the
    /// limits (env > file > defaults) and defaults to disabled —
    /// byte-identical proxy behavior until an operator opts in. Detector
    /// blocks keep their documented defaults when their keys are absent.
    #[test]
    fn loop_guard_config_layers_and_defaults_to_disabled() {
        let guard = LoopGuardConfig::default();
        assert!(!guard.enabled);
        assert_eq!(guard.provider, "omlx");
        assert_eq!(guard.inject_prompt, DEFAULT_LOOP_GUARD_INJECT_PROMPT);
        assert!(guard.detectors.repeat_signature.is_none());
        assert!(guard.detectors.burn_rate.is_none());
        assert!(guard.detectors.no_progress.is_none());

        // The config file supplies the block.
        let file = json!({"limits": {"loop_guard": {
            "enabled": true,
            "provider": "custom",
            "inject_prompt": "cambia de estrategia",
            "repeat_signature": {"threshold": 4, "stop_after": 6}
        }}});
        let limits = decide_limits(None, Some(&file)).expect("the file values are valid");
        assert!(limits.loop_guard.enabled);
        assert_eq!(limits.loop_guard.provider, "custom");
        assert_eq!(limits.loop_guard.inject_prompt, "cambia de estrategia");
        let repeat = limits
            .loop_guard
            .detectors
            .repeat_signature
            .expect("selected");
        assert_eq!(repeat.threshold, 4);
        assert_eq!(repeat.stop_after, Some(6));
        assert!(limits.loop_guard.detectors.burn_rate.is_none());

        // Environment wins per field; untouched fields survive from the file.
        let env = json!({"loop_guard": {"repeat_signature": {"threshold": 5}}});
        let limits = decide_limits(Some(&env), Some(&file)).expect("the env values are valid");
        assert_eq!(
            limits
                .loop_guard
                .detectors
                .repeat_signature
                .unwrap()
                .threshold,
            5
        );
        assert_eq!(
            limits.loop_guard.provider, "custom",
            "an absent env key keeps the file value"
        );

        // Detector blocks keep their documented defaults when keys are absent.
        let file = json!({"limits": {"loop_guard": {
            "enabled": true,
            "burn_rate": {},
            "no_progress": {}
        }}});
        let limits = decide_limits(None, Some(&file)).unwrap();
        let burn = limits.loop_guard.detectors.burn_rate.unwrap();
        assert_eq!(burn.window_secs, 60);
        assert_eq!(burn.max_tokens_in, 100_000);
        assert_eq!(burn.stop_after, None);
        let no_progress = limits.loop_guard.detectors.no_progress.unwrap();
        assert_eq!(no_progress.max_turn_span, 50);
        assert_eq!(no_progress.max_tool_span, 100);
        assert_eq!(no_progress.stop_after, None);
    }

    /// T3b (S3): the opt-in declared-signature policy — `require_tool_signature`
    /// is a settable loop_guard key (default false: the request line keeps
    /// standing in for an unsigned request) and layers like every other key.
    #[test]
    fn loop_guard_require_tool_signature_defaults_off_and_layers() {
        let file =
            json!({"limits": {"loop_guard": {"enabled": true, "require_tool_signature": true}}});
        let limits = decide_limits(None, Some(&file))
            .expect("require_tool_signature must be a settable loop_guard key");
        assert!(limits.loop_guard.require_tool_signature);

        // The environment wins per field; the default stays false when unset.
        let env = json!({"loop_guard": {"require_tool_signature": false}});
        let limits = decide_limits(Some(&env), Some(&file)).expect("the env value is valid");
        assert!(!limits.loop_guard.require_tool_signature);
        let limits = decide_limits(None, None).expect("the defaults are valid");
        assert!(!limits.loop_guard.require_tool_signature);
    }

    /// T2: a set-but-invalid loop_guard value is refused with an error
    /// naming the key — never silently defaulted (research discipline).
    /// Unknown keys are refused too: a typo'd detector name must not
    /// silently disable the detector the operator meant to select.
    #[test]
    fn loop_guard_refuses_a_set_but_invalid_value_with_a_named_error() {
        for (block, key) in [
            (json!({"enabled": "yes"}), "enabled"),
            (json!({"enabled": 1}), "enabled"),
            (json!({"provider": ""}), "provider"),
            (json!({"provider": "   "}), "provider"),
            (json!({"provider": 5}), "provider"),
            (json!({"inject_prompt": ""}), "inject_prompt"),
            (json!({"inject_prompt": "   "}), "inject_prompt"),
            (json!({"inject_prompt": 7}), "inject_prompt"),
            (
                json!({"require_tool_signature": "yes"}),
                "require_tool_signature",
            ),
            (
                json!({"require_tool_signature": 1}),
                "require_tool_signature",
            ),
            (json!({"repeat_signature": "three"}), "repeat_signature"),
            (json!({"repeat_signature": {"threshold": 0}}), "threshold"),
            (
                json!({"repeat_signature": {"threshold": "three"}}),
                "threshold",
            ),
            (
                json!({"repeat_signature": {"stop_after": -1}}),
                "stop_after",
            ),
            (json!({"repeat_signature": {"threhsold": 3}}), "threhsold"),
            (json!({"burn_rate": {"window_secs": 0}}), "window_secs"),
            (json!({"burn_rate": {"max_tokens_in": 0}}), "max_tokens_in"),
            (json!({"burn_rate": {"stop_after": "soon"}}), "stop_after"),
            (
                json!({"no_progress": {"max_turn_span": 0}}),
                "max_turn_span",
            ),
            (
                json!({"no_progress": {"max_tool_span": 0}}),
                "max_tool_span",
            ),
            (json!({"loop_guardx": {}}), "loop_guardx"),
        ] {
            let file = json!({"limits": {"loop_guard": block}});
            let err = decide_limits(None, Some(&file)).unwrap_err();
            assert!(err.contains(key), "{block}: {err}");
            assert!(err.contains("loop_guard"), "{block}: {err}");
        }
        // The environment refuses the same way.
        let env = json!({"loop_guard": {"enabled": "yes"}});
        let err = decide_limits(Some(&env), None).unwrap_err();
        assert!(err.contains("enabled"), "{err}");
        // A non-object loop_guard is refused.
        let file = json!({"limits": {"loop_guard": 5}});
        let err = decide_limits(None, Some(&file)).unwrap_err();
        assert!(err.contains("loop_guard"), "{err}");
    }

    /// Extract the refusal from a `Result<LoopPolicy, String>` without
    /// requiring `LoopPolicy: Debug` — the policy holds boxed detectors and
    /// loop-guard is read-only here, so the bound cannot be added.
    fn policy_err(result: Result<loop_guard::LoopPolicy, String>) -> String {
        match result {
            Ok(_) => panic!("expected the guard to be refused"),
            Err(err) => err,
        }
    }

    /// T2: the cross-field rules belong to the loop-guard constructors —
    /// `try_policy` refuses a degenerate threshold combination with an
    /// error naming the config key, and an enabled guard is validated up
    /// front by `decide_limits` so a bad config never reaches the proxy.
    #[test]
    fn loop_guard_policy_validation_names_the_offending_key() {
        // A repeat threshold below 2 can never distinguish a run.
        let guard = LoopGuardConfig {
            enabled: true,
            detectors: LoopGuardDetectors {
                repeat_signature: Some(RepeatSignatureConfig {
                    threshold: 1,
                    stop_after: None,
                }),
                ..Default::default()
            },
            ..Default::default()
        };
        let err = policy_err(guard.try_policy());
        assert!(err.contains("repeat_signature"), "{err}");
        assert!(err.contains(">= 2"), "{err}");

        // A stop threshold below the firing threshold can never be reached first.
        let guard = LoopGuardConfig {
            enabled: true,
            detectors: LoopGuardDetectors {
                repeat_signature: Some(RepeatSignatureConfig {
                    threshold: 3,
                    stop_after: Some(2),
                }),
                ..Default::default()
            },
            ..Default::default()
        };
        let err = policy_err(guard.try_policy());
        assert!(err.contains("repeat_signature"), "{err}");

        // The burn-rate and no-progress blocks validate the same way.
        let guard = LoopGuardConfig {
            enabled: true,
            detectors: LoopGuardDetectors {
                burn_rate: Some(BurnRateConfig {
                    window_secs: 60,
                    max_tokens_in: 1000,
                    stop_after: Some(500),
                }),
                ..Default::default()
            },
            ..Default::default()
        };
        let err = policy_err(guard.try_policy());
        assert!(err.contains("burn_rate"), "{err}");

        let guard = LoopGuardConfig {
            enabled: true,
            detectors: LoopGuardDetectors {
                no_progress: Some(NoProgressConfig {
                    max_turn_span: 50,
                    max_tool_span: 100,
                    stop_after: Some(40),
                }),
                ..Default::default()
            },
            ..Default::default()
        };
        let err = policy_err(guard.try_policy());
        assert!(err.contains("no_progress"), "{err}");

        // decide_limits refuses an enabled guard with a degenerate
        // combination up front — the error names the key.
        let file = json!({"limits": {"loop_guard": {
            "enabled": true,
            "repeat_signature": {"threshold": 3, "stop_after": 2}
        }}});
        let err = decide_limits(None, Some(&file)).unwrap_err();
        assert!(err.contains("repeat_signature"), "{err}");

        // A disabled guard is never validated: an inert block cannot break
        // startup (byte-identical behavior until opted in).
        let file = json!({"limits": {"loop_guard": {
            "repeat_signature": {"threshold": 1}
        }}});
        decide_limits(None, Some(&file)).expect("a disabled guard is not validated");

        // A valid selection builds a policy with one detector per block, in
        // the fixed evaluation order.
        let guard = LoopGuardConfig {
            enabled: true,
            detectors: LoopGuardDetectors {
                repeat_signature: Some(RepeatSignatureConfig::default()),
                burn_rate: Some(BurnRateConfig::default()),
                no_progress: Some(NoProgressConfig::default()),
                ..Default::default()
            },
            ..Default::default()
        };
        let policy = guard.try_policy().expect("the defaults are valid");
        assert_eq!(policy.detector_count(), 3);
        assert_eq!(policy.provider(), "omlx");
    }

    /// ODD loop-guard-adapter T2 (S3): the `cycle` block layers like every
    /// loop-guard key (env > file > defaults): a present block selects the
    /// detector, an absent one leaves it out; the block keeps its documented
    /// defaults (`min_repetitions` 2, `max_period` 4, `stop_after` unset).
    /// The policy appends cycle AFTER the existing detectors — the fixed
    /// evaluation order ends with cycle.
    #[test]
    fn loop_guard_cycle_block_parses_with_defaults_and_selects() {
        // The default config selects no detector.
        let guard = LoopGuardConfig::default();
        assert!(guard.detectors.cycle.is_none());

        // A present block selects the detector and keeps the defaults.
        let file = json!({"limits": {"loop_guard": {
            "enabled": true,
            "cycle": {}
        }}});
        let limits = decide_limits(None, Some(&file)).expect("the file values are valid");
        let cycle = limits.loop_guard.detectors.cycle.expect("selected");
        assert_eq!(cycle.min_repetitions, 2);
        assert_eq!(cycle.max_period, 4);
        assert_eq!(cycle.stop_after, None);

        // Explicit keys override the defaults.
        let file = json!({"limits": {"loop_guard": {
            "enabled": true,
            "cycle": {"min_repetitions": 3, "max_period": 5, "stop_after": 6}
        }}});
        let limits = decide_limits(None, Some(&file)).unwrap();
        let cycle = limits.loop_guard.detectors.cycle.unwrap();
        assert_eq!(cycle.min_repetitions, 3);
        assert_eq!(cycle.max_period, 5);
        assert_eq!(cycle.stop_after, Some(6));

        // The policy appends cycle after the existing detectors: the
        // evaluation order ends with cycle.
        let guard = LoopGuardConfig {
            enabled: true,
            detectors: LoopGuardDetectors {
                repeat_signature: Some(RepeatSignatureConfig::default()),
                burn_rate: Some(BurnRateConfig::default()),
                no_progress: Some(NoProgressConfig::default()),
                cycle: Some(CycleConfig::default()),
            },
            ..Default::default()
        };
        let policy = guard.try_policy().expect("the defaults are valid");
        assert_eq!(policy.detector_count(), 4);
        assert_eq!(
            policy.detector_names(),
            vec!["repeat-signature", "burn-rate", "no-progress", "cycle"]
        );

        // A cycle-only selection builds the cycle detector alone.
        let guard = LoopGuardConfig {
            enabled: true,
            detectors: LoopGuardDetectors {
                cycle: Some(CycleConfig::default()),
                ..Default::default()
            },
            ..Default::default()
        };
        let policy = guard.try_policy().expect("valid");
        assert_eq!(policy.detector_count(), 1);
        assert_eq!(policy.detector_names(), vec!["cycle"]);
    }

    /// ODD loop-guard-adapter T2 (S3): `OMLX_LIMITS_JSON` layers the cycle
    /// block like every other loop-guard key — a detector block is replaced
    /// whole by the higher layer (keys absent from it keep their documented
    /// defaults), while the top-level loop-guard keys keep field-level
    /// layering.
    #[test]
    fn loop_guard_cycle_layers_through_the_environment() {
        let file = json!({"limits": {"loop_guard": {
            "enabled": true,
            "cycle": {"min_repetitions": 3}
        }}});
        // The env's block replaces the file's block.
        let env = json!({"loop_guard": {"cycle": {"max_period": 6}}});
        let limits = decide_limits(Some(&env), Some(&file)).unwrap();
        let cycle = limits.loop_guard.detectors.cycle.unwrap();
        assert_eq!(cycle.max_period, 6, "the env's block replaces the file's");
        assert_eq!(
            cycle.min_repetitions, 2,
            "keys absent from the env block keep their defaults"
        );
        assert!(
            limits.loop_guard.enabled,
            "an absent env key keeps the file value"
        );

        // The environment alone can select the detector.
        let env = json!({"loop_guard": {"enabled": true, "cycle": {"stop_after": 4}}});
        let limits = decide_limits(Some(&env), None).unwrap();
        assert!(limits.loop_guard.enabled);
        let cycle = limits.loop_guard.detectors.cycle.unwrap();
        assert_eq!(cycle.min_repetitions, 2);
        assert_eq!(cycle.max_period, 4);
        assert_eq!(cycle.stop_after, Some(4));
    }

    /// ODD loop-guard-adapter T2 (S3): a set-but-invalid cycle value is
    /// refused naming the key — the shape rules at the parser layer, the
    /// cross-field rules (`min_repetitions >= 2`, `max_period >= 2`,
    /// `stop_after >= min_repetitions`) at the constructor — and an unknown
    /// key inside the block is refused too: a typo'd detector key must not
    /// silently do nothing.
    #[test]
    fn loop_guard_cycle_refuses_a_set_but_invalid_value_with_a_named_error() {
        // Shape refusals at the parser layer — the existing loop-guard key
        // refusal pattern: the error names the key within the loop_guard
        // configuration message.
        for (cycle_block, key) in [
            (json!("two"), "cycle"),
            (json!({"min_repetitions": 0}), "min_repetitions"),
            (json!({"max_period": 0}), "max_period"),
            (json!({"stop_after": -1}), "stop_after"),
            (json!({"min_repetitions": "two"}), "min_repetitions"),
        ] {
            let file = json!({"limits": {"loop_guard": {"enabled": true, "cycle": cycle_block}}});
            let err = decide_limits(None, Some(&file)).unwrap_err();
            assert!(err.contains(key), "{cycle_block}: {err}");
            assert!(err.contains("loop_guard"), "{cycle_block}: {err}");
        }

        // An unknown key inside the block is refused naming it and the
        // block: a typo'd detector key must not silently do nothing.
        let file =
            json!({"limits": {"loop_guard": {"enabled": true, "cycle": {"min_repititions": 2}}}});
        let err = decide_limits(None, Some(&file)).unwrap_err();
        assert!(err.contains("min_repititions"), "{err}");
        assert!(err.contains("cycle"), "{err}");

        // The cross-field rules refuse with the cycle key named.
        let guard = LoopGuardConfig {
            enabled: true,
            detectors: LoopGuardDetectors {
                cycle: Some(CycleConfig {
                    min_repetitions: 1,
                    max_period: 4,
                    stop_after: None,
                }),
                ..Default::default()
            },
            ..Default::default()
        };
        let err = policy_err(guard.try_policy());
        assert!(err.contains("cycle"), "{err}");
        assert!(err.contains(">= 2"), "{err}");

        let guard = LoopGuardConfig {
            enabled: true,
            detectors: LoopGuardDetectors {
                cycle: Some(CycleConfig {
                    min_repetitions: 2,
                    max_period: 1,
                    stop_after: None,
                }),
                ..Default::default()
            },
            ..Default::default()
        };
        let err = policy_err(guard.try_policy());
        assert!(err.contains("cycle"), "{err}");
        assert!(err.contains(">= 2"), "{err}");

        let guard = LoopGuardConfig {
            enabled: true,
            detectors: LoopGuardDetectors {
                cycle: Some(CycleConfig {
                    min_repetitions: 3,
                    max_period: 4,
                    stop_after: Some(2),
                }),
                ..Default::default()
            },
            ..Default::default()
        };
        let err = policy_err(guard.try_policy());
        assert!(err.contains("cycle"), "{err}");
        assert!(err.contains("stop threshold"), "{err}");

        // decide_limits refuses an enabled guard with a degenerate cycle up
        // front — the error names the key.
        let file = json!({"limits": {"loop_guard": {
            "enabled": true,
            "cycle": {"min_repetitions": 1}
        }}});
        let err = decide_limits(None, Some(&file)).unwrap_err();
        assert!(err.contains("cycle"), "{err}");

        // A disabled guard is never validated: an inert block cannot break
        // startup (byte-identical behavior until opted in).
        let file = json!({"limits": {"loop_guard": {
            "cycle": {"min_repetitions": 1}
        }}});
        decide_limits(None, Some(&file)).expect("a disabled guard is not validated");
    }

    /// ODD loop-guard-adapter T5 (S3/S8): the proxy retains
    /// `LOOP_GUARD_HISTORY` (64) signal entries BEFORE the current signal,
    /// and the cycle detector's prerequisite (`min_history`) is
    /// `max_period * min_repetitions - 1` — the block is refused when the
    /// prerequisite exceeds the retained history — prerequisite > 64,
    /// i.e. product > 65 — and accepted when the prerequisite fits it:
    /// prerequisite <= 64, i.e. product <= 65. A refused block names the
    /// offending keys and the bound, because otherwise the selected
    /// detector would be gated out forever while `/stats` listed it
    /// active (advisory R3-001/R4-1). The crate's own `max_period <= 32`
    /// bound (`CycleDetector::MAX_PERIOD`) surfaces cleanly as a config
    /// error naming the key.
    #[test]
    fn loop_guard_cycle_refuses_a_prerequisite_that_cannot_fit_the_history() {
        // The crate's max_period bound (32) refuses cleanly: 33 is refused
        // naming the cycle detector and the bound.
        let file = json!({"limits": {"loop_guard": {
            "enabled": true,
            "cycle": {"max_period": 33}
        }}});
        let err = decide_limits(None, Some(&file)).unwrap_err();
        assert!(err.contains("cycle"), "{err}");
        assert!(err.contains("32"), "{err}");
        assert!(err.contains("33"), "{err}");

        // The prerequisite must fit the 64-entry history: 32 * 3 = 96 is
        // refused naming the offending keys and the bound.
        let file = json!({"limits": {"loop_guard": {
            "enabled": true,
            "cycle": {"min_repetitions": 3, "max_period": 32}
        }}});
        let err = decide_limits(None, Some(&file)).unwrap_err();
        assert!(err.contains("cycle"), "{err}");
        assert!(err.contains("min_repetitions"), "{err}");
        assert!(err.contains("max_period"), "{err}");
        assert!(err.contains("64"), "{err}");

        // The boundary fits: 16 * 4 = 64 (prerequisite 63) is accepted.
        let file = json!({"limits": {"loop_guard": {
            "enabled": true,
            "cycle": {"min_repetitions": 4, "max_period": 16}
        }}});
        let limits = decide_limits(None, Some(&file)).expect("the prerequisite fits the history");
        let cycle = limits.loop_guard.detectors.cycle.expect("selected");
        assert_eq!(cycle.min_repetitions, 4);
        assert_eq!(cycle.max_period, 16);

        // The prerequisite fits exactly: 13 * 5 = 65 (min_history 64) is
        // accepted in either factor order.
        let file = json!({"limits": {"loop_guard": {
            "enabled": true,
            "cycle": {"min_repetitions": 5, "max_period": 13}
        }}});
        let limits = decide_limits(None, Some(&file)).expect("the prerequisite fits the history");
        let cycle = limits.loop_guard.detectors.cycle.expect("selected");
        assert_eq!(cycle.min_repetitions, 5);
        assert_eq!(cycle.max_period, 13);

        let file = json!({"limits": {"loop_guard": {
            "enabled": true,
            "cycle": {"min_repetitions": 13, "max_period": 5}
        }}});
        let limits = decide_limits(None, Some(&file)).expect("the prerequisite fits the history");
        let cycle = limits.loop_guard.detectors.cycle.expect("selected");
        assert_eq!(cycle.min_repetitions, 13);
        assert_eq!(cycle.max_period, 5);

        // One entry past the bound is refused: 22 * 3 = 66 (prerequisite
        // 65 exceeds the 64-entry history) naming the keys and the bound.
        let file = json!({"limits": {"loop_guard": {
            "enabled": true,
            "cycle": {"min_repetitions": 3, "max_period": 22}
        }}});
        let err = decide_limits(None, Some(&file)).unwrap_err();
        assert!(err.contains("cycle"), "{err}");
        assert!(err.contains("min_repetitions"), "{err}");
        assert!(err.contains("max_period"), "{err}");
        assert!(err.contains("64"), "{err}");

        // The defaults (2 * 4 = 8) are accepted.
        let file = json!({"limits": {"loop_guard": {"enabled": true, "cycle": {}}}});
        let limits = decide_limits(None, Some(&file)).expect("the defaults fit the history");
        let cycle = limits.loop_guard.detectors.cycle.expect("selected");
        assert_eq!(cycle.min_repetitions, 2);
        assert_eq!(cycle.max_period, 4);

        // A disabled guard is never validated: an inert block that cannot
        // fit cannot break startup (byte-identical behavior until opted in).
        let file = json!({"limits": {"loop_guard": {
            "cycle": {"min_repetitions": 3, "max_period": 32}
        }}});
        decide_limits(None, Some(&file)).expect("a disabled guard is not validated");
    }

    /// ODD loop-guard-adapter T5 polish (advisory R2-004): the reachability
    /// refusal stays honest at every magnitude — the exact equality only
    /// when the product fits, an overflow statement when it does not, and
    /// never a false equality (a saturated product printed as `A * B = C`).
    #[test]
    fn loop_guard_cycle_refusal_details_never_carry_a_false_equality() {
        // A huge min_repetitions: the product overflows, so the refusal
        // states the saturation and carries no equality at all.
        let file = json!({"limits": {"loop_guard": {
            "enabled": true,
            "cycle": {"min_repetitions": 18446744073709551615u64}
        }}});
        let err = decide_limits(None, Some(&file)).unwrap_err();
        assert!(err.contains("cycle"), "{err}");
        assert!(err.contains("64"), "{err}");
        assert!(err.contains("overflows"), "{err}");
        assert!(
            !err.contains('='),
            "an overflowing product must never be printed as an equality, got {err}"
        );

        // A fitting-but-unreachable product: the equality is the true
        // product, and the prerequisite is the value the bound compares.
        let file = json!({"limits": {"loop_guard": {
            "enabled": true,
            "cycle": {"min_repetitions": 3, "max_period": 32}
        }}});
        let err = decide_limits(None, Some(&file)).unwrap_err();
        assert!(err.contains("3 * 32 = 96"), "{err}");
        assert!(err.contains("prerequisite 95"), "{err}");
    }

    /// S1/S3 (ODD omlx-per-model-limits T1): the per-model limits map
    /// defaults to empty — today's behavior exactly: no models, the
    /// default pool is the top-level limits, and a model absent from the
    /// map uses the top-level limits.
    #[test]
    fn model_limits_default_to_no_models() {
        let limits = Limits::default();
        assert!(limits.models.is_empty());
        assert!(limits.model_ids().is_empty());
        let limits = decide_limits(None, None).unwrap();
        assert!(limits.models.is_empty());
        assert!(limits.model_ids().is_empty());
        // A model absent from the map uses the top-level limits (S3).
        assert_eq!(limits.limits_for_model("bge-reranker"), Limits::default());
        let config = limits
            .try_adapter_config_for_model("bge-reranker")
            .expect("the default limits build a valid adapter config");
        assert_eq!(
            config.max_concurrent,
            Limits::default().max_concurrent,
            "the default pool builds the same adapter config"
        );
        assert_eq!(
            config.max_requests_per_minute,
            Limits::default().max_requests_per_minute
        );
    }

    /// S1/S3: a per-model entry overrides only the keys it names; every
    /// unnamed key inherits the top-level limit; a model absent from the
    /// map uses the top-level limits; the configured model ids enumerate
    /// in stable sorted order.
    #[test]
    fn model_limits_override_only_the_named_keys() {
        let file = json!({"limits": {
            "max_concurrent": 16,
            "max_requests_per_minute": 120,
            "max_waiters": 64,
            "models": {
                "bge-reranker": {"max_concurrent": 2, "max_requests_per_minute": 60},
                "embed-xyz": {"max_concurrent": 4}
            }
        }});
        let limits = decide_limits(None, Some(&file)).unwrap();
        assert_eq!(
            limits.model_ids(),
            vec!["bge-reranker".to_string(), "embed-xyz".to_string()]
        );

        // The named keys override; the unnamed keys inherit the top-level.
        let reranker = limits.limits_for_model("bge-reranker");
        assert_eq!(reranker.max_concurrent, 2);
        assert_eq!(reranker.max_requests_per_minute, Some(60));
        assert_eq!(
            reranker.max_waiters,
            Some(64),
            "an unnamed key inherits the top-level limit"
        );
        assert_eq!(reranker.max_tokens_per_minute, None);
        assert_eq!(reranker.slot_ttl, Limits::default().slot_ttl);

        let embed = limits.limits_for_model("embed-xyz");
        assert_eq!(embed.max_concurrent, 4);
        assert_eq!(
            embed.max_requests_per_minute,
            Some(120),
            "an absent key inherits the top-level RPM"
        );

        // A model absent from the map uses the top-level limits (S3).
        assert_eq!(limits.limits_for_model("llama-7b"), limits);

        // The adapter config for a model carries the per-model overrides
        // over the top-level limits.
        let config = limits
            .try_adapter_config_for_model("bge-reranker")
            .expect("valid per-model limits");
        assert_eq!(config.max_concurrent, 2);
        assert_eq!(config.max_requests_per_minute, Some(60));
        assert_eq!(config.max_waiters, Some(64));
    }

    /// S1/S3: an empty model key, a non-object `models` object or entry,
    /// an unknown key inside an entry, or a set-but-invalid value on any
    /// per-model key is refused at startup naming the offending key
    /// (`limits.models.<model>.<key>`) — never silently defaulted.
    #[test]
    fn model_limits_refuse_a_set_but_invalid_value_with_a_named_error() {
        // An empty model key.
        let file = json!({"limits": {"models": {"": {"max_concurrent": 2}}}});
        let err = decide_limits(None, Some(&file)).unwrap_err();
        assert!(err.contains("limits.models"), "{err}");
        assert!(err.contains("empty"), "{err}");

        // A non-object `models` object.
        let file = json!({"limits": {"models": 5}});
        let err = decide_limits(None, Some(&file)).unwrap_err();
        assert!(err.contains("limits.models"), "{err}");

        // A non-object model entry.
        let file = json!({"limits": {"models": {"bge-reranker": 2}}});
        let err = decide_limits(None, Some(&file)).unwrap_err();
        assert!(err.contains("limits.models.bge-reranker"), "{err}");

        // A set-but-invalid value on a per-model key: the message names
        // `limits.models.<model>.<key>`.
        for (key, bad) in [
            ("max_concurrent", json!("two")),
            ("max_concurrent", json!(-1)),
            ("max_concurrent", json!(1.5)),
            ("max_concurrent", json!(true)),
            ("max_requests_per_minute", json!("soon")),
            ("max_requests_per_minute", json!(0.5)),
            ("max_tokens_per_minute", json!(-3)),
            ("max_tokens_per_minute", json!([])),
            ("max_waiters", json!("many")),
            ("max_waiters", json!({})),
        ] {
            let file = json!({"limits": {"models": {"bge-reranker": {key: bad}}}});
            let err = decide_limits(None, Some(&file)).unwrap_err();
            assert!(
                err.contains(&format!("limits.models.bge-reranker.{key}")),
                "{key}={bad}: {err}"
            );
        }

        // An unknown key inside an entry is refused, naming it — a typo'd
        // limit key must not silently do nothing.
        let file = json!({"limits": {"models": {"bge-reranker": {"max_concurent": 2}}}});
        let err = decide_limits(None, Some(&file)).unwrap_err();
        assert!(err.contains("max_concurent"), "{err}");
    }

    /// S1/S3: the same `models` object rides `OMLX_LIMITS_JSON` like every
    /// other limit key — the environment layers above the config file per
    /// model and per key, the bare env object shape works too, and the
    /// environment refuses invalid values the same way. An explicit `null`
    /// is the conventional unset marker: the inherited value survives.
    #[test]
    fn model_limits_environment_layers_above_the_file() {
        let file = json!({"limits": {
            "max_waiters": 64,
            "models": {
                "bge-reranker": {"max_concurrent": 2, "max_requests_per_minute": 60},
                "embed-xyz": {"max_concurrent": 4}
            }
        }});
        let env = json!({"limits": {"models": {"bge-reranker": {"max_concurrent": 8}}}});
        let limits = decide_limits(Some(&env), Some(&file)).unwrap();
        // The env wins per key; the file's unnamed keys survive.
        let reranker = limits.limits_for_model("bge-reranker");
        assert_eq!(reranker.max_concurrent, 8);
        assert_eq!(
            reranker.max_requests_per_minute,
            Some(60),
            "the file's key survives the env override"
        );
        // The env does not drop the models the file declared.
        assert_eq!(limits.limits_for_model("embed-xyz").max_concurrent, 4);
        // The bare env object shape works too.
        let env = json!({"models": {"embed-xyz": {"max_tokens_per_minute": 1000}}});
        let limits = decide_limits(Some(&env), Some(&file)).unwrap();
        assert_eq!(
            limits.limits_for_model("embed-xyz").max_tokens_per_minute,
            Some(1000)
        );
        // The environment refuses invalid values the same way.
        let env = json!({"models": {"bge-reranker": {"max_concurrent": "eight"}}});
        let err = decide_limits(Some(&env), None).unwrap_err();
        assert!(
            err.contains("limits.models.bge-reranker.max_concurrent"),
            "{err}"
        );
        // An explicit null is the conventional unset marker: the inherited
        // value survives.
        let file = json!({"limits": {
            "max_waiters": 64,
            "models": {"bge-reranker": {"max_waiters": null}}
        }});
        assert_eq!(
            decide_limits(None, Some(&file))
                .unwrap()
                .limits_for_model("bge-reranker")
                .max_waiters,
            Some(64)
        );
    }

    /// R2-002/R3-001: an explicit `null` in the higher layer is the
    /// documented reset (README "Per-model limits"): it clears the lower
    /// layer's override so the model inherits the top-level value, while an
    /// absent key keeps the lower layer's value. `Option<usize>` alone
    /// conflates "unset" and "skip" — the null must clear, not skip.
    #[test]
    fn an_explicit_null_in_the_env_layer_resets_the_model_override() {
        let file = json!({"limits": {
            "max_concurrent": 16,
            "max_requests_per_minute": 120,
            "max_waiters": 64,
            "models": {
                "bge-reranker": {
                    "max_concurrent": 2,
                    "max_requests_per_minute": 60,
                    "max_waiters": 8
                }
            }
        }});
        let env = json!({"limits": {"models": {"bge-reranker": {
            "max_concurrent": null,
            "max_waiters": null
        }}}});
        let reranker = decide_limits(Some(&env), Some(&file))
            .unwrap()
            .limits_for_model("bge-reranker");
        assert_eq!(
            reranker.max_concurrent, 16,
            "the env's explicit null resets the file's override: the model inherits the top-level limit"
        );
        assert_eq!(
            reranker.max_waiters,
            Some(64),
            "the same reset for the waiter bound"
        );
        assert_eq!(
            reranker.max_requests_per_minute,
            Some(60),
            "an absent key keeps the lower layer's value"
        );
    }
}

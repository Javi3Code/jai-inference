//! Deterministic evaluation-latency benchmark for the loop-guard crate
//! (ODD loop-guard-adapter T1, S9): the baseline policy (repeat-signature +
//! burn-rate + no-progress at the shared defaults) against the extended
//! policy (baseline + cycle at its defaults), over deterministic signal
//! streams.
//!
//! std-only and dependency-free: no rand crate — the streams come from a
//! small xorshift64 with a fixed seed, so every run draws the same signals.
//! The per-evaluation latency includes the timing harness itself (an
//! `Instant::now` pair around `LoopPolicy::evaluate`); the cycle overhead is
//! the difference between the two policies measured the same way. The
//! history window is the bounded 64 both proxies keep.
//!
//! Run: `cargo run -p loop-guard --example loop_guard_bench --release --quiet`

use loop_guard::{
    BurnRateDetector, LoopPolicy, LoopPolicyBuilder, NoProgressDetector, RepeatSignatureDetector,
    Signal,
};
use std::time::{Duration, Instant};

/// Fixed seed for the deterministic xorshift64 generator.
const SEED: u64 = 0x9E37_79B9_7F4A_7C15;
/// Independent seed for the productive (false-positive proxy) stream.
const PRODUCTIVE_SEED: u64 = 0xC0DE_5EED_1234_5678;

/// The shared fixture's defaults (contracts/loop-guard.json): repeat
/// threshold 3, burn window 60 s over 100000 tokens, no-progress spans
/// 50/100 — and the cycle detector's defaults: min repetitions 2, max
/// period 4, no stop threshold.
const REPEAT_THRESHOLD: usize = 3;
const BURN_WINDOW_SECS: u64 = 60;
const BURN_MAX_TOKENS_IN: u64 = 100_000;
const NO_PROGRESS_MAX_TURNS: u64 = 50;
const NO_PROGRESS_MAX_TOOLS: u64 = 100;
const CYCLE_MIN_REPETITIONS: usize = 2;
const CYCLE_MAX_PERIOD: usize = 4;

/// The shared break prompt the proxies carry (fixture `break_prompt`).
const BREAK_PROMPT: &str =
    "Detecté un bucle: repites la misma herramienta sin progreso. Cambia de estrategia o resume.";

/// xorshift64 — a tiny deterministic PRNG, std-only, no rand crate.
struct XorShift64 {
    state: u64,
}

impl XorShift64 {
    fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    fn next(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.state = x;
        x
    }

    /// A draw in `0..n` (n > 0).
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// The three baseline detectors at the shared defaults, in evaluation order.
fn with_baseline(builder: LoopPolicyBuilder) -> LoopPolicyBuilder {
    builder
        .add_detector(
            RepeatSignatureDetector::new(REPEAT_THRESHOLD, BREAK_PROMPT.into(), None).unwrap(),
        )
        .add_detector(
            BurnRateDetector::new(
                Duration::from_secs(BURN_WINDOW_SECS),
                BURN_MAX_TOKENS_IN,
                BREAK_PROMPT.into(),
                None,
            )
            .unwrap(),
        )
        .add_detector(
            NoProgressDetector::new(
                NO_PROGRESS_MAX_TURNS,
                NO_PROGRESS_MAX_TOOLS,
                BREAK_PROMPT.into(),
                None,
            )
            .unwrap(),
        )
}

fn baseline_policy(provider: &str) -> LoopPolicy {
    with_baseline(LoopPolicy::builder(provider))
        .try_build()
        .unwrap()
}

/// Baseline + the cycle detector appended after no-progress (its defaults).
fn extended_policy(provider: &str) -> LoopPolicy {
    with_baseline(LoopPolicy::builder(provider))
        .cycle(
            CYCLE_MIN_REPETITIONS,
            CYCLE_MAX_PERIOD,
            BREAK_PROMPT.into(),
            None,
        )
        .try_build()
        .unwrap()
}

/// One signal for the stream: monotonic turn/tool counters, a 1 s step per
/// signal, a supplied signature hash and a token count far below the
/// burn-rate default (so burn-rate stays quiet in the designed segments).
fn signal(turn: u64, hash: u64, rng: &mut XorShift64) -> Signal {
    let mut s = Signal::new(turn, turn, Duration::from_secs(turn));
    s.tool_signature_hash = Some(hash);
    s.tokens_in = Some(100 + rng.below(2_000));
    s
}

/// The latency stream: deterministic segments rotating between an alternating
/// pair (cycle bait), an identical run (repeat-signature bait) and varied
/// signatures (noise). Segments never share a signature across a boundary,
/// so every run of interest starts fresh.
fn mixed_stream(rng: &mut XorShift64, len: usize) -> Vec<Signal> {
    let mut stream = Vec::with_capacity(len);
    let mut i = 0usize;
    let mut segment = 0usize;
    while i < len {
        match segment % 3 {
            0 => {
                // Alternating pair: A-B-A-B-... (cycle bait).
                let a = 0x1000 + (segment as u64 / 3) * 2;
                let b = a + 1;
                for j in 0..8 {
                    if i >= len {
                        break;
                    }
                    let hash = if j % 2 == 0 { a } else { b };
                    stream.push(signal(i as u64 + 1, hash, rng));
                    i += 1;
                }
            }
            1 => {
                // Identical run: repeat-signature bait.
                let z = 0x2000 + segment as u64 / 3;
                for _ in 0..6 {
                    if i >= len {
                        break;
                    }
                    stream.push(signal(i as u64 + 1, z, rng));
                    i += 1;
                }
            }
            _ => {
                // Varied signatures: noise.
                for _ in 0..6 {
                    if i >= len {
                        break;
                    }
                    stream.push(signal(i as u64 + 1, rng.below(1 << 32), rng));
                    i += 1;
                }
            }
        }
        segment += 1;
    }
    stream
}

/// The false-positive proxy: productive signals with varied signatures —
/// unique draws from a 2^48 space plus a deterministic similar-but-varying
/// twist (a period-101 value walk, far above the cycle detector's max
/// period). Nothing repeats consecutively; both policies must stay at zero
/// detections.
fn productive_stream(rng: &mut XorShift64, len: usize) -> Vec<Signal> {
    (0..len)
        .map(|i| {
            let hash = if i % 2 == 0 {
                0x9E37_0000_0000_0000 + ((i / 2) % 101) as u64
            } else {
                0xC0DE_0000_0000_0000 + rng.below(1 << 48)
            };
            signal(i as u64 + 1, hash, rng)
        })
        .collect()
}

/// Run the policy over the stream with a bounded history window: one timed
/// evaluation per signal. Returns the per-evaluation latencies in nanoseconds
/// and the total non-Observe verdicts.
fn latency_suite(policy: &LoopPolicy, stream: &[Signal], window: usize) -> (Vec<u64>, usize) {
    let mut latencies = Vec::with_capacity(stream.len());
    let mut detections = 0usize;
    for (i, signal) in stream.iter().enumerate() {
        let history = &stream[i.saturating_sub(window)..i];
        let start = Instant::now();
        let verdict = policy.evaluate(signal, history);
        latencies.push(start.elapsed().as_nanos() as u64);
        if !verdict.is_observe() {
            detections += 1;
        }
    }
    (latencies, detections)
}

fn percentile_ns(sorted: &[u64], q: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = ((sorted.len() - 1) as f64 * q).round() as usize;
    sorted[idx]
}

fn mean_ns(latencies: &[u64]) -> u64 {
    if latencies.is_empty() {
        return 0;
    }
    latencies.iter().sum::<u64>() / latencies.len() as u64
}

fn main() {
    const ITERATIONS: usize = 200_000;
    const HISTORY_WINDOW: usize = 64;
    const PRODUCTIVE_LEN: usize = 10_000;

    let mut rng = XorShift64::new(SEED);
    let stream = mixed_stream(&mut rng, ITERATIONS);
    let mut productive_rng = XorShift64::new(PRODUCTIVE_SEED);
    let productive = productive_stream(&mut productive_rng, PRODUCTIVE_LEN);

    let baseline = baseline_policy("omlx");
    let extended = extended_policy("omlx");

    // Warm the branches once so the first timed iterations do not dominate
    // the means; the warm-up verdicts are discarded.
    let _ = latency_suite(&baseline, &stream, HISTORY_WINDOW);
    let _ = latency_suite(&extended, &stream, HISTORY_WINDOW);

    let (mut baseline_lat, baseline_detections) = latency_suite(&baseline, &stream, HISTORY_WINDOW);
    let (mut extended_lat, extended_detections) = latency_suite(&extended, &stream, HISTORY_WINDOW);
    baseline_lat.sort_unstable();
    extended_lat.sort_unstable();

    println!(
        "loop-guard bench — deterministic evaluation latency \
         (std-only xorshift64, seed {SEED:#018x})"
    );
    println!(
        "stream: {ITERATIONS} evaluations over a bounded {HISTORY_WINDOW}-signal history window; \
         policies at the shared fixture defaults"
    );
    println!("baseline: repeat-signature + burn-rate + no-progress");
    println!(
        "extended: baseline + cycle (min_repetitions {CYCLE_MIN_REPETITIONS}, max_period {CYCLE_MAX_PERIOD})"
    );
    println!();
    println!(
        "baseline | p50 = {:>7} ns | p95 = {:>7} ns | mean = {:>7} ns | detections = {}",
        percentile_ns(&baseline_lat, 0.50),
        percentile_ns(&baseline_lat, 0.95),
        mean_ns(&baseline_lat),
        baseline_detections
    );
    println!(
        "extended | p50 = {:>7} ns | p95 = {:>7} ns | mean = {:>7} ns | detections = {}",
        percentile_ns(&extended_lat, 0.50),
        percentile_ns(&extended_lat, 0.95),
        mean_ns(&extended_lat),
        extended_detections
    );
    let p50_overhead =
        percentile_ns(&extended_lat, 0.50) as i64 - percentile_ns(&baseline_lat, 0.50) as i64;
    let p95_overhead =
        percentile_ns(&extended_lat, 0.95) as i64 - percentile_ns(&baseline_lat, 0.95) as i64;
    let mean_overhead = mean_ns(&extended_lat) as i64 - mean_ns(&baseline_lat) as i64;
    println!(
        "cycle overhead (extended - baseline) | p50 = {p50_overhead} ns | p95 = {p95_overhead} ns | mean = {mean_overhead} ns"
    );

    let (_, baseline_productive) = latency_suite(&baseline, &productive, HISTORY_WINDOW);
    let (_, extended_productive) = latency_suite(&extended, &productive, HISTORY_WINDOW);
    println!();
    println!(
        "productive-sequence false-positive proxy ({PRODUCTIVE_LEN} signals, varied signatures): \
         baseline detections = {baseline_productive}, extended detections = {extended_productive}"
    );
}

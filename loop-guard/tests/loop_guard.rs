//! Integration tests for loop-guard: signal semantics, detectors, policy
//! composition, per-provider isolation and config validation.
//!
//! All tests drive the crate through its public API only; timestamps are
//! injected via `Signal` — no wall clock is read anywhere.

use loop_guard::{
    BurnRateDetector, ConfigError, CycleDetector, LoopAction, LoopDetector, LoopPolicy,
    LoopPolicyRegistry, LoopVerdict, NoProgressDetector, RepeatSignatureDetector, Signal,
};
use std::time::Duration;

fn sig(turn: u64, tools: u64, secs: u64, hash: Option<u64>, tokens_in: Option<u64>) -> Signal {
    let mut s = Signal::new(turn, tools, Duration::from_secs(secs));
    s.tool_signature_hash = hash;
    s.tokens_in = tokens_in;
    s
}

fn repeated(turn: u64, secs: u64, hash: u64, tokens_in: Option<u64>) -> Signal {
    sig(turn, turn, secs, Some(hash), tokens_in)
}

// ---------------------------------------------------------------------------
// Signal semantics (S5): unknown != 0
// ---------------------------------------------------------------------------

#[test]
fn signal_unknown_fields_are_none_not_zero() {
    let s = Signal::new(0, 0, Duration::ZERO);
    assert_eq!(s.tool_signature_hash, None);
    assert_eq!(s.tokens_in, None);
    assert_eq!(s.tokens_out, None);
    assert_eq!(s.turn_index, 0);
    assert_eq!(s.tool_count, 0);
}

// ---------------------------------------------------------------------------
// RepeatSignatureDetector
// ---------------------------------------------------------------------------

#[test]
fn repeat_fires_after_n_identical_signatures() {
    let d = RepeatSignatureDetector::new(3, "break the loop".into(), None).unwrap();
    let history = vec![repeated(1, 10, 0xABCD, None), repeated(2, 20, 0xABCD, None)];
    let current = repeated(3, 30, 0xABCD, None);
    let v = d.evaluate(&current, &history);
    assert!(
        matches!(&v.action, LoopAction::Inject { prompt } if prompt == "break the loop"),
        "expected Inject with the break prompt, got {:?}",
        v.action
    );
    assert_eq!(v.detector, "repeat-signature");
    assert!(!v.evidence.is_empty(), "verdict must carry evidence");
    assert_eq!(v.evidence[0].observed, 3);
    assert_eq!(v.evidence[0].threshold, 3);
}

#[test]
fn repeat_stays_observe_below_threshold() {
    let d = RepeatSignatureDetector::new(3, "p".into(), None).unwrap();
    let history = vec![repeated(1, 10, 0xABCD, None)];
    let current = repeated(2, 20, 0xABCD, None);
    assert!(d.evaluate(&current, &history).is_observe());
}

#[test]
fn repeat_ignores_none_signatures() {
    let d = RepeatSignatureDetector::new(2, "p".into(), None).unwrap();
    // A None signature between two identical ones breaks the consecutive run.
    let history = vec![repeated(1, 10, 7, None), sig(2, 2, 20, None, None)];
    let current = repeated(3, 30, 7, None);
    assert!(
        d.evaluate(&current, &history).is_observe(),
        "None signature must break the consecutive run, not count as a repeat"
    );
    // A current signal with an unknown signature never fires.
    let v = d.evaluate(&sig(4, 4, 40, None, None), &[repeated(1, 10, 7, None)]);
    assert!(v.is_observe());
}

#[test]
fn repeat_stop_action_at_stop_threshold() {
    let d = RepeatSignatureDetector::new(2, "p".into(), Some(3)).unwrap();
    let history = vec![repeated(1, 10, 7, None), repeated(2, 20, 7, None)];
    let current = repeated(3, 30, 7, None);
    let v = d.evaluate(&current, &history);
    assert!(
        matches!(&v.action, LoopAction::Stop { reason } if !reason.is_empty()),
        "expected Stop at the stop threshold, got {:?}",
        v.action
    );
}

// ---------------------------------------------------------------------------
// BurnRateDetector
// ---------------------------------------------------------------------------

#[test]
fn burn_rate_fires_with_supplied_timestamps() {
    let d = BurnRateDetector::new(Duration::from_secs(60), 1_000, "p".into(), None).unwrap();
    let history = vec![
        repeated(1, 10, 5, Some(400)),
        repeated(2, 20, 5, Some(300)),
        repeated(3, 30, 5, Some(200)),
    ];
    let current = repeated(4, 40, 5, Some(100));
    let v = d.evaluate(&current, &history);
    assert!(
        matches!(&v.action, LoopAction::Inject { prompt } if prompt == "p"),
        "expected Inject once the window accumulates >= threshold, got {:?}",
        v.action
    );
    assert_eq!(v.detector, "burn-rate");
    assert_eq!(v.evidence[0].observed, 1_000);
    assert_eq!(v.evidence[0].threshold, 1_000);
}

#[test]
fn burn_rate_does_not_treat_missing_tokens_as_zero() {
    let d = BurnRateDetector::new(Duration::from_secs(60), 1_000, "p".into(), None).unwrap();
    // Many signals, all with unknown token counts: unknown must never fire.
    let history: Vec<Signal> = (1..=10).map(|t| repeated(t, t * 10, 5, None)).collect();
    let current = repeated(11, 110, 5, None);
    assert!(
        d.evaluate(&current, &history).is_observe(),
        "missing tokens_in must not be counted as zero burn"
    );
}

#[test]
fn burn_rate_excludes_signals_outside_window() {
    let d = BurnRateDetector::new(Duration::from_secs(60), 1_000, "p".into(), None).unwrap();
    // Old burn (t=10..30) is far outside the 60s window of the current signal.
    let history = vec![repeated(1, 10, 5, Some(900)), repeated(2, 20, 5, Some(900))];
    let current = repeated(3, 1_000, 5, Some(50));
    let v = d.evaluate(&current, &history);
    assert!(
        v.is_observe(),
        "signals older than the window must not count, got {:?}",
        v.action
    );
}

#[test]
fn burn_rate_resets_on_new_signature() {
    let d = BurnRateDetector::new(Duration::from_secs(60), 1_000, "p".into(), None).unwrap();
    // Heavy burn under signature A, then progress to signature B, then a
    // small signal back on A: only the post-B accumulation counts.
    let history = vec![
        repeated(1, 10, 0xAA, Some(900)),
        repeated(2, 20, 0xBB, Some(900)),
    ];
    let current = repeated(3, 30, 0xAA, Some(50));
    assert!(
        d.evaluate(&current, &history).is_observe(),
        "a new signature must reset the burn accumulation, got {:?}",
        d.evaluate(&current, &history).action
    );
}

// ---------------------------------------------------------------------------
// NoProgressDetector
// ---------------------------------------------------------------------------

#[test]
fn no_progress_fires_when_spans_grow_without_signature_change() {
    let d = NoProgressDetector::new(10, 100, "p".into(), None).unwrap();
    // Same signature across the whole history; turns grow from 1 to 11.
    let history: Vec<Signal> = (1..=5).map(|t| repeated(t, t * 10, 7, None)).collect();
    let current = repeated(11, 110, 7, None);
    let v = d.evaluate(&current, &history);
    assert!(
        matches!(&v.action, LoopAction::Inject { prompt } if prompt == "p"),
        "expected Inject on turn span past the limit, got {:?}",
        v.action
    );
    assert_eq!(v.detector, "no-progress");
}

#[test]
fn no_progress_resets_on_signature_change() {
    let d = NoProgressDetector::new(10, 100, "p".into(), None).unwrap();
    // Signature changed at turn 50: the run of the current signature is short.
    let history = vec![repeated(1, 10, 0xAA, None), repeated(50, 500, 0xBB, None)];
    let current = repeated(51, 510, 0xBB, None);
    assert!(
        d.evaluate(&current, &history).is_observe(),
        "a signature change must reset the no-progress spans, got {:?}",
        d.evaluate(&current, &history).action
    );
}

#[test]
fn no_progress_stays_observe_without_history() {
    let d = NoProgressDetector::new(10, 100, "p".into(), None).unwrap();
    let current = repeated(1, 10, 7, None);
    assert!(d.evaluate(&current, &[]).is_observe());
}

// ---------------------------------------------------------------------------
// LoopPolicy composition (S2): first non-Observe wins
// ---------------------------------------------------------------------------

#[test]
fn policy_returns_first_non_observe_verdict() {
    let policy = LoopPolicy::builder("omlx")
        .add_detector(RepeatSignatureDetector::new(2, "repeat-break".into(), None).unwrap())
        .add_detector(
            BurnRateDetector::new(Duration::from_secs(60), 1_000, "burn-break".into(), None)
                .unwrap(),
        )
        .try_build()
        .unwrap();
    // Both detectors would fire; the first one in composition order wins.
    let history = vec![repeated(1, 10, 5, Some(600)), repeated(2, 20, 5, Some(600))];
    let current = repeated(3, 30, 5, Some(600));
    let v = policy.evaluate(&current, &history);
    assert_eq!(v.detector, "repeat-signature");
    assert!(matches!(&v.action, LoopAction::Inject { prompt } if prompt == "repeat-break"));
}

#[test]
fn policy_observe_when_no_detector_fires() {
    let policy = LoopPolicy::builder("omlx")
        .add_detector(RepeatSignatureDetector::new(5, "p".into(), None).unwrap())
        .try_build()
        .unwrap();
    let history = vec![repeated(1, 10, 5, None)];
    let current = repeated(2, 20, 5, None);
    let v = policy.evaluate(&current, &history);
    assert!(v.is_observe());
    assert!(matches!(v.action, LoopAction::Observe));
}

#[test]
fn default_policy_is_observe_only() {
    // Additive contract (S4): an unconfigured policy never fires.
    let policy = LoopPolicy::observe_only("omlx");
    let history: Vec<Signal> = (1..=100).map(|t| repeated(t, t * 10, 5, Some(1))).collect();
    let current = repeated(101, 1_010, 5, Some(1));
    assert!(policy.evaluate(&current, &history).is_observe());
    assert_eq!(policy.detector_count(), 0);
}

// ---------------------------------------------------------------------------
// Per-provider isolation (S2)
// ---------------------------------------------------------------------------

#[test]
fn per_provider_config_is_isolated() {
    let registry = LoopPolicyRegistry::builder()
        .add_policy(
            LoopPolicy::builder("omlx")
                .add_detector(RepeatSignatureDetector::new(2, "omlx-break".into(), None).unwrap())
                .try_build()
                .unwrap(),
        )
        .add_policy(LoopPolicy::observe_only("nan"))
        .try_build()
        .unwrap();
    let history = vec![repeated(1, 10, 5, None), repeated(2, 20, 5, None)];
    let current = repeated(3, 30, 5, None);
    let omlx = registry.for_provider("omlx");
    let nan = registry.for_provider("nan");
    assert!(!omlx.evaluate(&current, &history).is_observe());
    assert!(nan.evaluate(&current, &history).is_observe());
    // Unknown provider falls back to the observe-only default.
    assert!(registry
        .for_provider("custom-unknown")
        .evaluate(&current, &history)
        .is_observe());
}

// ---------------------------------------------------------------------------
// Config validation: invalid config rejected with a named error (S2/S4)
// ---------------------------------------------------------------------------

#[test]
fn invalid_detector_config_is_rejected() {
    fn expect_err<T>(result: Result<T, ConfigError>, expected: ConfigError) {
        match result {
            Err(err) => assert_eq!(err, expected),
            Ok(_) => panic!("expected error {expected:?}, got Ok"),
        }
    }
    expect_err(
        RepeatSignatureDetector::new(1, "p".into(), None),
        ConfigError::RepeatThresholdTooLow { threshold: 1 },
    );
    expect_err(
        RepeatSignatureDetector::new(3, String::new(), None),
        ConfigError::EmptyBreakPrompt,
    );
    expect_err(
        RepeatSignatureDetector::new(3, "p".into(), Some(2)),
        ConfigError::StopThresholdBelowThreshold {
            stop: 2,
            threshold: 3,
        },
    );
    expect_err(
        BurnRateDetector::new(Duration::ZERO, 100, "p".into(), None),
        ConfigError::ZeroWindow,
    );
    expect_err(
        BurnRateDetector::new(Duration::from_secs(60), 0, "p".into(), None),
        ConfigError::ZeroTokenThreshold,
    );
    expect_err(
        NoProgressDetector::new(0, 100, "p".into(), None),
        ConfigError::ZeroSpan,
    );
    expect_err(
        LoopPolicy::builder("").try_build(),
        ConfigError::EmptyProviderName,
    );
    expect_err(
        LoopPolicyRegistry::builder()
            .add_policy(LoopPolicy::observe_only("omlx"))
            .add_policy(LoopPolicy::observe_only("omlx"))
            .try_build(),
        ConfigError::DuplicateProvider {
            provider: "omlx".into(),
        },
    );
}

// ---------------------------------------------------------------------------
// Verdict defaults + trait object safety (S2)
// ---------------------------------------------------------------------------

#[test]
fn default_verdict_is_observe() {
    let v = LoopVerdict::observe();
    assert!(v.is_observe());
    assert!(matches!(v.action, LoopAction::Observe));
    assert!(v.evidence.is_empty());
}

#[test]
fn detectors_are_object_safe_and_composable() {
    // &dyn LoopDetector is the composition primitive: no inheritance chains.
    let detectors: Vec<Box<dyn LoopDetector>> = vec![
        Box::new(RepeatSignatureDetector::new(2, "r".into(), None).unwrap()),
        Box::new(NoProgressDetector::new(2, 2, "n".into(), None).unwrap()),
    ];
    let history = vec![repeated(1, 10, 5, None), repeated(2, 20, 5, None)];
    let current = repeated(3, 30, 5, None);
    let verdicts: Vec<LoopVerdict> = detectors
        .iter()
        .map(|d| d.evaluate(&current, &history))
        .collect();
    assert_eq!(
        verdicts.len(),
        2,
        "both detectors must evaluate independently"
    );
    assert!(
        verdicts.iter().all(|v| !v.is_observe()),
        "both detectors must fire on the same repeating signal"
    );
}

// ---------------------------------------------------------------------------
// Shared contract fixture (`contracts/loop-guard.json`, S4): one flat source
// of truth that the Rust crate tests, the Go mirror tripwire
// `TestLoopGuardDefaultsMatchOmlx` and the wire contract all read. Every value
// is the contract as the tree carries it today. The crate has zero runtime
// dependencies and no JSON facility, so the flat fixture is read with small
// targeted extractors for its top-level keys.
// ---------------------------------------------------------------------------

fn fixture_text() -> String {
    let path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../contracts/loop-guard.json");
    std::fs::read_to_string(&path).unwrap_or_else(|err| {
        panic!(
            "missing shared loop-guard fixture {}: {err}",
            path.display()
        )
    })
}

/// The value of a top-level string key, e.g. `"break_prompt": "..."`.
fn fixture_string(text: &str, key: &str) -> String {
    let marker = format!("\"{key}\"");
    let start = text
        .find(&marker)
        .unwrap_or_else(|| panic!("the shared fixture is missing key {key:?}"));
    let rest = &text[start + marker.len()..];
    let colon = rest
        .find(':')
        .unwrap_or_else(|| panic!("fixture key {key:?} must be followed by ':'"));
    let after = rest[colon + 1..].trim_start();
    let inner = after
        .strip_prefix('"')
        .unwrap_or_else(|| panic!("fixture key {key:?} must hold a string"));
    let end = inner
        .find('"')
        .unwrap_or_else(|| panic!("fixture key {key:?} string is not terminated"));
    inner[..end].to_string()
}

/// The value of a top-level numeric key.
fn fixture_number(text: &str, key: &str) -> u64 {
    let marker = format!("\"{key}\"");
    let start = text
        .find(&marker)
        .unwrap_or_else(|| panic!("the shared fixture is missing key {key:?}"));
    let rest = &text[start + marker.len()..];
    let colon = rest
        .find(':')
        .unwrap_or_else(|| panic!("fixture key {key:?} must be followed by ':'"));
    let token: String = rest[colon + 1..]
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    token
        .parse()
        .unwrap_or_else(|err| panic!("fixture key {key:?} must hold a number: {err}"))
}

/// The values of a top-level string-array key, e.g. `"actions": [...]`.
fn fixture_string_array(text: &str, key: &str) -> Vec<String> {
    let marker = format!("\"{key}\"");
    let start = text
        .find(&marker)
        .unwrap_or_else(|| panic!("the shared fixture is missing key {key:?}"));
    let rest = &text[start + marker.len()..];
    let colon = rest
        .find(':')
        .unwrap_or_else(|| panic!("fixture key {key:?} must be followed by ':'"));
    let after = rest[colon + 1..].trim_start();
    let open = after
        .find('[')
        .unwrap_or_else(|| panic!("fixture key {key:?} must hold an array"));
    let array = &after[open..];
    let close = array
        .find(']')
        .unwrap_or_else(|| panic!("fixture key {key:?} array is not terminated"));
    let inner = &array[1..close];
    if inner.trim().is_empty() {
        return Vec::new();
    }
    inner
        .split(',')
        .map(|item| {
            let item = item.trim();
            let value = item
                .strip_prefix('"')
                .unwrap_or_else(|| panic!("fixture key {key:?} must hold an array of strings"));
            let end = value
                .find('"')
                .unwrap_or_else(|| panic!("fixture key {key:?} array string is not terminated"));
            value[..end].to_string()
        })
        .collect()
}

#[test]
fn crate_defaults_match_the_shared_fixture() {
    let text = fixture_text();
    let threshold = fixture_number(&text, "repeat_signature_threshold");
    let window_secs = fixture_number(&text, "burn_rate_window_secs");
    let max_tokens_in = fixture_number(&text, "burn_rate_max_tokens_in");
    let max_turn_span = fixture_number(&text, "no_progress_max_turn_span");
    let max_tool_span = fixture_number(&text, "no_progress_max_tool_span");

    // The crate's constructors accept the fixture's defaults: the values the
    // tree carries today pass the crate's own validation rules.
    let repeat = RepeatSignatureDetector::new(threshold as usize, "p".into(), None).unwrap();
    let burn = BurnRateDetector::new(
        Duration::from_secs(window_secs),
        max_tokens_in,
        "p".into(),
        None,
    )
    .unwrap();
    let no_progress =
        NoProgressDetector::new(max_turn_span, max_tool_span, "p".into(), None).unwrap();

    // repeat-signature: threshold-1 consecutive signatures stay observe; the
    // threshold-th one injects.
    let run: Vec<Signal> = (1..=threshold)
        .map(|t| repeated(t, t * 10, 0xABCD, None))
        .collect();
    let at_threshold = repeat.evaluate(
        &run[(threshold - 1) as usize],
        &run[..(threshold - 1) as usize],
    );
    assert!(
        matches!(&at_threshold.action, LoopAction::Inject { .. }),
        "repeat-signature must inject at the fixture's threshold, got {:?}",
        at_threshold.action
    );
    let below = repeat.evaluate(
        &run[(threshold - 2) as usize],
        &run[..(threshold - 2) as usize],
    );
    assert!(
        below.is_observe(),
        "repeat-signature must stay observe one signature below the fixture's threshold, got {:?}",
        below.action
    );

    // burn-rate: the fixture's max tokens within the fixture's window inject;
    // one token less stays observe.
    let fired = burn.evaluate(&repeated(1, 10, 0xABCD, Some(max_tokens_in)), &[]);
    assert!(
        matches!(&fired.action, LoopAction::Inject { .. }),
        "burn-rate must inject at the fixture's max tokens, got {:?}",
        fired.action
    );
    let quiet = burn.evaluate(&repeated(1, 10, 0xABCD, Some(max_tokens_in - 1)), &[]);
    assert!(
        quiet.is_observe(),
        "burn-rate must stay observe one token below the fixture's max, got {:?}",
        quiet.action
    );

    // no-progress: a turn span of exactly the fixture's limit injects; one
    // turn less stays observe (the tool span stays below its limit too).
    let history = vec![repeated(1, 10, 0xABCD, None)];
    let at_span = no_progress.evaluate(
        &repeated(1 + max_turn_span, (1 + max_turn_span) * 10, 0xABCD, None),
        &history,
    );
    assert!(
        matches!(&at_span.action, LoopAction::Inject { .. }),
        "no-progress must inject at the fixture's turn span, got {:?}",
        at_span.action
    );
    let under = no_progress.evaluate(
        &repeated(max_turn_span, max_turn_span * 10, 0xABCD, None),
        &history,
    );
    assert!(
        under.is_observe(),
        "no-progress must stay observe one turn below the fixture's span, got {:?}",
        under.action
    );
}

#[test]
fn action_spellings_match_the_shared_fixture() {
    let text = fixture_text();
    let actions = fixture_string_array(&text, "actions");
    // The crate's action contract is exactly the three LoopAction variants;
    // their wire spellings are the variant names lowercased — the metric label
    // and the X-Omlx-Loop-Guard header value both carry these.
    let crate_actions: Vec<String> = [
        stringify!(LoopAction::Observe),
        stringify!(LoopAction::Inject),
        stringify!(LoopAction::Stop),
    ]
    .iter()
    .map(|name| {
        name.split("::")
            .nth(1)
            .expect("stringify! yields LoopAction::Variant")
            .to_lowercase()
    })
    .collect();
    assert_eq!(
        actions, crate_actions,
        "the fixture's action values must be the crate's LoopAction variants in wire spelling"
    );
}

#[test]
fn break_prompt_flows_verbatim_into_inject_verdicts() {
    let text = fixture_text();
    let prompt = fixture_string(&text, "break_prompt");

    // All three detectors carry the fixture's prompt verbatim into Inject.
    let repeat = RepeatSignatureDetector::new(2, prompt.clone(), None).unwrap();
    let history = vec![repeated(1, 10, 0xABCD, None)];
    let v = repeat.evaluate(&repeated(2, 20, 0xABCD, None), &history);
    assert!(
        matches!(&v.action, LoopAction::Inject { prompt: p } if *p == prompt),
        "repeat-signature must inject the fixture's break prompt verbatim, got {:?}",
        v.action
    );

    let burn = BurnRateDetector::new(Duration::from_secs(60), 1_000, prompt.clone(), None).unwrap();
    let v = burn.evaluate(&repeated(1, 10, 0xABCD, Some(1_000)), &[]);
    assert!(
        matches!(&v.action, LoopAction::Inject { prompt: p } if *p == prompt),
        "burn-rate must inject the fixture's break prompt verbatim, got {:?}",
        v.action
    );

    let no_progress = NoProgressDetector::new(10, 100, prompt.clone(), None).unwrap();
    let history = vec![repeated(1, 10, 0xABCD, None)];
    let v = no_progress.evaluate(&repeated(11, 110, 0xABCD, None), &history);
    assert!(
        matches!(&v.action, LoopAction::Inject { prompt: p } if *p == prompt),
        "no-progress must inject the fixture's break prompt verbatim, got {:?}",
        v.action
    );
}

// ---------------------------------------------------------------------------
// CycleDetector (S2): A-B-A-B and longer cycles over the signature history
// ---------------------------------------------------------------------------

#[test]
fn cycle_fires_on_alternating_abab() {
    let d = CycleDetector::new(2, 4, "cycle-break".into(), None).unwrap();
    // Sequence A-B-A-B: the 2-step block [A, B] repeats twice at the tail.
    let history = vec![
        repeated(1, 10, 0xAA, None),
        repeated(2, 20, 0xBB, None),
        repeated(3, 30, 0xAA, None),
    ];
    let v = d.evaluate(&repeated(4, 40, 0xBB, None), &history);
    assert!(
        matches!(&v.action, LoopAction::Inject { prompt } if prompt == "cycle-break"),
        "expected Inject on A-B-A-B, got {:?}",
        v.action
    );
    assert_eq!(v.detector, "cycle");
    assert_eq!(
        v.evidence.len(),
        1,
        "the verdict must carry exactly the cycle evidence"
    );
    assert_eq!(v.evidence[0].metric, "cycle_repetitions");
    assert_eq!(v.evidence[0].observed, 2);
    assert_eq!(v.evidence[0].threshold, 2);
}

#[test]
fn cycle_fires_on_period3_when_max_period_allows() {
    let d = CycleDetector::new(2, 4, "p".into(), None).unwrap();
    // A-B-C-A-B-C: the 3-step block repeats twice; period 3 <= max_period 4.
    let history = vec![
        repeated(1, 10, 0xA1, None),
        repeated(2, 20, 0xB2, None),
        repeated(3, 30, 0xC3, None),
        repeated(4, 40, 0xA1, None),
        repeated(5, 50, 0xB2, None),
    ];
    let v = d.evaluate(&repeated(6, 60, 0xC3, None), &history);
    assert!(
        matches!(&v.action, LoopAction::Inject { .. }),
        "expected Inject on A-B-C-A-B-C, got {:?}",
        v.action
    );
    assert_eq!(v.detector, "cycle");
    assert_eq!(v.evidence[0].metric, "cycle_repetitions");
    assert_eq!(v.evidence[0].observed, 2);
    assert_eq!(v.evidence[0].threshold, 2);
}

#[test]
fn cycle_does_not_fire_on_a_single_repeated_signature() {
    let d = CycleDetector::new(2, 4, "p".into(), None).unwrap();
    // A-A-A-A: the 2-step block [A, A] repeats, but it holds one distinct
    // value — an all-identical block is repeat-signature's job, never cycle's.
    let history: Vec<Signal> = (1..=3).map(|t| repeated(t, t * 10, 0xAA, None)).collect();
    let v = d.evaluate(&repeated(4, 40, 0xAA, None), &history);
    assert!(
        v.is_observe(),
        "an all-identical block must not fire cycle, got {:?}",
        v.action
    );
}

#[test]
fn cycle_unknown_signature_in_the_window_breaks_detection() {
    let d = CycleDetector::new(2, 4, "p".into(), None).unwrap();
    // A None inside the inspected trailing window disqualifies the period:
    // unknown is never a confirmed repeat.
    let history = vec![
        repeated(1, 10, 0xAA, None),
        repeated(2, 20, 0xBB, None),
        repeated(3, 30, 0xAA, None),
        sig(4, 4, 40, None, None),
    ];
    let v = d.evaluate(&repeated(5, 50, 0xBB, None), &history);
    assert!(
        v.is_observe(),
        "a None inside the trailing window must break detection, got {:?}",
        v.action
    );

    // A None deeper in the run breaks the consecutive blocks: only one
    // certified trailing block pair remains, below min_repetitions.
    let history2 = vec![
        repeated(1, 10, 0xAA, None),
        repeated(2, 20, 0xBB, None),
        repeated(3, 30, 0xAA, None),
        repeated(4, 40, 0xBB, None),
        sig(5, 5, 50, None, None),
        repeated(6, 60, 0xAA, None),
    ];
    let v2 = d.evaluate(&repeated(7, 70, 0xBB, None), &history2);
    assert!(
        v2.is_observe(),
        "a None breaking the consecutive blocks must stay observe, got {:?}",
        v2.action
    );
}

#[test]
fn cycle_stays_observe_on_a_varied_productive_sequence() {
    let d = CycleDetector::new(2, 4, "p".into(), None).unwrap();
    // A productive sequence with similar-but-varying signatures: no trailing
    // block repeats.
    let hashes = [
        0x11u64, 0x22, 0x33, 0x44, 0x11, 0x55, 0x22, 0x66, 0x77, 0x88,
    ];
    let history: Vec<Signal> = hashes[..hashes.len() - 1]
        .iter()
        .enumerate()
        .map(|(i, &h)| repeated(i as u64 + 1, (i as u64 + 1) * 10, h, None))
        .collect();
    let current = repeated(10, 100, hashes[hashes.len() - 1], None);
    let v = d.evaluate(&current, &history);
    assert!(
        v.is_observe(),
        "a varied productive sequence must yield no cycle detection, got {:?}",
        v.action
    );

    // The same sequence through the full composition (baseline + cycle):
    // no detector fires.
    let policy = LoopPolicy::builder("omlx")
        .add_detector(RepeatSignatureDetector::new(3, "p".into(), None).unwrap())
        .add_detector(
            BurnRateDetector::new(Duration::from_secs(60), 1_000, "p".into(), None).unwrap(),
        )
        .add_detector(NoProgressDetector::new(50, 100, "p".into(), None).unwrap())
        .cycle(2, 4, "p".into(), None)
        .try_build()
        .unwrap();
    let pv = policy.evaluate(&current, &history);
    assert!(
        pv.is_observe(),
        "the composed policy must stay observe on a productive sequence, got {:?}",
        pv.action
    );
}

#[test]
fn cycle_stop_action_at_stop_threshold() {
    let d = CycleDetector::new(2, 4, "p".into(), Some(3)).unwrap();
    // A-B-A-B-A-B: three repetitions of the 2-step block reach stop_after 3.
    let hashes = [0xAAu64, 0xBB, 0xAA, 0xBB, 0xAA];
    let history: Vec<Signal> = hashes
        .iter()
        .enumerate()
        .map(|(i, &h)| repeated(i as u64 + 1, (i as u64 + 1) * 10, h, None))
        .collect();
    let v = d.evaluate(&repeated(6, 60, 0xBB, None), &history);
    assert!(
        matches!(&v.action, LoopAction::Stop { reason } if !reason.is_empty()),
        "expected Stop at the stop threshold, got {:?}",
        v.action
    );
    assert_eq!(v.detector, "cycle");

    // Two repetitions inject — below stop_after 3.
    let short = vec![
        repeated(1, 10, 0xAA, None),
        repeated(2, 20, 0xBB, None),
        repeated(3, 30, 0xAA, None),
    ];
    let v2 = d.evaluate(&repeated(4, 40, 0xBB, None), &short);
    assert!(
        matches!(&v2.action, LoopAction::Inject { .. }),
        "below stop_after the verdict must inject, got {:?}",
        v2.action
    );
}

#[test]
fn cycle_stays_observe_below_min_repetitions() {
    let d = CycleDetector::new(3, 4, "p".into(), None).unwrap();
    // A-B-A-B: two repetitions are below min_repetitions 3.
    let short = vec![
        repeated(1, 10, 0xAA, None),
        repeated(2, 20, 0xBB, None),
        repeated(3, 30, 0xAA, None),
    ];
    let v = d.evaluate(&repeated(4, 40, 0xBB, None), &short);
    assert!(
        v.is_observe(),
        "below min_repetitions the detector must stay observe, got {:?}",
        v.action
    );
    // A-B-A-B-A-B: three repetitions fire.
    let hashes = [0xAAu64, 0xBB, 0xAA, 0xBB, 0xAA];
    let history: Vec<Signal> = hashes
        .iter()
        .enumerate()
        .map(|(i, &h)| repeated(i as u64 + 1, (i as u64 + 1) * 10, h, None))
        .collect();
    let v2 = d.evaluate(&repeated(6, 60, 0xBB, None), &history);
    assert!(
        matches!(&v2.action, LoopAction::Inject { .. }),
        "at min_repetitions the detector must inject, got {:?}",
        v2.action
    );
    assert_eq!(v2.evidence[0].observed, 3);
}

#[test]
fn cycle_invalid_config_is_rejected() {
    fn expect_err(result: Result<CycleDetector, ConfigError>, expected: ConfigError) {
        match result {
            Err(err) => assert_eq!(err, expected),
            Ok(_) => panic!("expected error {expected:?}, got Ok"),
        }
    }
    expect_err(
        CycleDetector::new(1, 4, "p".into(), None),
        ConfigError::CycleMinRepetitionsTooLow { min_repetitions: 1 },
    );
    expect_err(
        CycleDetector::new(2, 1, "p".into(), None),
        ConfigError::CycleMaxPeriodTooLow { max_period: 1 },
    );
    expect_err(
        CycleDetector::new(2, 4, String::new(), None),
        ConfigError::EmptyBreakPrompt,
    );
    expect_err(
        CycleDetector::new(3, 4, "p".into(), Some(2)),
        ConfigError::StopThresholdBelowCycle {
            stop: 2,
            threshold: 3,
        },
    );
    // The policy builder surfaces the same named refusals at build time.
    match LoopPolicy::builder("omlx")
        .cycle(1, 4, "p".into(), None)
        .try_build()
    {
        Err(ConfigError::CycleMinRepetitionsTooLow { min_repetitions: 1 }) => {}
        Ok(_) => panic!("the builder must refuse a cycle min_repetitions below 2"),
        Err(other) => panic!("expected CycleMinRepetitionsTooLow, got {other:?}"),
    }
    // A valid cycle block composes through the builder.
    let policy = LoopPolicy::builder("omlx")
        .cycle(2, 4, "p".into(), None)
        .try_build()
        .unwrap();
    assert_eq!(policy.detector_count(), 1);
}

// ---------------------------------------------------------------------------
// T5 hardening (advisories R2-001/R4-1/R4-2, S3/S8): the max_period cap and
// the overflow-safe prerequisite arithmetic
// ---------------------------------------------------------------------------

#[test]
fn cycle_max_period_above_the_cap_is_refused() {
    // The cap is a public bound: 32 is the largest accepted period.
    assert_eq!(CycleDetector::MAX_PERIOD, 32);
    // One above the cap is refused with the named variant.
    match CycleDetector::new(2, CycleDetector::MAX_PERIOD + 1, "p".into(), None) {
        Err(ConfigError::CycleMaxPeriodTooHigh { max_period: 33 }) => {}
        Ok(_) => panic!("the constructor must refuse a max_period above the cap"),
        Err(other) => panic!("expected CycleMaxPeriodTooHigh, got {other:?}"),
    }
    // The refusal message names the bound, like the existing error style.
    let err =
        CycleDetector::new(2, 33, "p".into(), None).expect_err("max_period 33 must be refused");
    assert!(err.to_string().contains("32"), "{err}");
    // The cap itself is accepted, with the same prerequisite shape.
    let at_cap = CycleDetector::new(2, CycleDetector::MAX_PERIOD, "p".into(), None)
        .expect("max_period 32 must be accepted");
    assert_eq!(at_cap.min_history(), 32 * 2 - 1);
    // The policy builder surfaces the same named refusal.
    match LoopPolicy::builder("omlx")
        .cycle(2, 33, "p".into(), None)
        .try_build()
    {
        Err(ConfigError::CycleMaxPeriodTooHigh { max_period: 33 }) => {}
        Ok(_) => panic!("the builder must refuse a cycle max_period above the cap"),
        Err(other) => panic!("expected CycleMaxPeriodTooHigh, got {other:?}"),
    }
}

#[test]
fn cycle_max_period_refusal_message_tracks_the_public_cap() {
    // R2-001: the Display formats the bound from the public constant, so
    // the message tracks CycleDetector::MAX_PERIOD instead of a hardcoded
    // literal that a constant change would leave stale.
    let err = ConfigError::CycleMaxPeriodTooHigh { max_period: 33 };
    let cap = CycleDetector::MAX_PERIOD.to_string();
    assert!(
        err.to_string().contains(&cap),
        "the refusal must name the public cap {cap}, got {err}"
    );
    assert_eq!(
        err.to_string(),
        format!("cycle max period must be <= {cap}, got 33"),
        "the refusal message must be derived from the public cap"
    );
}

#[test]
fn cycle_prerequisite_arithmetic_is_overflow_safe() {
    // min_repetitions is unbounded: the prerequisite saturates instead of
    // overflowing (a debug panic or a release wrap on the product).
    let huge = CycleDetector::new(usize::MAX, 4, "p".into(), None)
        .expect("an unbounded min_repetitions must still construct");
    assert_eq!(huge.min_history(), usize::MAX - 1);

    // The policy over a bounded history: the saturated prerequisite exceeds
    // the history, so the detector is gated out — Observe, no panic.
    let policy = LoopPolicy::builder("omlx")
        .cycle(usize::MAX, 4, "p".into(), None)
        .try_build()
        .unwrap();
    let varied: Vec<Signal> = (0..64)
        .map(|i| repeated(i + 1, (i + 1) * 10, i, None))
        .collect();
    let verdict = policy.evaluate(&repeated(65, 650, 65, None), &varied);
    assert!(
        verdict.is_observe(),
        "a saturated prerequisite must gate the detector out, got {:?}",
        verdict.action
    );

    // The evaluation walk itself is bounded by the validated cap: max_period
    // 32 over the same bounded history evaluates every candidate period
    // without overflowing and stays observe on a sequence with no cycle.
    let bounded = LoopPolicy::builder("omlx")
        .cycle(2, CycleDetector::MAX_PERIOD, "p".into(), None)
        .try_build()
        .unwrap();
    let verdict = bounded.evaluate(&repeated(65, 650, 65, None), &varied);
    assert!(
        verdict.is_observe(),
        "a varied all-distinct sequence must stay observe at the cap, got {:?}",
        verdict.action
    );
}

// ---------------------------------------------------------------------------
// Prerequisite-gated evaluation (S4): min_history
// ---------------------------------------------------------------------------

#[test]
fn cycle_min_history_is_max_period_times_min_repetitions_minus_one() {
    let cycle = CycleDetector::new(2, 4, "p".into(), None).unwrap();
    assert_eq!(cycle.min_history(), 4 * 2 - 1);
    let tight = CycleDetector::new(2, 2, "p".into(), None).unwrap();
    assert_eq!(tight.min_history(), 2 * 2 - 1);

    // PRESERVE: the existing detectors keep the trait default — no history
    // prerequisite, unchanged evaluation at any history length.
    let repeat = RepeatSignatureDetector::new(3, "p".into(), None).unwrap();
    assert_eq!(repeat.min_history(), 0);
    let burn = BurnRateDetector::new(Duration::from_secs(60), 1_000, "p".into(), None).unwrap();
    assert_eq!(burn.min_history(), 0);
    let no_progress = NoProgressDetector::new(50, 100, "p".into(), None).unwrap();
    assert_eq!(no_progress.min_history(), 0);
}

#[test]
fn gated_evaluation_returns_observe_before_min_history_is_met() {
    // period-2 x 2 requirement: min_history = 3 history entries before the
    // current signal.
    let policy = LoopPolicy::builder("omlx")
        .cycle(2, 2, "cycle-break".into(), None)
        .try_build()
        .unwrap();
    // Only 3 signals (2 history entries): the detector is gated out, the
    // policy stays observe.
    let short = vec![repeated(1, 10, 0xAA, None), repeated(2, 20, 0xBB, None)];
    let v = policy.evaluate(&repeated(3, 30, 0xAA, None), &short);
    assert!(
        v.is_observe(),
        "gated evaluation must stay observe before min_history is met, got {:?}",
        v.action
    );
    // min_history met (3 history entries): the same pattern now fires.
    let enough = vec![
        repeated(1, 10, 0xAA, None),
        repeated(2, 20, 0xBB, None),
        repeated(3, 30, 0xAA, None),
    ];
    let fired = policy.evaluate(&repeated(4, 40, 0xBB, None), &enough);
    assert!(
        matches!(&fired.action, LoopAction::Inject { prompt } if prompt == "cycle-break"),
        "expected Inject once min_history is met, got {:?}",
        fired.action
    );
    assert_eq!(fired.detector, "cycle");
}

#[test]
fn gated_detector_is_not_called_at_all() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    struct CountingDetector {
        min_history: usize,
        calls: Arc<AtomicUsize>,
    }

    impl LoopDetector for CountingDetector {
        fn name(&self) -> &'static str {
            "counting"
        }
        fn min_history(&self) -> usize {
            self.min_history
        }
        fn evaluate(&self, _signal: &Signal, _history: &[Signal]) -> LoopVerdict {
            self.calls.fetch_add(1, Ordering::SeqCst);
            LoopVerdict::observe()
        }
    }

    let calls = Arc::new(AtomicUsize::new(0));
    let policy = LoopPolicy::builder("omlx")
        .add_boxed_detector(Box::new(CountingDetector {
            min_history: 5,
            calls: calls.clone(),
        }))
        .try_build()
        .unwrap();

    let sig = |turn: u64| repeated(turn, turn * 10, 7, None);
    // History shorter than the prerequisite: the detector must not be called.
    let short: Vec<Signal> = (1..=4).map(&sig).collect();
    assert!(policy.evaluate(&sig(5), &short).is_observe());
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "a gated detector must not be called"
    );

    // Prerequisite met (history.len() == min_history): the detector is called.
    let enough: Vec<Signal> = (1..=5).map(&sig).collect();
    assert!(policy.evaluate(&sig(6), &enough).is_observe());
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "the detector must be called once the prerequisite is met"
    );
}

// ---------------------------------------------------------------------------
// Cycle fixture parity: the shared fixture carries the cycle defaults
// ---------------------------------------------------------------------------

#[test]
fn cycle_defaults_match_the_shared_fixture() {
    let text = fixture_text();
    let min_repetitions = fixture_number(&text, "cycle_min_repetitions");
    let max_period = fixture_number(&text, "cycle_max_period");

    // The crate accepts the fixture's cycle defaults under its own rules.
    let detector = CycleDetector::new(
        min_repetitions as usize,
        max_period as usize,
        "p".into(),
        None,
    )
    .unwrap();

    // At the fixture's defaults, A-B-A-B injects...
    let history = vec![
        repeated(1, 10, 0xAA, None),
        repeated(2, 20, 0xBB, None),
        repeated(3, 30, 0xAA, None),
    ];
    let fired = detector.evaluate(&repeated(4, 40, 0xBB, None), &history);
    assert!(
        matches!(&fired.action, LoopAction::Inject { .. }),
        "cycle must inject on A-B-A-B at the fixture's defaults, got {:?}",
        fired.action
    );

    // ...an all-identical block stays observe (repeat-signature's job)...
    let same: Vec<Signal> = (1..=3).map(|t| repeated(t, t * 10, 0xAA, None)).collect();
    let quiet = detector.evaluate(&repeated(4, 40, 0xAA, None), &same);
    assert!(
        quiet.is_observe(),
        "cycle must not fire on an all-identical block, got {:?}",
        quiet.action
    );

    // ...and the fixture's max_period bounds detection: a longer cycle stays
    // observe.
    let period = max_period + 1;
    let base: Vec<u64> = (1..=period).collect();
    let mut sequence = base.clone();
    sequence.extend_from_slice(&base);
    let n = sequence.len();
    let history: Vec<Signal> = sequence[..n - 1]
        .iter()
        .enumerate()
        .map(|(i, &h)| repeated(i as u64 + 1, (i as u64 + 1) * 10, h, None))
        .collect();
    let current = repeated(n as u64, (n as u64) * 10, sequence[n - 1], None);
    let longer = detector.evaluate(&current, &history);
    assert!(
        longer.is_observe(),
        "a cycle with period {} above the fixture's max_period {} must stay observe, got {:?}",
        period,
        max_period,
        longer.action
    );
}

// ---------------------------------------------------------------------------
// Detector names (ODD loop-guard-adapter T2): the policy reports the active
// detector names in evaluation order — the order source of truth for the
// consumer diagnostics (the /stats `detectors` report).
// ---------------------------------------------------------------------------

#[test]
fn detector_names_follow_the_evaluation_order() {
    // All four detectors: the names in evaluation order, cycle appended
    // after no-progress.
    let policy = LoopPolicy::builder("omlx")
        .add_detector(RepeatSignatureDetector::new(3, "p".into(), None).unwrap())
        .add_detector(
            BurnRateDetector::new(Duration::from_secs(60), 100_000, "p".into(), None).unwrap(),
        )
        .add_detector(NoProgressDetector::new(50, 100, "p".into(), None).unwrap())
        .cycle(2, 4, "p".into(), None)
        .try_build()
        .unwrap();
    assert_eq!(policy.detector_count(), 4);
    assert_eq!(
        policy.detector_names(),
        vec!["repeat-signature", "burn-rate", "no-progress", "cycle"],
        "the names follow the evaluation order"
    );

    // The existing three-detector policy's names are unchanged.
    let three = LoopPolicy::builder("omlx")
        .add_detector(RepeatSignatureDetector::new(3, "p".into(), None).unwrap())
        .add_detector(
            BurnRateDetector::new(Duration::from_secs(60), 100_000, "p".into(), None).unwrap(),
        )
        .add_detector(NoProgressDetector::new(50, 100, "p".into(), None).unwrap())
        .try_build()
        .unwrap();
    assert_eq!(
        three.detector_names(),
        vec!["repeat-signature", "burn-rate", "no-progress"]
    );

    // The observe-only default carries no names.
    assert!(
        LoopPolicy::observe_only("omlx").detector_names().is_empty(),
        "an empty policy has no detector names"
    );
}

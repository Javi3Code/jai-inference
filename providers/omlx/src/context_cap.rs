//! The per-model context window cap, shared by all three surfaces: the
//! catalog/models listing, the `serve` proxy and the `chat` client.
//!
//! The local qwen4 model is served with a 1M-token `max_model_len`, but the
//! workspace runs it at a 300,000-token context. The cap is a module constant
//! on purpose: it applies uniformly to every surface and every entry point,
//! and the proxy's `limits` section (concurrency, RPM, token budget) is the
//! wrong home for a per-model window — those bound throughput, this bounds
//! the context window itself.
//!
//! The prompt estimate is the documented chars/4 heuristic over the
//! serialized request body — the same heuristic the proxy's token-aware
//! admission uses. It is approximate by design and conservative: the JSON
//! envelope counts too, so the estimate over-reports slightly, which is the
//! safe direction for a cap.

use serde_json::{json, Value};

/// The context window cap, in tokens, for local qwen4 models.
pub const QWEN4_CONTEXT_CAP: u64 = 300_000;

/// The marker a model id must contain (case-insensitive) to be capped. The
/// live catalog's only match is the model served as `qwen4`; the substring
/// also covers future qwen4 variants.
pub const CAPPED_MODEL_MARKER: &str = "qwen4";

/// The context cap for a model id, or `None` when the model is not capped.
pub fn cap_for(model_id: &str) -> Option<u64> {
    if model_id.to_ascii_lowercase().contains(CAPPED_MODEL_MARKER) {
        Some(QWEN4_CONTEXT_CAP)
    } else {
        None
    }
}

/// The conservative prompt token estimate: ~4 characters per token over the
/// serialized request body (the documented chars/4 heuristic).
pub fn prompt_estimate(body: &[u8]) -> u64 {
    body.len() as u64 / 4
}

/// The deterministic refusal message for an over-cap request: it names the
/// model, the cap, the estimate and the heuristic behind it.
pub fn over_cap_message(model_id: &str, cap: u64, estimate: u64) -> String {
    format!(
        "model {model_id:?} is capped at {cap} context tokens by omlx-client, \
         but the prompt estimates at {estimate} tokens (chars/4 over the request body); \
         reduce the prompt to fit the cap"
    )
}

/// Clamp a capped model's top-level `max_tokens` to the remaining context
/// (cap minus the prompt estimate), never below 1, from a body that is
/// already parsed (S6: the serve request path parses the body once and the
/// clamp decision reads from the same parse). `None` when the value carries
/// no integer `max_tokens`, or the requested value already fits — the caller
/// then forwards the body untouched. `Some(rewritten)` only when the clamp
/// actually changes the value; the rewrite re-serializes `value` (key order
/// may change), so it is reserved for capped models only. `value` is updated
/// in place with the clamped value.
pub fn clamp_body_max_tokens_value(value: &mut Value, cap: u64, estimate: u64) -> Option<Vec<u8>> {
    let requested = value.get("max_tokens")?.as_u64()?;
    let remaining = cap.saturating_sub(estimate).max(1);
    if requested <= remaining {
        return None;
    }
    let object = value.as_object_mut()?;
    object.insert("max_tokens".to_string(), json!(remaining));
    serde_json::to_vec(value).ok()
}

/// Clamp a capped model's top-level `max_tokens` to the remaining context
/// (cap minus the prompt estimate), never below 1. `None` when the body is
/// not parseable JSON, carries no integer `max_tokens`, or the requested
/// value already fits — the caller then forwards the body untouched.
/// `Some(rewritten)` only when the clamp actually changes the value; the
/// rewrite re-serializes the body (key order may change), so it is reserved
/// for capped models only.
pub fn clamp_body_max_tokens(body: &[u8], cap: u64, estimate: u64) -> Option<Vec<u8>> {
    let mut value: Value = serde_json::from_slice(body).ok()?;
    clamp_body_max_tokens_value(&mut value, cap, estimate)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cap_is_300k_tokens() {
        assert_eq!(QWEN4_CONTEXT_CAP, 300_000);
    }

    #[test]
    fn only_qwen4_models_are_capped_case_insensitively() {
        assert_eq!(cap_for("qwen4"), Some(QWEN4_CONTEXT_CAP));
        assert_eq!(cap_for("Qwen4"), Some(QWEN4_CONTEXT_CAP));
        assert_eq!(cap_for("QWEN4-27B-4bit"), Some(QWEN4_CONTEXT_CAP));
        assert_eq!(cap_for("my-qwen4-local"), Some(QWEN4_CONTEXT_CAP));
        // The other served models keep their own windows.
        assert_eq!(cap_for("Qwen3-Embedding-8B-4bit-DWQ"), None);
        assert_eq!(cap_for("Qwen3-TTS-12Hz-0.6B-Base-8bit"), None);
        assert_eq!(cap_for("fake-small"), None);
        assert_eq!(cap_for(""), None);
    }

    #[test]
    fn the_estimate_is_chars_over_four() {
        assert_eq!(prompt_estimate(&[]), 0);
        assert_eq!(prompt_estimate(&[b'x'; 800]), 200);
        assert_eq!(prompt_estimate(&[b'x'; 7]), 1);
    }

    #[test]
    fn the_refusal_message_names_model_cap_estimate_and_heuristic() {
        let message = over_cap_message("qwen4", 300_000, 325_000);
        assert!(message.contains("model \"qwen4\""), "{message}");
        assert!(
            message.contains("capped at 300000 context tokens"),
            "{message}"
        );
        assert!(message.contains("325000 tokens"), "{message}");
        assert!(message.contains("chars/4"), "{message}");
    }

    #[test]
    fn the_clamp_only_rewrites_when_max_tokens_exceeds_the_remaining_context() {
        // No max_tokens: untouched.
        assert!(clamp_body_max_tokens(br#"{"model":"qwen4"}"#, 300_000, 100).is_none());
        // Within the remaining context: untouched.
        let fits = br#"{"model":"qwen4","max_tokens":4096}"#;
        assert!(clamp_body_max_tokens(fits, 300_000, 100).is_none());
        // Past the remaining context: clamped to cap - estimate.
        let over = br#"{"model":"qwen4","max_tokens":300000}"#;
        let clamped = clamp_body_max_tokens(over, 300_000, 299_000).expect("clamped");
        let value: Value = serde_json::from_slice(&clamped).expect("valid JSON");
        assert_eq!(value["max_tokens"], json!(1000));
        assert_eq!(value["model"], json!("qwen4"));
        // The estimate exactly at the cap leaves one token, never zero.
        let edge = br#"{"model":"qwen4","max_tokens":5}"#;
        let clamped = clamp_body_max_tokens(edge, 300_000, 300_000).expect("clamped");
        let value: Value = serde_json::from_slice(&clamped).expect("valid JSON");
        assert_eq!(value["max_tokens"], json!(1));
        // Unparseable or non-integer max_tokens: untouched, never a panic.
        assert!(clamp_body_max_tokens(b"not json", 300_000, 0).is_none());
        assert!(clamp_body_max_tokens(br#"{"max_tokens":"big"}"#, 300_000, 0).is_none());
    }

    /// S6: the clamp decision reads from the request's one parse — the
    /// parsed-value entry point (the serve request path) and the byte
    /// entry point (the chat client) must agree on every case: same
    /// None/Some decision, same rewritten bytes, and the parsed value
    /// updated in place with the clamped value.
    #[test]
    fn the_clamp_decision_reads_the_parsed_value_and_matches_the_byte_entry_point() {
        // Every case the byte entry point's contract names, plus the edges:
        // no max_tokens, fits, exactly at the remaining context, over, the
        // estimate at the cap, a non-integer value, a non-object root and a
        // key alongside other members.
        let cases: &[(&[u8], u64)] = &[
            (br#"{"model":"qwen4"}"#, 299_000),
            (br#"{"model":"qwen4","max_tokens":512}"#, 299_000),
            (br#"{"model":"qwen4","max_tokens":1000}"#, 299_000),
            (br#"{"model":"qwen4","max_tokens":1001}"#, 299_000),
            (br#"{"model":"qwen4","max_tokens":300000}"#, 299_000),
            (br#"{"model":"qwen4","max_tokens":5}"#, 300_000),
            (br#"{"max_tokens":"big"}"#, 299_000),
            (br#"[1,2,3]"#, 299_000),
            (
                br#"{"model":"qwen4","max_tokens":299000,"extra":1}"#,
                299_000,
            ),
        ];
        let mut clamped_cases = 0;
        for (body, estimate) in cases {
            // The byte entry point: parse, then clamp.
            let by_bytes = clamp_body_max_tokens(body, 300_000, *estimate);
            // The parsed entry point: the serve path's one parse.
            let mut value: Value = serde_json::from_slice(body).expect("every case parses");
            let by_value = clamp_body_max_tokens_value(&mut value, 300_000, *estimate);
            assert_eq!(
                by_bytes.is_some(),
                by_value.is_some(),
                "the clamp decision agrees for {body:?}"
            );
            if let Some(clamped) = &by_bytes {
                clamped_cases += 1;
                assert_eq!(
                    Some(clamped.clone()),
                    by_value,
                    "the rewritten bytes agree for {body:?}"
                );
                // The parsed value carries the clamped value in place.
                let clamped_value: Value =
                    serde_json::from_slice(clamped).expect("the rewrite is valid JSON");
                assert_eq!(
                    value["max_tokens"], clamped_value["max_tokens"],
                    "the parsed value holds the clamped max_tokens"
                );
            }
        }
        assert!(clamped_cases >= 3, "the cases exercise the rewrite path");
        // An unparseable body never reaches the parsed entry point: the
        // caller skips the clamp when the model is unknown (the byte entry
        // point still answers None for it).
        assert!(clamp_body_max_tokens(b"not json", 300_000, 0).is_none());
    }
}

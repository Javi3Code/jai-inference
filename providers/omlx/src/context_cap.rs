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
/// (cap minus the prompt estimate), never below 1. `None` when the body is
/// not parseable JSON, carries no integer `max_tokens`, or the requested
/// value already fits — the caller then forwards the body untouched.
/// `Some(rewritten)` only when the clamp actually changes the value; the
/// rewrite re-serializes the body (key order may change), so it is reserved
/// for capped models only.
pub fn clamp_body_max_tokens(body: &[u8], cap: u64, estimate: u64) -> Option<Vec<u8>> {
    let mut value: Value = serde_json::from_slice(body).ok()?;
    let requested = value.get("max_tokens")?.as_u64()?;
    let remaining = cap.saturating_sub(estimate).max(1);
    if requested <= remaining {
        return None;
    }
    let object = value.as_object_mut()?;
    object.insert("max_tokens".to_string(), json!(remaining));
    serde_json::to_vec(&value).ok()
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
}

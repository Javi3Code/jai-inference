//! Model discovery against the upstream models endpoint (configurable).

use serde_json::{json, Value};

use crate::config::Config;
use crate::context_cap;
use crate::http::{self, Request};

pub fn fetch(config: &Config) -> Result<Vec<Value>, String> {
    let path = config.endpoint.joined(&config.paths.models);
    let request = Request {
        method: "GET",
        path: &path,
        api_key: config.api_key.as_deref(),
        body: None,
        content_type: None,
    };
    let body = http::request_body(&config.endpoint, &request)?;
    let value: Value = serde_json::from_slice(&body).map_err(|err| {
        format!(
            "invalid JSON from {}{path}: {err}",
            config.endpoint.authority()
        )
    })?;
    Ok(value
        .get("data")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default())
}

pub fn first_id(config: &Config) -> Result<String, String> {
    let models = fetch(config)?;
    models
        .iter()
        .find_map(|model| model.get("id").and_then(Value::as_str))
        .map(|id| id.to_string())
        .ok_or_else(|| "upstream reported no models; pass --model to choose one".to_string())
}

fn field(model: &Value, key: &str) -> String {
    match model.get(key) {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        Some(Value::Bool(flag)) => flag.to_string(),
        _ => String::new(),
    }
}

/// The effective context window for one model entry: the server's
/// `max_model_len`, capped when the model is capped. A capped model with no
/// reported length shows the cap itself.
fn effective_context(model: &Value) -> String {
    let server = field(model, "max_model_len");
    match context_cap::cap_for(&field(model, "id")) {
        Some(cap) => match server.parse::<u64>() {
            Ok(len) => cap.min(len).to_string(),
            Err(_) => cap.to_string(),
        },
        None => server,
    }
}

/// Annotate each capped model object with its `context_cap`, so JSON clients
/// see the cap the proxy and the chat client enforce. Non-object entries and
/// uncapped models pass through untouched.
pub fn annotate(models: Vec<Value>) -> Vec<Value> {
    models
        .into_iter()
        .map(|mut model| {
            if let (Some(cap), Some(object)) = (
                model
                    .get("id")
                    .and_then(Value::as_str)
                    .and_then(context_cap::cap_for),
                model.as_object_mut(),
            ) {
                object.insert("context_cap".to_string(), json!(cap));
            }
            model
        })
        .collect()
}

/// Render models as an aligned table: id, type, context window. Capped
/// models show their effective (capped) context, and a note names the cap.
pub fn table(models: &[Value]) -> String {
    let rows: Vec<(String, String, String)> = models
        .iter()
        .map(|model| {
            (
                field(model, "id"),
                field(model, "model_type"),
                effective_context(model),
            )
        })
        .collect();

    let mut id_width = "ID".len();
    let mut type_width = "TYPE".len();
    let mut context_width = "CONTEXT".len();
    for (id, kind, context) in &rows {
        id_width = id_width.max(id.chars().count());
        type_width = type_width.max(kind.chars().count());
        context_width = context_width.max(context.chars().count());
    }

    let mut out = String::new();
    out.push_str(&format!(
        "{:<id_width$}  {:<type_width$}  {:>context_width$}\n",
        "ID",
        "TYPE",
        "CONTEXT",
        id_width = id_width,
        type_width = type_width,
        context_width = context_width
    ));
    for (id, kind, context) in &rows {
        out.push_str(&format!(
            "{:<id_width$}  {:<type_width$}  {:>context_width$}\n",
            id,
            kind,
            context,
            id_width = id_width,
            type_width = type_width,
            context_width = context_width
        ));
    }
    if models
        .iter()
        .any(|model| context_cap::cap_for(&field(model, "id")).is_some())
    {
        out.push_str(&format!(
            "note: context capped at {} tokens for models matching \"{}\" (omlx-client)\n",
            context_cap::QWEN4_CONTEXT_CAP,
            context_cap::CAPPED_MODEL_MARKER
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn renders_header_and_rows() {
        let models = vec![
            json!({"id": "fake-small", "model_type": "llm", "max_model_len": 8192}),
            json!({"id": "a-very-long-model-id", "model_type": "vlm", "max_model_len": 262144}),
        ];
        let rendered = table(&models);
        let lines: Vec<&str> = rendered.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].starts_with("ID"));
        assert!(lines[1].contains("fake-small"));
        assert!(lines[1].contains("8192"));
        assert!(lines[2].contains("a-very-long-model-id"));
    }

    #[test]
    fn tolerates_missing_fields() {
        let rendered = table(&[json!({"id": "minimal"})]);
        assert!(rendered.contains("minimal"));
    }

    #[test]
    fn the_table_caps_qwen4_context_and_notes_the_cap() {
        let models = vec![
            json!({"id": "qwen4", "model_type": "vlm", "max_model_len": 1048576}),
            json!({"id": "fake-small", "model_type": "llm", "max_model_len": 8192}),
        ];
        let rendered = table(&models);
        let lines: Vec<&str> = rendered.lines().collect();
        // The qwen4 row reports the effective (capped) context, not the
        // server's 1M, and the note names the cap.
        let qwen_row = lines
            .iter()
            .find(|line| line.starts_with("qwen4"))
            .expect("the qwen4 row");
        assert!(qwen_row.contains("300000"), "{qwen_row}");
        assert!(!qwen_row.contains("1048576"), "{qwen_row}");
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("note:") && line.contains("capped at 300000")),
            "the note names the cap: {rendered}"
        );
        // The non-qwen4 row keeps the server's own value.
        let small_row = lines
            .iter()
            .find(|line| line.starts_with("fake-small"))
            .expect("the fake-small row");
        assert!(small_row.contains("8192"), "{small_row}");
    }

    #[test]
    fn the_table_has_no_note_without_a_capped_model() {
        let rendered = table(&[json!({"id": "fake-small", "max_model_len": 8192})]);
        assert!(!rendered.contains("note:"), "{rendered}");
    }

    #[test]
    fn annotate_adds_the_context_cap_only_to_capped_models() {
        let annotated = annotate(vec![
            json!({"id": "qwen4", "model_type": "vlm", "max_model_len": 1048576}),
            json!({"id": "fake-small", "model_type": "llm", "max_model_len": 8192}),
        ]);
        assert_eq!(annotated[0]["context_cap"], json!(300000));
        // The server's own value is kept, not replaced.
        assert_eq!(annotated[0]["max_model_len"], json!(1048576));
        assert!(annotated[1].get("context_cap").is_none());
        // Non-object entries pass through untouched.
        let mixed = annotate(vec![json!("not-an-object")]);
        assert_eq!(mixed[0], json!("not-an-object"));
    }
}

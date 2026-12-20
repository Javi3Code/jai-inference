//! Model discovery against the upstream models endpoint (configurable).

use serde_json::Value;

use crate::config::Config;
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

/// The context window for one model entry: the server's own `max_model_len`,
/// reported as-is. The proxy applies no model-specific context cap (ODD
/// jai-inference-audit-2026-12-20 S2); OMLX enforces its limit internally.
fn effective_context(model: &Value) -> String {
    field(model, "max_model_len")
}

/// Render models as an aligned table: id, type, context window. The context
/// column is the server's own `max_model_len` for every model.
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
}

//! `omlx models`: what the local server is currently offering, and with
//! `--status` the read-only residency and device status tokenmonitor reads.

use serde_json::{Map, Value};

use crate::catalog;
use crate::config;
use crate::stats;

const USAGE: &str = "\
usage: omlx-client models [flags]

flags:
    --status   read-only residency and device status (needs /models/status
               under the API prefix and /admin/api/device-info; OMLX 0.8+)
    --json     print JSON (for scripts); with --status one merged object
    -h, --help

Strictly read-only: load, unload and pin stay omlx's job.
";

pub fn run(args: &[String]) -> Result<(), String> {
    let mut as_json = false;
    let mut with_status = false;
    for arg in args {
        match arg.as_str() {
            "--json" => as_json = true,
            "--status" => with_status = true,
            "-h" | "--help" => {
                print!("{USAGE}");
                return Ok(());
            }
            other => {
                return Err(format!(
                    "unexpected argument {other:?} for `omlx-client models`\n{USAGE}"
                ));
            }
        }
    }

    let config = config::resolve()?;

    if with_status {
        return run_status(&config, as_json);
    }

    let models = catalog::fetch(&config)?;
    if as_json {
        // Capped models carry their `context_cap` so JSON clients see the cap
        // the proxy and the chat client enforce.
        let array = Value::Array(catalog::annotate(models));
        let text = serde_json::to_string_pretty(&array)
            .map_err(|err| format!("cannot serialize models: {err}"))?;
        println!("{text}");
        return Ok(());
    }

    if models.is_empty() {
        eprintln!("omlx-client: no models reported by {}", config.base_url);
    }
    print!("{}", catalog::table(&models));
    Ok(())
}

/// Fetch the two read-only status payloads and print the merged object (JSON)
/// or the human render. Reuses the stats admin-endpoint fetch, so an older
/// server (404) fails with the same "recent OMLX (0.8+) and admin key" hint.
fn run_status(config: &config::Config, as_json: bool) -> Result<(), String> {
    let status_path = config.endpoint.joined("/models/status");
    let models_status = stats::fetch(config, &status_path)?;
    let device_info = stats::fetch(config, "/admin/api/device-info")?;
    let payload = build_status_payload(&models_status, &device_info);

    if as_json {
        let text = serde_json::to_string_pretty(&payload)
            .map_err(|err| format!("cannot serialize models status: {err}"))?;
        println!("{text}");
        return Ok(());
    }
    print!("{}", render_status(&payload));
    Ok(())
}

/// The model-row keys S7 names; anything else the server sends per model is dropped.
const STATUS_MODEL_KEYS: [&str; 7] = [
    "id",
    "loaded",
    "is_loading",
    "pinned",
    "estimated_size",
    "resident_estimated_size",
    "actual_size",
];

/// Merge the two payloads into the one stable object tokenmonitor reads: the
/// device info passes through, the counters come from `/models/status`, and
/// each model row keeps exactly the S7 keys with the server's values.
fn build_status_payload(models_status: &Value, device_info: &Value) -> Value {
    let models = models_status
        .get("models")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .map(|row| {
                    let mut kept = Map::new();
                    for key in STATUS_MODEL_KEYS {
                        if let Some(value) = row.get(key) {
                            kept.insert(key.to_string(), value.clone());
                        }
                    }
                    Value::Object(kept)
                })
                .collect()
        })
        .unwrap_or_default();

    let mut payload = Map::new();
    payload.insert("device".to_string(), device_info.clone());
    for key in [
        "model_count",
        "loaded_count",
        "final_ceiling",
        "current_model_memory",
    ] {
        payload.insert(
            key.to_string(),
            models_status.get(key).cloned().unwrap_or(Value::Null),
        );
    }
    payload.insert("models".to_string(), Value::Array(models));
    Value::Object(payload)
}

/// One line per model (id, loaded/resident size, pinned, loading), then the
/// device line and the memory line. Missing fields render as `n/a`.
fn render_status(payload: &Value) -> String {
    let mut out = String::new();

    if let Some(models) = payload.get("models").and_then(Value::as_array) {
        for model in models {
            let id = model.get("id").and_then(Value::as_str).unwrap_or("n/a");
            let sizes = format!(
                "{} / {} resident",
                model
                    .get("actual_size")
                    .and_then(Value::as_f64)
                    .map(human_bytes)
                    .unwrap_or_else(|| "n/a".to_string()),
                model
                    .get("resident_estimated_size")
                    .and_then(Value::as_f64)
                    .map(human_bytes)
                    .unwrap_or_else(|| "n/a".to_string()),
            );
            let mut markers: Vec<&str> = Vec::new();
            if model.get("pinned").and_then(Value::as_bool) == Some(true) {
                markers.push("pinned");
            }
            if model.get("is_loading").and_then(Value::as_bool) == Some(true) {
                markers.push("loading");
            }
            let marker = if markers.is_empty() {
                String::new()
            } else {
                format!(" · {}", markers.join(" · "))
            };
            out.push_str(&format!("{id}  {sizes}{marker}\n"));
        }
    }

    let device = payload.get("device").cloned().unwrap_or(Value::Null);
    let mut chip_parts: Vec<&str> = Vec::new();
    for key in ["chip_name", "chip_variant"] {
        if let Some(part) = device.get(key).and_then(Value::as_str) {
            chip_parts.push(part);
        }
    }
    let chip = if chip_parts.is_empty() {
        "n/a".to_string()
    } else {
        chip_parts.join(" ")
    };
    let memory = device
        .get("memory_gb")
        .and_then(Value::as_f64)
        .map(|gb| format!("{gb:.0} GB"))
        .unwrap_or_else(|| "n/a".to_string());
    let cores = device
        .get("gpu_cores")
        .and_then(Value::as_f64)
        .map(|count| format!("{count:.0} GPU cores"))
        .unwrap_or_else(|| "n/a".to_string());
    out.push_str(&format!("{chip} · {memory} · {cores}\n"));

    let resident = payload
        .get("current_model_memory")
        .and_then(Value::as_f64)
        .map(human_bytes)
        .unwrap_or_else(|| "n/a".to_string());
    let ceiling = payload
        .get("final_ceiling")
        .and_then(Value::as_f64)
        .map(human_bytes)
        .unwrap_or_else(|| "n/a".to_string());
    out.push_str(&format!("resident {resident} of ceiling {ceiling}\n"));

    out
}

/// Format a byte count as a short human form, binary units like the rest of
/// the client (the stats table uses the same 1024^3 step).
fn human_bytes(bytes: f64) -> String {
    format!("{:.1} GB", bytes / (1024.0 * 1024.0 * 1024.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn selects_only_the_s7_model_keys_and_passes_the_rest_through() {
        let models_status: Value = serde_json::from_str(
            r#"{
            "model_count": 2,
            "loaded_count": 1,
            "final_ceiling": 130642149376,
            "current_model_memory": 79890890342,
            "models": [
                {"id": "loaded-one", "loaded": true, "is_loading": false, "pinned": true,
                 "estimated_size": 10, "resident_estimated_size": 11, "actual_size": 12,
                 "model_type": "llm", "max_model_len": 8192, "owned_by": "omlx",
                 "extra_key": "must be dropped"},
                {"id": "idle-one", "loaded": false}
            ]
        }"#,
        )
        .unwrap();
        let device = json!({"chip_name": "M5", "chip_variant": "Max",
                            "memory_gb": 128, "gpu_cores": 40});
        let payload = build_status_payload(&models_status, &device);

        assert_eq!(payload["device"], device);
        assert_eq!(payload["model_count"], json!(2));
        assert_eq!(payload["loaded_count"], json!(1));
        assert_eq!(payload["final_ceiling"].as_i64(), Some(130642149376));
        assert_eq!(payload["current_model_memory"].as_i64(), Some(79890890342));

        let s7 = [
            "id",
            "loaded",
            "is_loading",
            "pinned",
            "estimated_size",
            "resident_estimated_size",
            "actual_size",
        ];
        let models = payload["models"].as_array().unwrap();
        assert_eq!(models.len(), 2);
        for model in models {
            for key in model.as_object().unwrap().keys() {
                assert!(s7.contains(&key.as_str()), "unexpected key {key}");
            }
        }
        assert_eq!(models[0]["id"], json!("loaded-one"));
        assert_eq!(models[0]["pinned"], json!(true));
        assert_eq!(models[0]["actual_size"], json!(12));
        assert_eq!(models[1]["loaded"], json!(false));
    }

    #[test]
    fn renders_the_shape_tokenmonitor_expects() {
        let models_status: Value = serde_json::from_str(
            r#"{
            "model_count": 2,
            "loaded_count": 1,
            "final_ceiling": 130642149376,
            "current_model_memory": 79890890342,
            "models": [
                {"id": "fake-small", "loaded": true, "is_loading": false, "pinned": true,
                 "actual_size": 2147483648, "resident_estimated_size": 2204913664},
                {"id": "fake-vision", "loaded": false}
            ]
        }"#,
        )
        .unwrap();
        let device = json!({"chip_name": "M5", "chip_variant": "Max",
                            "memory_gb": 128, "gpu_cores": 40});
        let rendered = render_status(&build_status_payload(&models_status, &device));

        assert!(
            rendered.contains("fake-small  2.0 GB / 2.1 GB resident · pinned"),
            "{}",
            rendered
        );
        assert!(rendered.contains("fake-vision"), "{}", rendered);
        assert!(
            rendered.contains("M5 Max · 128 GB · 40 GPU cores"),
            "{}",
            rendered
        );
        assert!(
            rendered.contains("resident 74.4 GB of ceiling 121.7 GB"),
            "{}",
            rendered
        );
    }

    #[test]
    fn renders_missing_fields_as_na_without_crashing() {
        let payload = build_status_payload(
            &json!({"models": [{"id": "bare", "loaded": true}]}),
            &json!({}),
        );
        let rendered = render_status(&payload);
        assert!(rendered.contains("bare"), "{}", rendered);
        assert!(rendered.contains("n/a / n/a resident"), "{}", rendered);
        assert!(rendered.contains("n/a · n/a · n/a"), "{}", rendered);
        assert!(
            rendered.contains("resident n/a of ceiling n/a"),
            "{}",
            rendered
        );
    }

    #[test]
    fn formats_bytes_readably() {
        assert_eq!(human_bytes(2147483648.0), "2.0 GB");
        assert_eq!(human_bytes(79890890342.0), "74.4 GB");
        assert_eq!(human_bytes(0.0), "0.0 GB");
    }
}

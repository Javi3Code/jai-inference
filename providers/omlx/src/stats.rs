//! `omlx-client stats`: the server's own counters, from `/admin/api/stats`.
//!
//! The OMLX CLI does not surface these, and they are the cheapest way to answer
//! "is this setup actually working, and how fast".

use std::io::Write;

use serde_json::Value;

use crate::config;
use crate::http::{self, Request};

/// Admin endpoints live at the server root, not under the API path prefix.
const ADMIN_STATS_PATH: &str = "/admin/api/stats";
const ADMIN_USAGE_PATH: &str = "/admin/api/usage";

const USAGE: &str = "\
usage: omlx-client stats [flags]

flags:
        --json     print the raw upstream JSON
        --usage           include the time-windowed usage summary
        --range <RANGE>   usage window: today, yesterday, 7d, 30d, 90d, month
                          (implies --usage; the server rejects anything else)
        --model <ID>      restrict the usage summary to one model
    -h, --help

Reads /admin/api/stats (and /admin/api/usage with --usage) from the server.
";

/// The server validates this list; asking for anything else returns 422.
const RANGES: [&str; 6] = ["today", "yesterday", "7d", "30d", "90d", "month"];

pub fn run(args: &[String]) -> Result<(), String> {
    let mut as_json = false;
    let mut with_usage = false;
    let mut range: Option<String> = None;
    let mut model: Option<String> = None;

    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--json" => as_json = true,
            "--usage" => with_usage = true,
            "--range" => {
                index += 1;
                let value = args
                    .get(index)
                    .map(|value| value.trim().to_string())
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| "--range needs a value".to_string())?;
                if !RANGES.contains(&value.as_str()) {
                    return Err(format!(
                        "--range {value:?} is not a window the server accepts\n  valid: {}",
                        RANGES.join(", ")
                    ));
                }
                range = Some(value);
                with_usage = true;
            }
            "--model" => {
                index += 1;
                model = Some(
                    args.get(index)
                        .map(|value| value.trim().to_string())
                        .filter(|value| !value.is_empty())
                        .ok_or_else(|| "--model needs a value".to_string())?,
                );
                with_usage = true;
            }
            "-h" | "--help" => {
                print!("{USAGE}");
                return Ok(());
            }
            other => {
                return Err(format!(
                    "unexpected argument {other:?} for `omlx-client stats`\n{USAGE}"
                ))
            }
        }
        index += 1;
    }

    let config = config::resolve()?;
    let stats = fetch(&config, ADMIN_STATS_PATH)?;
    let usage_path = usage_query(with_usage, range.as_deref(), model.as_deref());
    let usage = if with_usage {
        Some(fetch(&config, &usage_path)?)
    } else {
        None
    };

    if as_json {
        let mut payload = serde_json::Map::new();
        payload.insert("stats".to_string(), stats);
        if let Some(usage) = usage {
            payload.insert("usage".to_string(), usage);
        }
        println!("{}", Value::Object(payload));
        return Ok(());
    }

    render(&stats, usage.as_ref());
    Ok(())
}

/// Build the usage path with include_details=true when usage is requested.
/// The server returns detail fields (prompt_tokens, completion_tokens, etc.) inside the same JSON.
fn usage_query(with_usage: bool, range: Option<&str>, model: Option<&str>) -> String {
    if !with_usage {
        return ADMIN_USAGE_PATH.to_string();
    }
    let mut query: Vec<String> = vec!["include_details=true".to_string()];
    if let Some(range) = range {
        query.push(format!("range={range}"));
    }
    if let Some(model) = model {
        query.push(format!("model={model}"));
    }
    format!("{ADMIN_USAGE_PATH}?{}", query.join("&"))
}

/// Fetch one path from the server as JSON. Reused by `models --status` for
/// `/models/status` and `/admin/api/device-info`: any failure keeps the
/// admin-endpoint hint, so an older server reads the same everywhere.
pub(crate) fn fetch(config: &config::Config, path: &str) -> Result<Value, String> {
    let request = Request {
        method: "GET",
        path,
        api_key: config.api_key.as_deref(),
        body: None,
        content_type: None,
    };
    match http::request_body(&config.endpoint, &request) {
        Ok(body) => serde_json::from_slice(&body)
            .map_err(|err| format!("invalid JSON from {path}: {err}")),
        Err(err) => Err(format!(
            "{err}\n  hint: {path} is an admin endpoint; it needs a recent OMLX (0.8+) and a key with admin rights"
        )),
    }
}

fn number(stats: &Value, pointer: &str) -> Option<f64> {
    stats.pointer(pointer).and_then(Value::as_f64)
}

/// Print the human-readable stats report to stdout: request and token counters,
/// cache hit rate, uptime, and then the usage window when `usage` is given.
/// Fields the server omits print as `n/a`.
fn render(stats: &Value, usage: Option<&Value>) {
    let stdout = std::io::stdout();
    let mut out = stdout.lock();

    let rows: [(&str, Option<f64>, bool); 5] = [
        ("requests", number(stats, "/total_requests"), true),
        ("prompt tokens", number(stats, "/total_prompt_tokens"), true),
        (
            "output tokens",
            number(stats, "/total_completion_tokens"),
            true,
        ),
        ("cached tokens", number(stats, "/total_cached_tokens"), true),
        ("generation", number(stats, "/avg_generation_tps"), false),
    ];

    let mut width = 0;
    for (label, _, _) in rows.iter() {
        width = width.max(label.chars().count());
    }

    for (label, value, integral) in rows.iter() {
        let rendered = match value {
            Some(value) if *integral => format!("{value:.0}"),
            Some(value) => format!("{value:.1} tok/s"),
            None => "n/a".to_string(),
        };
        let _ = writeln!(out, "{label:<width$}  {rendered}", width = width);
    }

    if let Some(efficiency) = number(stats, "/cache_efficiency") {
        let _ = writeln!(
            out,
            "{:<width$}  {efficiency:.1}%",
            "cache hit rate",
            width = width
        );
    }
    if let Some(uptime) = number(stats, "/uptime_seconds") {
        let _ = writeln!(
            out,
            "{:<width$}  {}",
            "uptime",
            human_duration(uptime),
            width = width
        );
    }

    if let Some(usage) = usage {
        let window = usage
            .get("range")
            .and_then(Value::as_str)
            .unwrap_or("server default");
        let filtered = usage
            .get("model")
            .and_then(Value::as_str)
            .map(|model| format!(" · model {model}"))
            .unwrap_or_default();
        let requests = number(usage, "/totals/requests").unwrap_or(0.0);
        let prompt = number(usage, "/totals/prompt_tokens").unwrap_or(0.0);
        let completion = number(usage, "/totals/completion_tokens").unwrap_or(0.0);
        let _ = writeln!(out);
        let _ = writeln!(out, "usage ({window}){filtered}");
        let _ = writeln!(out, "  requests  {requests:.0}");
        let _ = writeln!(out, "  prompt    {prompt:.0}");
        let _ = writeln!(out, "  output    {completion:.0}");
        if let Some(cached) = number(usage, "/totals/cached_tokens") {
            let hit = if prompt > 0.0 {
                cached / prompt * 100.0
            } else {
                0.0
            };
            let _ = writeln!(out, "  cached    {cached:.0} ({hit:.0}%)");
        }
        if let Some(dropped) = number(usage, "/dropped_requests") {
            if dropped > 0.0 {
                let _ = writeln!(out, "  dropped   {dropped:.0}");
            }
        }
    }
    let _ = out.flush();
}

/// Format a duration in seconds as a short human form, e.g. `45s`, `2m`, or
/// `3h 11m`; negative input is treated as zero.
fn human_duration(seconds: f64) -> String {
    let total = seconds.max(0.0) as u64;
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    if hours > 0 {
        format!("{hours}h {minutes}m")
    } else if minutes > 0 {
        format!("{minutes}m")
    } else {
        format!("{total}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn builds_the_usage_query_from_what_was_asked() {
        // no usage requested: plain path, no query params
        assert_eq!(usage_query(false, None, None), "/admin/api/usage");
        // usage requested, no range/model: include_details only
        assert_eq!(
            usage_query(true, None, None),
            "/admin/api/usage?include_details=true"
        );
        // --range only → include_details=true
        assert_eq!(
            usage_query(true, Some("7d"), None),
            "/admin/api/usage?include_details=true&range=7d"
        );
        // range + model → include_details=true
        assert_eq!(
            usage_query(true, Some("month"), Some("m-1")),
            "/admin/api/usage?include_details=true&range=month&model=m-1"
        );
        // model only → include_details=true
        assert_eq!(
            usage_query(true, None, Some("m-1")),
            "/admin/api/usage?include_details=true&model=m-1"
        );
    }

    #[test]
    fn formats_durations_readably() {
        assert_eq!(human_duration(45.0), "45s");
        assert_eq!(human_duration(125.0), "2m");
        assert_eq!(human_duration(11495.0), "3h 11m");
    }

    #[test]
    fn reads_numbers_from_the_servers_shape() {
        let stats =
            json!({"total_requests": 83, "avg_generation_tps": 164.5, "cache_efficiency": 97.6});
        assert_eq!(number(&stats, "/total_requests"), Some(83.0));
        assert_eq!(number(&stats, "/avg_generation_tps"), Some(164.5));
        assert_eq!(number(&stats, "/missing"), None);
    }
}

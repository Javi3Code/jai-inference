//! `omlx-client doctor`: the procedure an agent (or a human) runs to find out
//! whether this is wired correctly, and what to do when it is not.
//!
//! Every check prints `ok`, `warn` or `FAIL` plus the next action, so the output
//! is usable as a handoff. `--json` gives the same as data.

use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use serde_json::{json, Value};

use crate::catalog;
use crate::config::{self, Config};
use crate::e2e;
use crate::http::{self, Request};
use crate::tools;

/// What `ai_suite` documents for this host. `omlx serve --port/--model-dir` is
/// not ephemeral: `save_cli_overrides()` writes both into `settings.json`, so a
/// one-off test server leaves these values drifted (odd/tasks/omlx-e2e-harness.md,
/// L5.3).
const DOCUMENTED_PORT: u64 = 8000;
const DOCUMENTED_GUARD_TIER: &str = "balanced";
const DOCUMENTED_MODEL_DIRS: &str = "under ~/.omlx/models or an HF cache";

const USAGE: &str = "\
usage: omlx-client doctor [--json]

checks, in order:
    1. configuration resolves (which layer won)
    2. an api key is available
    3. exactly one omlx-server process, named by pid
    4. server.port is 8000 in ~/.omlx/settings.json
    5. every model.model_dirs entry is under ~/.omlx/models or an HF cache
    6. memory.memory_guard_tier is balanced
    7. the server answers and reports models
    8. the default model exists on the server
    9. a reranker model is listed (report only, never loaded)
   10. the endpoint names answer
   11. the serve proxy answers (only when the config names a serve port)
   12. Pi's models.json (when present) matches what the server serves

checks 3-6 read the settings file and the process table only: doctor never
starts, stops or reloads a server, and never prints a secret value.

flags:
        --json   machine-readable result
    -h, --help

Exit code: 0 when nothing FAILed, 1 otherwise. Warnings do not fail the run.
";

struct Check {
    name: String,
    status: &'static str,
    detail: String,
    next: Option<String>,
}

impl Check {
    fn ok(name: impl Into<String>, detail: impl Into<String>) -> Self {
        Check {
            name: name.into(),
            status: "ok",
            detail: detail.into(),
            next: None,
        }
    }
    fn warn(name: impl Into<String>, detail: impl Into<String>, next: impl Into<String>) -> Self {
        Check {
            name: name.into(),
            status: "warn",
            detail: detail.into(),
            next: Some(next.into()),
        }
    }
    fn failed(name: impl Into<String>, detail: impl Into<String>, next: impl Into<String>) -> Self {
        Check {
            name: name.into(),
            status: "FAIL",
            detail: detail.into(),
            next: Some(next.into()),
        }
    }
}

pub fn run(args: &[String]) -> Result<(), String> {
    let mut as_json = false;
    for arg in args {
        match arg.as_str() {
            "--json" => as_json = true,
            "-h" | "--help" => {
                print!("{USAGE}");
                return Ok(());
            }
            other => {
                return Err(format!(
                    "unexpected argument {other:?} for `omlx-client doctor`\n{USAGE}"
                ))
            }
        }
    }

    let checks = diagnose();
    let failed = checks.iter().any(|check| check.status == "FAIL");

    if as_json {
        let payload = json!({
            "ok": !failed,
            "checks": checks.iter().map(|check| json!({
                "name": check.name,
                "status": check.status,
                "detail": check.detail,
                "next": check.next,
            })).collect::<Vec<_>>(),
        });
        println!("{payload}");
    } else {
        for check in &checks {
            println!("{:<5} {:<14} {}", check.status, check.name, check.detail);
            if let Some(next) = &check.next {
                println!("      {:<14} next: {next}", "");
            }
        }
        println!();
        if failed {
            println!("doctor: something is broken; fix the FAIL lines above.");
        } else {
            println!("doctor: everything checks out.");
        }
    }

    if failed {
        return Err("problems found (see the FAIL lines above)".to_string());
    }
    Ok(())
}

fn diagnose() -> Vec<Check> {
    let mut checks = Vec::new();

    let config = match config::resolve() {
        Ok(config) => config,
        Err(err) => {
            checks.push(Check::failed(
                "config",
                err.lines()
                    .next()
                    .unwrap_or("configuration did not resolve")
                    .to_string(),
                "bash bash/init-config.sh   (or export OMLX_BASE_URL/OMLX_API_KEY)",
            ));
            return checks;
        }
    };

    checks.push(Check::ok(
        "config",
        format!(
            "{}  [from {}]",
            config.base_url,
            config
                .config_file
                .as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "environment".to_string())
        ),
    ));

    match config.api_key.as_ref() {
        Some(_) => checks.push(Check::ok(
            "api key",
            format!("present [from {}]", config.api_key_source),
        )),
        None => checks.push(Check::failed(
            "api key",
            "none available".to_string(),
            "set api_key_from in the config, or export OMLX_API_KEY",
        )),
    }

    // Config integrity comes before the server probe: a drifting settings file
    // is one of the reasons the server stops answering, and these checks are
    // read-only and independent of it.
    checks.push(process_check());
    checks.extend(settings_checks());

    let models = match catalog::fetch(&config) {
        Ok(models) => {
            checks.push(Check::ok(
                "server",
                format!("{} model(s) reported", models.len()),
            ));
            models
        }
        Err(err) => {
            checks.push(Check::failed(
                "server",
                err,
                "start OMLX (omlx start) or fix base_url in the config",
            ));
            return checks;
        }
    };

    let served: Vec<String> = models
        .iter()
        .filter_map(|model| {
            model
                .get("id")
                .and_then(Value::as_str)
                .map(|id| id.to_string())
        })
        .collect();

    match &config.model {
        Some(model) if served.contains(model) => {
            checks.push(Check::ok("model", format!("{model} is served")))
        }
        Some(model) => checks.push(Check::warn(
            "model",
            format!("{model} is configured but not served"),
            format!("pick one of: {}", served.join(", ")),
        )),
        None if served.is_empty() => checks.push(Check::warn(
            "model",
            "no default configured and none served",
            "load a model in OMLX",
        )),
        None => checks.push(Check::ok(
            "model",
            format!("no default; chat will use {}", served[0]),
        )),
    }

    // The rerank capability line (omlx-proxy-rerank T2): report only, from
    // the same pick the e2e rerank probe uses. Nothing here loads a model.
    checks.push(rerank_check(&models));

    checks.push(endpoint_check(&config, &config.paths.models, "models"));
    checks.push(endpoint_check(&config, &config.paths.chat, "chat"));

    // The proxy check only runs when the config names a serve port: with no
    // `serve` section there is nothing to probe and nothing to report.
    if let Some(check) = serve_check(&config) {
        checks.push(check);
    }

    checks.push(pi_check(&served));
    checks
}

/// The rerank capability line (omlx-proxy-rerank T2): whether the server
/// lists a reranker model, from the very pick the e2e rerank probe uses
/// (`e2e::rerank_model_from_list`), so doctor and the harness never
/// disagree. Report only: a missing reranker is a warning, never a failure,
/// and nothing here loads or unloads a model to find out whether it works.
fn rerank_check(models: &[Value]) -> Check {
    match e2e::rerank_model_from_list(models) {
        Some(model) => Check::ok("rerank", format!("{model} is listed")),
        None => Check::warn(
            "rerank",
            "no reranker model listed".to_string(),
            "load a reranker in OMLX if you need rerank; the e2e rerank probe skips without one",
        ),
    }
}

/// Probe the rate-limited proxy when the config file configures one. Only an
/// explicit `"serve": {"port": ...}` triggers the check; the default port is
/// not probed (nothing says a proxy should be running).
fn serve_check(config: &Config) -> Option<Check> {
    let port = config_file_serve_port(config)?;
    let endpoint = match config::parse_base_url(&format!("http://127.0.0.1:{port}")) {
        Ok(endpoint) => endpoint,
        Err(_) => return None,
    };
    let request = Request {
        method: "GET",
        path: "/healthz",
        api_key: None,
        body: None,
        content_type: None,
    };
    // Loopback refused connections fail in milliseconds; no short timeout is
    // needed for the dead case.
    Some(match http::open(&endpoint, &request) {
        Ok(connection) if connection.head.status == 200 => Check::ok(
            "serve",
            format!("proxy answers on 127.0.0.1:{port}/healthz"),
        ),
        Ok(connection) => Check::warn(
            "serve",
            format!(
                "proxy on 127.0.0.1:{port} answered HTTP {}",
                connection.head.status
            ),
            "check what else listens on that port",
        ),
        Err(_) => Check::warn(
            "serve",
            format!("proxy not answering on 127.0.0.1:{port}"),
            "omlx-client serve   (or remove serve.port from the config)",
        ),
    })
}

/// The serve port only as explicitly configured in the config file — `None`
/// when the file has no `serve` section, so the default port is never probed.
fn config_file_serve_port(config: &Config) -> Option<u16> {
    let path = config.config_file.as_ref()?;
    let text = fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    let port = value.pointer("/serve/port")?.as_u64()?;
    if (1..=65535).contains(&port) {
        Some(port as u16)
    } else {
        None
    }
}

/// A HEAD-ish probe: a 404 means the name is wrong, anything else means the
/// route exists (auth or method errors included).
fn endpoint_check(config: &Config, suffix: &str, label: &str) -> Check {
    let path = config.endpoint.joined(suffix);
    let request = Request {
        method: "GET",
        path: &path,
        api_key: config.api_key.as_deref(),
        body: None,
        content_type: None,
    };
    match http::open(&config.endpoint, &request) {
        Ok(connection) if connection.head.status == 404 => Check::failed(
            "paths",
            format!("{path} is not there"),
            format!("fix paths.{label} in the config"),
        ),
        // 405 means the route exists and only the method is wrong: probing a
        // generate endpoint with GET must not look like a missing endpoint.
        Ok(connection) if connection.head.status == 405 => {
            Check::ok("paths", format!("{path} answers (405: POST only)"))
        }
        Ok(_) => Check::ok("paths", format!("{path} answers")),
        Err(err) => Check::warn(
            "paths",
            format!("could not probe {path}: {err}"),
            "check the server by hand",
        ),
    }
}

fn pi_models_path() -> Option<PathBuf> {
    let home = std::env::var("HOME").ok()?;
    let path = PathBuf::from(home)
        .join(".gentle-shell")
        .join("agent")
        .join("models.json");
    if path.is_file() {
        Some(path)
    } else {
        None
    }
}

fn pi_check(served: &[String]) -> Check {
    let Some(path) = pi_models_path() else {
        return Check::ok("pi", "no Pi models.json on this machine; nothing to wire");
    };
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) => {
            return Check::warn(
                "pi",
                format!("cannot read {}: {err}", path.display()),
                "check permissions",
            )
        }
    };
    let value: Value = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(err) => {
            return Check::warn(
                "pi",
                format!("{} is not valid JSON: {err}", path.display()),
                "fix or restore the file",
            )
        }
    };

    let configured: Vec<String> = value
        .pointer("/providers/omlx/models")
        .and_then(Value::as_array)
        .map(|models| {
            models
                .iter()
                .filter_map(|model| {
                    model
                        .get("id")
                        .and_then(Value::as_str)
                        .map(|id| id.to_string())
                })
                .collect()
        })
        .unwrap_or_default();

    if configured.is_empty() {
        return Check::warn(
            "pi",
            "the omlx provider has no models",
            "omlx-sync   (or: bash integrations/pi/sync-models.sh)",
        );
    }

    let stale: Vec<&String> = configured
        .iter()
        .filter(|id| !served.contains(id))
        .collect();
    if stale.is_empty() {
        Check::ok("pi", format!("{} model(s) in sync", configured.len()))
    } else {
        Check::warn(
            "pi",
            format!(
                "{} model(s) listed but not served: {}",
                stale.len(),
                stale
                    .iter()
                    .map(|id| id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            "omlx-sync",
        )
    }
}

// ------------------------------------------------------ config integrity ---
//
// Everything below is read-only: the settings file is parsed and the process
// table is listed. Nothing starts, stops, reloads or writes anything, and only
// the keys under check are ever rendered, so no secret reaches the output.

/// Every `omlx-server` process on the host, one pid per non-empty pgrep line.
/// pgrep exits 1 with no match, which is an empty list, not an error. The
/// tool resolves through `PATH` first, then `/usr/bin/pgrep`; when neither
/// exists the error names what to fix instead of returning an empty list
/// that would read as "no server".
fn server_pids() -> Result<Vec<String>, String> {
    let pgrep = tools::resolve("pgrep", "/usr/bin/pgrep")
        .ok_or_else(|| "pgrep not found on PATH nor at /usr/bin/pgrep".to_string())?;
    Command::new(pgrep)
        .args(["-f", "omlx-server"])
        .output()
        .map(|output| {
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_string)
                .collect()
        })
        .map_err(|err| format!("cannot run pgrep: {err}"))
}

fn process_check() -> Check {
    match server_pids() {
        Ok(pids) => process_check_of(&pids),
        Err(what) => Check::failed(
            "processes",
            format!("{what}: the process table cannot be listed"),
            "restore pgrep on PATH (macOS ships it at /usr/bin/pgrep) or add its directory to PATH",
        ),
    }
}

fn process_check_of(pids: &[String]) -> Check {
    let named = pids
        .iter()
        .map(|pid| format!("pid {pid}"))
        .collect::<Vec<_>>()
        .join(", ");
    match pids.len() {
        1 => Check::ok("processes", format!("one omlx-server process: {named}")),
        // Nothing running is the `e2e` exit-2 story, not broken config.
        0 => Check::warn(
            "processes",
            "no omlx-server process found".to_string(),
            "nothing to do unless you need the local server; then: omlx start",
        ),
        count => Check::failed(
            "processes",
            format!("{count} omlx-server processes: {named}"),
            "stop every extra server so exactly one runs; a second server splits unified memory",
        ),
    }
}

/// The settings-file checks. A missing or unreadable settings file is a single
/// warning: there is nothing to compare, and doctor must not create the file.
fn settings_checks() -> Vec<Check> {
    let path = config::settings_path();
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) => {
            return vec![Check::warn(
                "settings",
                format!("cannot read {}: {err}", path.display()),
                "run the server once (it writes settings.json) or set OMLX_SETTINGS_PATH",
            )]
        }
    };
    let settings: Value = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(err) => {
            return vec![Check::warn(
                "settings",
                format!("{} is not valid JSON: {err}", path.display()),
                "fix or restore the file",
            )]
        }
    };
    vec![
        port_check(&settings),
        model_dirs_check(&settings),
        guard_tier_check(&settings),
    ]
}

fn port_check(settings: &Value) -> Check {
    match settings.pointer("/server/port").and_then(Value::as_u64) {
        Some(port) if port == DOCUMENTED_PORT => Check::ok("port", format!("server.port: {port}")),
        Some(port) => Check::failed(
            "port",
            format!("server.port: {port} (documented: {DOCUMENTED_PORT})"),
            "set server.port back to 8000 and stop passing --port to omlx serve (it persists the flag)",
        ),
        None => Check::warn(
            "port",
            format!("server.port: not set (documented: {DOCUMENTED_PORT})"),
            "add \"port\": 8000 under \"server\" in ~/.omlx/settings.json",
        ),
    }
}

/// `model.model_dirs` entries, falling back to the deprecated single
/// `model.model_dir` the same way the server's own loader does.
fn configured_model_dirs(settings: &Value) -> Vec<String> {
    let from_list = settings
        .pointer("/model/model_dirs")
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(Value::as_str)
                .map(|entry| entry.trim().to_string())
                .filter(|entry| !entry.is_empty())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if !from_list.is_empty() {
        return from_list;
    }
    settings
        .pointer("/model/model_dir")
        .and_then(Value::as_str)
        .map(|entry| entry.trim().to_string())
        .filter(|entry| !entry.is_empty())
        .into_iter()
        .collect()
}

fn model_dirs_check(settings: &Value) -> Check {
    let entries = configured_model_dirs(settings);
    if entries.is_empty() {
        return Check::warn(
            "model_dirs",
            format!("model.model_dirs: not set (documented: {DOCUMENTED_MODEL_DIRS})"),
            "set model.model_dirs to [\"~/.omlx/models\"] in ~/.omlx/settings.json",
        );
    }
    let home = home_dir();
    let roots = allowed_model_dirs(home.as_deref());
    let drifted: Vec<String> = entries
        .iter()
        .filter(|entry| !model_dir_allowed(entry, &roots, home.as_deref()))
        .cloned()
        .collect();
    if drifted.is_empty() {
        Check::ok(
            "model_dirs",
            format!(
                "model.model_dirs: {} entr{} {DOCUMENTED_MODEL_DIRS}",
                entries.len(),
                if entries.len() == 1 { "y" } else { "ies" }
            ),
        )
    } else {
        Check::failed(
            "model_dirs",
            format!(
                "model.model_dirs: {} (documented: {DOCUMENTED_MODEL_DIRS})",
                json!(drifted)
            ),
            "point model.model_dirs at ~/.omlx/models; --model-dir PATH persists that path into settings.json",
        )
    }
}

fn guard_tier_check(settings: &Value) -> Check {
    let nested = settings.pointer("/memory/memory_guard_tier");
    let key = if nested.is_some() {
        "memory.memory_guard_tier"
    } else {
        "memory_guard_tier"
    };
    match nested
        .or_else(|| settings.pointer("/memory_guard_tier"))
        .and_then(Value::as_str)
    {
        Some(tier) if tier == DOCUMENTED_GUARD_TIER => {
            Check::ok("guard tier", format!("{key}: {tier}"))
        }
        Some(tier) => Check::failed(
            "guard tier",
            format!("{key}: {tier} (documented: {DOCUMENTED_GUARD_TIER})"),
            "set it back to balanced; --memory-guard <tier> persists into settings.json",
        ),
        None => Check::warn(
            "guard tier",
            format!("{key}: not set (documented: {DOCUMENTED_GUARD_TIER})"),
            "add \"memory_guard_tier\": \"balanced\" under \"memory\" in ~/.omlx/settings.json",
        ),
    }
}

fn home_dir() -> Option<PathBuf> {
    std::env::var("HOME")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// Where a model directory is allowed to live: the server's own model dir and
/// the Hugging Face caches (`HF_HOME` and friends, plus their defaults).
fn allowed_model_dirs(home: Option<&Path>) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Some(home) = home {
        roots.push(home.join(".omlx").join("models"));
    }
    for name in [
        "HF_HUB_CACHE",
        "HUGGINGFACE_HUB_CACHE",
        "TRANSFORMERS_CACHE",
    ] {
        if let Some(path) = env_path(name) {
            roots.push(path);
        }
    }
    if let Some(hf_home) = env_path("HF_HOME") {
        roots.push(hf_home.join("hub"));
        roots.push(hf_home);
    }
    if let Some(home) = home {
        roots.push(home.join(".cache").join("huggingface").join("hub"));
        roots.push(home.join(".cache").join("huggingface"));
    }
    let mut deduped: Vec<PathBuf> = Vec::new();
    for root in roots {
        let root = normalize(&root);
        if root != Path::new("/") && !deduped.contains(&root) {
            deduped.push(root);
        }
    }
    deduped
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn model_dir_allowed(entry: &str, roots: &[PathBuf], home: Option<&Path>) -> bool {
    let Some(path) = expand_home(entry, home) else {
        return false;
    };
    let path = normalize(&path);
    roots.iter().any(|root| path.starts_with(root))
}

/// A leading `~` is the only expansion the server does too (`expanduser`).
fn expand_home(entry: &str, home: Option<&Path>) -> Option<PathBuf> {
    let entry = entry.trim();
    if entry.is_empty() {
        return None;
    }
    if entry == "~" {
        return home.map(Path::to_path_buf);
    }
    match entry.strip_prefix("~/") {
        Some(rest) => home.map(|home| home.join(rest)),
        None => Some(PathBuf::from(entry)),
    }
}

/// Symlinks resolved when the path exists (`/tmp` is `/private/tmp` on macOS),
/// lexically cleaned otherwise so a missing entry still compares.
fn normalize(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        match std::env::current_dir() {
            Ok(dir) => dir.join(path),
            Err(_) => path.to_path_buf(),
        }
    };
    fs::canonicalize(&absolute).unwrap_or_else(|_| lexical(&absolute))
}

fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_port_check_reports_documented_drift_and_fix() {
        let ok = port_check(&json!({"server": {"port": 8000}}));
        assert_eq!((ok.status, ok.detail.as_str()), ("ok", "server.port: 8000"));

        let drift = port_check(&json!({"server": {"port": 8823}}));
        assert_eq!(drift.name, "port");
        assert_eq!(drift.status, "FAIL");
        assert_eq!(drift.detail, "server.port: 8823 (documented: 8000)");
        let next = drift.next.expect("a finding carries its one-line fix");
        assert!(next.contains("server.port back to 8000"), "{next}");

        assert_eq!(port_check(&json!({"server": {}})).status, "warn");
    }

    #[test]
    fn model_dirs_must_resolve_under_the_server_dir_or_an_hf_cache() {
        let home = Path::new("/fixtures/home");
        let roots = allowed_model_dirs(Some(home));
        assert!(model_dir_allowed(
            "/fixtures/home/.omlx/models",
            &roots,
            Some(home)
        ));
        assert!(model_dir_allowed("~/.omlx/models/qwen", &roots, Some(home)));
        assert!(model_dir_allowed(
            "/fixtures/home/.cache/huggingface/hub/models--x",
            &roots,
            Some(home)
        ));
        assert!(!model_dir_allowed(
            "/private/tmp/voxagent-models",
            &roots,
            Some(home)
        ));
        assert!(!model_dir_allowed(
            "/private/tmp/voxagent-models2",
            &roots,
            Some(home)
        ));
        // The deprecated single key is read when the list is empty.
        assert_eq!(
            configured_model_dirs(&json!({"model": {"model_dir": "~/.omlx/models"}})),
            vec!["~/.omlx/models".to_string()]
        );
        let drift =
            model_dirs_check(&json!({"model": {"model_dirs": ["/private/tmp/voxagent-models"]}}));
        assert_eq!(drift.status, "FAIL");
        assert!(
            drift.detail.contains("model.model_dirs"),
            "{}",
            drift.detail
        );
        assert!(
            drift.detail.contains("/private/tmp/voxagent-models"),
            "{}",
            drift.detail
        );
        assert!(drift.detail.contains("~/.omlx/models"), "{}", drift.detail);
        assert!(drift.next.is_some());
    }

    #[test]
    fn the_guard_tier_is_checked_against_the_documented_value() {
        let ok = guard_tier_check(&json!({"memory": {"memory_guard_tier": "balanced"}}));
        assert_eq!(
            (ok.status, ok.detail.as_str()),
            ("ok", "memory.memory_guard_tier: balanced")
        );
        let drift = guard_tier_check(&json!({"memory": {"memory_guard_tier": "aggressive"}}));
        assert_eq!(drift.status, "FAIL");
        assert_eq!(
            drift.detail,
            "memory.memory_guard_tier: aggressive (documented: balanced)"
        );
        assert!(drift.next.is_some());
    }

    /// T2 (omlx-proxy-rerank): doctor reports whether the server lists a
    /// reranker model, from the same pick the e2e rerank probe uses, without
    /// loading or unloading anything.
    #[test]
    fn the_rerank_check_reports_the_listed_reranker_or_says_there_is_none() {
        let listed = vec![
            json!({"id": "qwen4"}),
            json!({"id": "Qwen3-Reranker-0.6B", "model_type": "reranker"}),
        ];
        let check = rerank_check(&listed);
        assert_eq!(check.status, "ok");
        assert!(
            check.detail.contains("Qwen3-Reranker-0.6B"),
            "{}",
            check.detail
        );

        let none = vec![json!({"id": "qwen4"})];
        let check = rerank_check(&none);
        assert_eq!(check.status, "warn");
        assert!(check.detail.contains("no reranker"), "{}", check.detail);
        assert!(check.next.is_some());
    }

    #[test]
    fn the_process_count_names_every_pid() {
        assert_eq!(
            process_check_of(&["4242".to_string()]).detail,
            "one omlx-server process: pid 4242"
        );
        assert_eq!(process_check_of(&[]).status, "warn");
        let check = process_check_of(&["4242".to_string(), "4243".to_string()]);
        assert_eq!(check.status, "FAIL");
        assert_eq!(check.detail, "2 omlx-server processes: pid 4242, pid 4243");
        assert!(check.next.is_some());
    }

    #[test]
    fn no_check_ever_renders_a_secret_value() {
        let value = json!({
            "server": {"port": 8823},
            "model": {"model_dirs": ["/private/tmp/voxagent-models"]},
            "memory": {"memory_guard_tier": "aggressive"},
            "auth": {"api_key": "test-not-a-real-key", "secret_key": "test-not-a-real-key"},
            "huggingface": {"token": "test-not-a-real-key"},
        });
        let rendered = [
            port_check(&value),
            model_dirs_check(&value),
            guard_tier_check(&value),
        ]
        .iter()
        .map(|check| format!("{} {}", check.name, check.detail))
        .collect::<Vec<_>>()
        .join("\n");
        assert!(!rendered.contains("test-not-a-real-key"), "{rendered}");
    }

    #[test]
    fn paths_normalise_before_they_are_compared() {
        assert_eq!(lexical(Path::new("/a/b/../c/./d")), PathBuf::from("/a/c/d"));
        let home = Path::new("/fixtures/home");
        assert_eq!(
            expand_home("~/.omlx/models", Some(home)),
            Some(home.join(".omlx/models"))
        );
        assert_eq!(expand_home("~", Some(home)), Some(home.to_path_buf()));
        assert_eq!(expand_home("   ", Some(home)), None);
        // Without a home there is nothing to expand, so the entry is a finding.
        assert_eq!(expand_home("~/.omlx/models", None), None);
    }

    /// Rewrite of the preslice-side tool-resolution test to the surviving
    /// contract: `tools::resolve` scans `PATH` first, then falls back to the
    /// documented conventional path, and answers `None` when neither holds.
    #[test]
    fn a_tool_resolves_through_path_with_the_documented_fallback() {
        // `sh` is on PATH everywhere; the fallback names a path that does
        // not exist, so only the PATH lookup can succeed.
        let resolved = tools::resolve("sh", "/no/such/dir/sh").expect("sh is on PATH");
        assert!(resolved.is_file());
        assert_ne!(resolved, PathBuf::from("/no/such/dir/sh"));
        // A tool no PATH can provide: the documented fallback wins when the
        // file exists.
        let resolved = tools::resolve("omlx-client-no-such-tool", "/bin/sh")
            .expect("the fallback file exists");
        assert_eq!(resolved, PathBuf::from("/bin/sh"));
    }

    /// Rewrite of the preslice-side missing-tool note test: the note and the
    /// warn degradation were replaced by an explicit, actionable failure. The
    /// surviving contract is that an unresolvable tool resolves to `None`,
    /// which `server_pids` turns into a named error instead of an empty list
    /// that would read as "no server".
    #[test]
    fn a_missing_tool_resolves_to_none_rather_than_an_empty_result() {
        assert!(tools::resolve("omlx-client-no-such-tool", "/no/such/dir/tool").is_none());
    }
}

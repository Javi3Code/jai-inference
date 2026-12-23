//! `omlx-client e2e`: the read-only probe harness for the local OMLX, and
//! the home of the `capabilities` probe surface (ODD T7, S9): the capability
//! needles the harness reports live here, and `omlx-client capabilities`
//! reuses them to answer "what does the local stack support?" offline.
//!
//! The harness only observes: it never starts, stops or reloads a server and
//! it never prints the API key. Exit codes are a contract (spec S2): `0` all
//! probes passed or skipped, `1` a probe failed or `--require-server` found
//! no server, `2` no server listening (nothing to test yet), `3` more than
//! one `omlx-server` process, which no flag can suppress.

use std::collections::HashMap;
use std::process::Command;
use std::time::Instant;

use serde_json::{json, Value};

use crate::catalog;
use crate::config::{self, Config};
use crate::http::{self, Request};
use crate::sse;
use crate::stats;
use crate::tools;

const USAGE: &str = "\
usage: omlx-client e2e [--profile quick|full] [--model ID] [--admission-tokens N]
                      [--json] [--require-server]

Runs the probe suite against the configured base URL. The harness only
observes: it never starts, stops or reloads a server, and it never loads or
unloads a model.

flags:
        --profile quick|full   which probes run (default: quick)
        --model <ID>           model id the probes must exercise
        --admission-tokens <N> the admission prompt size in tokens (default:
                               8000); the prompt is sized through /tokenize
        --json                 print the single result object instead of lines
        --require-server       treat 'no server' as a failure: exit 1 instead
                               of the informational exit 2
    -h, --help

probes:
    quick  health, models, chat
    full   adds stream, tools, admission, rerank

Optional capabilities (embeddings, vision, audio) are always reported as a
skip naming the model that would serve them: the harness never loads one to
find out whether it works.

Exit codes:
    0   all probes passed or skipped
    1   a probe failed, the configuration did not resolve, or no server was
        found while --require-server was passed
    2   no server listening: nothing to test yet
    3   more than one omlx-server process, naming each pid and its port;
        no flag can suppress this
";

/// `omlx-client capabilities`: the read-only capability probe (ODD
/// gateway-production-readiness T7, S9). It reports what the local stack
/// supports — the registered models and which optional capabilities
/// (embeddings, vision, audio, rerank) have a model that would serve them —
/// by reading the model list once and applying the same needles the e2e
/// capability probes use, so the two surfaces never disagree. It never
/// starts, stops or reloads a server, never loads a model and never prints
/// the key.
pub fn run_capabilities(args: &[String]) -> Result<(), String> {
    let mut as_json = false;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--json" => as_json = true,
            "-h" | "--help" => {
                print!("{CAPABILITIES_USAGE}");
                return Ok(());
            }
            other => {
                return Err(format!(
                    "unexpected argument {other:?} for `omlx-client capabilities`\n{CAPABILITIES_USAGE}"
                ))
            }
        }
        index += 1;
    }

    let config = config::resolve()?;
    let entries = catalog::fetch(&config)?;
    let ids = model_ids(&entries);
    let payload = json!({
        "ok": true,
        "base_url": config.base_url,
        "models": ids,
        "capabilities": capability_report(&entries)["capabilities"].clone(),
    });

    if as_json {
        println!("{payload}");
    } else {
        println!("base   {}", config.base_url);
        println!("models {}", ids.join(", "));
        for kind in CAPABILITIES.iter().copied().chain([RERANK_CAPABILITY]) {
            let entry = &payload["capabilities"][kind];
            match (
                entry["supported"].as_bool().unwrap_or(false),
                entry["model"].as_str(),
            ) {
                (true, Some(model)) => println!("{kind:<11} supported  {model}"),
                _ => println!("{kind:<11} not registered"),
            }
        }
    }
    Ok(())
}

const CAPABILITIES_USAGE: &str = "\
usage: omlx-client capabilities [--json]

Reports what the local stack supports: the registered models and which
optional capabilities (embeddings, vision, audio, rerank) have a model that
would serve them. Read-only: it reads the model list once and never starts,
stops or reloads a server, never loads a model and never prints the key.

flags:
        --json      print the single result object instead of lines
    -h, --help
";

/// Pure report builder: one entry per optional capability, each naming the
/// registered model that would serve it or saying there is none. The same
/// needles as the e2e capability probes (`capability_matches` for the
/// optional capabilities, `rerank_model_from_list` for rerank — the very
/// pick the e2e rerank probe uses), so the probe surface and the e2e harness
/// never disagree about what is registered.
fn capability_report(entries: &[Value]) -> Value {
    let ids = model_ids(entries);
    let mut capabilities = serde_json::Map::new();
    for &kind in &CAPABILITIES {
        let model = ids.iter().find(|id| capability_matches(kind, id));
        capabilities.insert(
            kind.to_string(),
            json!({"supported": model.is_some(), "model": model}),
        );
    }
    // The rerank entry (omlx-proxy-rerank T2) uses the same pick as the e2e
    // rerank probe, so the two surfaces never disagree about a reranker.
    let model = rerank_model_from_list(entries);
    capabilities.insert(
        RERANK_CAPABILITY.to_string(),
        json!({"supported": model.is_some(), "model": model}),
    );
    json!({"capabilities": capabilities})
}

/// Probe slots, in the order the spec names them (S4).
const PROBES: [&str; 6] = ["health", "models", "chat", "stream", "tools", "admission"];
/// Optional capabilities (S5): reported, never exercised, never a failure.
const CAPABILITIES: [&str; 3] = ["embeddings", "vision", "audio"];
/// The rerank capability the `capabilities` subcommand reports alongside
/// them (omlx-proxy-rerank T2). It is not an e2e capability slot: the e2e
/// harness exercises rerank as a full-profile probe instead.
const RERANK_CAPABILITY: &str = "rerank";
/// Why a probe outside the selected profile did not run (S5).
const NOT_IN_PROFILE: &str = "not in profile";
/// `/api/status` lives at the server root, not under the API path prefix.
const SERVER_STATUS_PATH: &str = "/api/status";
/// The read-only admin payload that carries the memory-pressure level.
const ADMIN_STATS_PATH: &str = "/admin/api/stats";
/// Sentinel for a status payload that carries no version field.
const VERSION_UNKNOWN: &str = "unknown version";
/// The trivial inputs the behavioural probes send.
const CHAT_PROMPT: &str = "Reply with the single word ok";
const STREAM_PROMPT: &str = "Count from one to three";
/// S4.5: the live server only forms the call when the prompt asks for it
/// outright and names the argument, so the probe never relies on a model
/// inferring the intent of a vague question.
const TOOL_PROMPT: &str = "What time is it in Madrid? Use the tool.";
const TOOL_NAME: &str = "omlx_e2e_clock";
/// S4.6: the admission prompt defaults to this many tokens.
const ADMISSION_TOKENS_DEFAULT: u64 = 8000;
/// The unit the admission prompt repeats; `/tokenize` measures how many tokens
/// it costs, so the final prompt is sized in tokens, not in characters. Its ten
/// words are also the fixture's stand-in for a tokenizer.
const ADMISSION_SEED: &str = "one two three four five six seven eight nine ten. ";
const ADMISSION_MAX_TOKENS: u64 = 16;
/// S4.3-S4.5: every chat probe turns the model's thinking off explicitly, with
/// the same field the `chat` subcommand's `--no-thinking` sets. A thinking model
/// spends a small `max_tokens` budget on `reasoning_content` before any `content`
/// or `tool_calls`, so the answer a probe waits for can never arrive.
const THINKING_OFF: bool = false;
/// Enough budget for the answer the stream and tools probes assert, not for the
/// reasoning that would precede it.
const STRUCTURED_MAX_TOKENS: u64 = 128;
/// The guard sentence that turns a `400` into a quotable failure (S4.6).
const GUARD_REJECTION: &str = "prefill memory guard rejected";
/// `/tokenize` sits under the API prefix or at the root, depending on version.
const TOKENIZE_PATH: &str = "/tokenize";
/// The rerank route under the API prefix, like `/models` and
/// `/chat/completions` (omlx-proxy-rerank T1).
const RERANK_PATH: &str = "/rerank";
/// The tiny deterministic rerank fixture: one query and three documents with
/// an unambiguous top match, so the probe never depends on model quality.
const RERANK_QUERY: &str = "What is the capital of France?";
const RERANK_DOCUMENTS: [&str; 3] = [
    "Paris is the capital of France.",
    "Lyon is a city in France.",
    "Bananas are yellow.",
];
/// Why the rerank probe skips when nothing listed is a reranker: the harness
/// only observes and never loads a model to find out whether it works.
const NO_RERANKER_LISTED: &str = "no reranker model listed; the harness never loads one";
/// Characters per token assumed only when no `/tokenize` answers.
const CHARS_PER_TOKEN: u64 = 4;

pub fn run(args: &[String]) -> Result<(), String> {
    let mut as_json = false;
    let mut require_server = false;
    let mut model_flag: Option<String> = None;
    let mut profile = Profile::Quick;
    let mut admission_tokens = ADMISSION_TOKENS_DEFAULT;

    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--json" => as_json = true,
            "--require-server" => require_server = true,
            "--profile" => {
                index += 1;
                let value = args
                    .get(index)
                    .map(|value| value.trim())
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| "--profile needs a value".to_string())?;
                profile = Profile::parse(value).ok_or_else(|| {
                    format!("--profile {value:?} is not a profile this harness knows\n  valid: quick, full")
                })?;
            }
            "--admission-tokens" => {
                index += 1;
                let value = args.get(index).map(|value| value.trim()).unwrap_or("");
                admission_tokens = value
                    .parse::<u64>()
                    .ok()
                    .filter(|count| *count > 0)
                    .ok_or_else(|| {
                        format!("--admission-tokens {value:?} is not a positive token count")
                    })?;
            }
            "--model" => {
                index += 1;
                // The configured default, overridden for this run.
                model_flag = Some(
                    args.get(index)
                        .map(|value| value.trim().to_string())
                        .filter(|value| !value.is_empty())
                        .ok_or_else(|| "--model needs a value".to_string())?,
                );
            }
            "-h" | "--help" => {
                print!("{USAGE}");
                return Ok(());
            }
            other => {
                return Err(format!(
                    "unexpected argument {other:?} for `omlx-client e2e`\n{USAGE}"
                ))
            }
        }
        index += 1;
    }

    let config = config::resolve()?;
    let pids = server_pids()?;
    // Only a single candidate is worth probing: zero never reaches the probes
    // and more than one already decides the exit code.
    let answers = pids.len() == 1 && base_url_answers(&config);
    let ports_by_pid = if pids.is_empty() {
        None
    } else {
        listening_ports(&pids)
    };
    let preflight = preflight_exit(pids.len(), answers, require_server);
    let probes = if preflight == 0 {
        run_probes(&config, model_flag.as_deref(), profile, admission_tokens)
    } else {
        skipped_before_run(preflight)
    };
    // A failed probe is a failure (S2 exit 1); preflight 2 and 3 stay what
    // they are, and --require-server keeps its own 1.
    let exit_code = if preflight == 0 && probes.iter().any(|probe| probe.status == "fail") {
        1
    } else {
        preflight
    };

    let summary = summary(
        exit_code,
        preflight,
        &config,
        &pids,
        ports_by_pid.as_ref(),
        &probes,
    );
    let mut ports: Vec<u16> = ports_by_pid
        .as_ref()
        .map(|by_pid| by_pid.values().copied().collect())
        .unwrap_or_default();
    ports.sort_unstable();
    ports.dedup();
    let payload = json!({
        "ok": exit_code == 0,
        "server": {
            "base_url": config.base_url,
            "process_count": pids.len(),
            "ports": ports,
        },
        "exit_code": exit_code,
        "probes": probes.iter().map(|probe| json!({
            "name": probe.name,
            "status": probe.status,
            "reason": probe.reason,
        })).collect::<Vec<_>>(),
    });

    if as_json {
        // Exactly one object on stdout; the human summary rides on stderr.
        println!("{payload}");
        eprintln!("e2e: {summary}");
    } else {
        for probe in &probes {
            println!("{:<5} {:<10} {}", probe.status, probe.name, probe.reason);
        }
        println!("e2e: {summary}");
    }

    if exit_code == 0 {
        Ok(())
    } else {
        std::process::exit(exit_code.into());
    }
}

/// The preflight decision, pure so every branch is unit-testable: more than
/// one process is 3 and no flag suppresses it; no process, or a base URL that
/// does not answer, is 2 — upgraded to 1 by `--require-server`.
fn preflight_exit(process_count: usize, base_url_answers: bool, require_server: bool) -> u8 {
    if process_count > 1 {
        return 3;
    }
    if process_count == 0 || !base_url_answers {
        return if require_server { 1 } else { 2 };
    }
    0
}

/// The one human summary line, also printed to stderr under `--json` (S2
/// requires naming every pid and port on the exit-3 path).
fn summary(
    exit_code: u8,
    preflight: u8,
    config: &Config,
    pids: &[String],
    ports_by_pid: Option<&HashMap<String, u16>>,
    probes: &[Probe],
) -> String {
    match (exit_code, preflight) {
        (3, _) => format!(
            "FAIL more than one omlx-server process: {}",
            describe_processes(pids, ports_by_pid)
        ),
        (2, _) => format!(
            "no server listening on {}; nothing to test yet",
            config.base_url
        ),
        (1, 1) => format!(
            "FAIL no server found on {} (--require-server)",
            config.base_url
        ),
        (1, _) => {
            let failed = probes
                .iter()
                .filter(|probe| probe.status == "fail")
                .map(|probe| probe.name)
                .collect::<Vec<_>>()
                .join(", ");
            format!("FAIL {failed} failed; one server on {}", config.base_url)
        }
        _ => {
            let count = |status: &str| probes.iter().filter(|probe| probe.status == status).count();
            format!(
                "{} probes: {} passed, {} failed, {} skipped; one server on {}",
                probes.len(),
                count("pass"),
                count("fail"),
                count("skip"),
                config.base_url
            )
        }
    }
}

/// One probe outcome: the spec S4 triple of name, status and one-line reason.
struct Probe {
    name: &'static str,
    status: &'static str,
    reason: String,
}

impl Probe {
    fn new(name: &'static str, status: &'static str, reason: impl Into<String>) -> Self {
        Probe {
            name,
            status,
            reason: reason.into(),
        }
    }
    fn pass(name: &'static str, reason: impl Into<String>) -> Self {
        Probe::new(name, "pass", reason)
    }
    fn fail(name: &'static str, reason: impl Into<String>) -> Self {
        Probe::new(name, "fail", reason)
    }
    fn skip(name: &'static str, reason: impl Into<String>) -> Self {
        Probe::new(name, "skip", reason)
    }
}

/// S5: which probes a profile runs. A probe outside the profile is an honest
/// skip with a fixed reason, so a short run is never mistaken for a green one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Profile {
    Quick,
    Full,
}

impl Profile {
    fn parse(value: &str) -> Option<Profile> {
        match value {
            "quick" => Some(Profile::Quick),
            "full" => Some(Profile::Full),
            _ => None,
        }
    }

    /// Whether this profile runs the named probe. The optional capabilities are
    /// not profiled: they only read the model list.
    fn includes(self, name: &str) -> bool {
        match self {
            Profile::Quick => matches!(name, "health" | "models" | "chat"),
            Profile::Full => true,
        }
    }
}

/// The probes, in spec order, against the one answering server. Slots outside
/// the profile say so, and the capability slots always close the run. The
/// rerank probe is a full-profile slot appended before the capabilities: the
/// quick profile keeps exactly the three probes it has always run, so its
/// output never changes under it.
fn run_probes(
    config: &Config,
    model_flag: Option<&str>,
    profile: Profile,
    admission_tokens: u64,
) -> Vec<Probe> {
    let mut probes = Vec::new();
    for &name in &PROBES {
        if !profile.includes(name) {
            probes.push(Probe::skip(name, NOT_IN_PROFILE));
            continue;
        }
        probes.push(match name {
            "health" => health_probe(config),
            "models" => models_probe(config, model_flag),
            "chat" => chat_probe(config, model_flag),
            "stream" => stream_probe(config, model_flag),
            "tools" => tools_probe(config, model_flag),
            _ => admission_probe(config, model_flag, admission_tokens),
        });
    }
    if profile == Profile::Full {
        probes.push(rerank_probe(config, model_flag));
    }
    probes.extend(capability_probes(config));
    probes
}

/// Preflight failed, so nothing ran: every slot, capability slots included,
/// says why.
fn skipped_before_run(preflight: u8) -> Vec<Probe> {
    let reason = if preflight == 3 {
        "not run: more than one omlx-server process"
    } else {
        "not run: no server to probe"
    };
    PROBES
        .iter()
        .chain(CAPABILITIES.iter())
        .map(|&name| Probe::skip(name, reason))
        .collect()
}

/// S4.1: the server answers, reports a version, has at least one model loaded
/// and its memory-pressure guard reports `ok`. More than one loaded model is
/// normal (embeddings or audio beside the primary) and only shows in the
/// reason: zero loaded models, no answering status endpoint, or a level other
/// than `ok` are the failure signals.
fn health_probe(config: &Config) -> Probe {
    let (version, loaded) = match status_summary(config) {
        Ok(summary) => summary,
        Err(reason) => return Probe::fail("health", reason),
    };
    let counted = models_loaded_text(loaded);
    // The level rides the read-only admin payload, next to the counters
    // `stats` already reads; nothing here changes server state.
    let pressure = stats::fetch(config, ADMIN_STATS_PATH).map(|stats| {
        stats
            .pointer("/active_models/memory_pressure/pressure_level")
            .and_then(Value::as_str)
            .map(str::to_string)
    });
    match pressure {
        Ok(pressure) => health_verdict(&version, loaded, pressure.as_deref()),
        Err(err) => Probe::fail(
            "health",
            format!(
                "{version}, {counted}; memory pressure unreadable: {}",
                first_line(&err)
            ),
        ),
    }
}

/// The version and the loaded-model count, from the cheapest payload that
/// answers: `/api/status` first, then `<prefix>/models/status`, whose version
/// then comes from the response's own `Server` header.
fn status_summary(config: &Config) -> Result<(String, u64), String> {
    if let Ok((200, body, _)) = http_get(config, SERVER_STATUS_PATH) {
        let value: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        let version = value
            .get("version")
            .and_then(Value::as_str)
            .unwrap_or(VERSION_UNKNOWN);
        let loaded = value
            .get("models_loaded")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        return Ok((version.to_string(), loaded));
    }
    let path = config.endpoint.joined("/models/status");
    match http_get(config, &path) {
        Ok((200, body, server)) => {
            let value: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let loaded = value
                .get("loaded_count")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let version = server
                .as_deref()
                .filter(|text| !text.is_empty())
                .unwrap_or(VERSION_UNKNOWN);
            Ok((version.to_string(), loaded))
        }
        Ok((status, _, _)) => Err(format!(
            "server does not answer: {path} returned HTTP {status}"
        )),
        Err(err) => Err(format!("server does not answer: {err}")),
    }
}

/// One loaded model reads in the singular, as it always has.
fn models_loaded_text(loaded: u64) -> String {
    if loaded == 1 {
        "1 model loaded".to_string()
    } else {
        format!("{loaded} models loaded")
    }
}

/// Pure S4.1 verdict: a reported version, at least one loaded model and a
/// pressure level of exactly `ok`. The model count is reported, never a
/// failure on its own.
fn health_verdict(version: &str, loaded: u64, pressure: Option<&str>) -> Probe {
    let counted = models_loaded_text(loaded);
    if version == VERSION_UNKNOWN {
        return Probe::fail(
            "health",
            format!("{counted}; the server reported no version"),
        );
    }
    if loaded == 0 {
        return Probe::fail(
            "health",
            format!("{version}, {counted}; at least one model must be loaded"),
        );
    }
    match pressure {
        Some("ok") => Probe::pass(
            "health",
            format!("{version}, {counted}, memory pressure ok"),
        ),
        Some(level) => Probe::fail(
            "health",
            format!(
                "{version}, {counted}, memory pressure {level}; not ok, so admission is at risk"
            ),
        ),
        None => Probe::fail(
            "health",
            format!("{version}, {counted}; the server reported no memory pressure level"),
        ),
    }
}

/// One GET as (status, body, `Server` header): any HTTP head is an answer,
/// connection trouble is Err. The key rides the request, never the output.
fn http_get(config: &Config, path: &str) -> Result<(u16, Vec<u8>, Option<String>), String> {
    let request = Request {
        method: "GET",
        path,
        api_key: config.api_key.as_deref(),
        body: None,
        content_type: None,
    };
    let mut connection = http::open(&config.endpoint, &request)?;
    let status = connection.head.status;
    let server = connection.head.header("server").map(str::to_string);
    let body = connection.read_to_vec()?;
    Ok((status, body, server))
}

/// One JSON POST as (status, body): any HTTP head is an answer, connection
/// trouble is Err. The key rides the request, never the output.
fn post_json(config: &Config, path: &str, payload: &Value) -> Result<(u16, Vec<u8>), String> {
    let body = payload.to_string();
    let request = Request {
        method: "POST",
        path,
        api_key: config.api_key.as_deref(),
        body: Some(body.as_bytes()),
        content_type: Some("application/json"),
    };
    let mut connection = http::open(&config.endpoint, &request)?;
    let status = connection.head.status;
    let body = connection.read_to_vec()?;
    Ok((status, body))
}

/// The first line of a multi-line error, so every probe reason stays one line.
fn first_line(text: &str) -> &str {
    text.split('\n').next().unwrap_or(text)
}

/// Compact JSON, truncated so a reason stays one readable line.
fn compact(value: &Value, limit: usize) -> String {
    shortened(&value.to_string(), limit)
}

/// `text` cut to `limit` characters, so every reason stays one readable line.
fn shortened(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let mut short: String = text.chars().take(limit).collect();
    short.push('…');
    short
}

/// The model every probe exercises: `--model`, then the configured default,
/// then the first id the server serves.
fn probe_model(config: &Config, model_flag: Option<&str>) -> Result<String, String> {
    if let Some(model) = model_flag {
        return Ok(model.to_string());
    }
    if let Some(model) = config.model.clone() {
        return Ok(model);
    }
    catalog::first_id(config)
}

/// S4.3: one non-streaming completion must answer with non-null content and a
/// usage block carrying both counters.
fn chat_probe(config: &Config, model_flag: Option<&str>) -> Probe {
    let model = match probe_model(config, model_flag) {
        Ok(model) => model,
        Err(err) => return Probe::fail("chat", err),
    };
    let payload = json!({
        "model": model.clone(),
        "messages": [json!({"role": "user", "content": CHAT_PROMPT})],
        "stream": false,
        "max_tokens": 16,
        // Without this the model can answer with no `content` at all and only
        // reason, which the content assertion below rightly refuses.
        "enable_thinking": THINKING_OFF,
    });
    let path = config.endpoint.joined(&config.paths.chat);
    match post_json(config, &path, &payload) {
        Ok((200, body)) => match serde_json::from_slice::<Value>(&body) {
            Ok(value) => chat_verdict(&model, &value),
            Err(err) => Probe::fail("chat", format!("unreadable answer from {path}: {err}")),
        },
        Ok((status, body)) => Probe::fail("chat", http::upstream_error(status, &body)),
        Err(err) => Probe::fail("chat", err),
    }
}

/// Pure S4.3 verdict: non-null content plus both usage counters, with the
/// counts and the model id in the reason.
fn chat_verdict(model: &str, value: &Value) -> Probe {
    let content = value
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str);
    let prompt = value
        .pointer("/usage/prompt_tokens")
        .and_then(Value::as_u64);
    let completion = value
        .pointer("/usage/completion_tokens")
        .and_then(Value::as_u64);
    let mut missing: Vec<&str> = Vec::new();
    if content.map_or(true, |text| text.trim().is_empty()) {
        missing.push("non-null content");
    }
    if prompt.is_none() {
        missing.push("usage.prompt_tokens");
    }
    if completion.is_none() {
        missing.push("usage.completion_tokens");
    }
    if missing.is_empty() {
        return Probe::pass(
            "chat",
            format!(
                "{model}: {} prompt + {} completion tokens",
                prompt.unwrap_or(0),
                completion.unwrap_or(0)
            ),
        );
    }
    Probe::fail(
        "chat",
        format!(
            "{model}: missing {}; observed {}",
            missing.join(", "),
            observed_completion(value)
        ),
    )
}

/// What a non-streamed answer actually carried, for a failure reason: the
/// content shape and the usage block, never the response body.
fn observed_completion(value: &Value) -> String {
    let content = match value.pointer("/choices/0/message/content") {
        None => "absent".to_string(),
        Some(Value::Null) => "null".to_string(),
        Some(Value::String(text)) => format!("{} chars", text.chars().count()),
        Some(_) => "not a string".to_string(),
    };
    let usage = match value.get("usage").filter(|usage| !usage.is_null()) {
        Some(usage) => compact(usage, 120),
        None => "absent".to_string(),
    };
    format!("content {content}, usage {usage}")
}

/// What one streamed answer looked like, so the verdict stays a pure function.
#[derive(Default)]
struct StreamShape {
    events: usize,
    deltas_before_usage: usize,
    usage: Option<Value>,
}

/// S4.4: a streaming completion must deliver an incremental content delta
/// before the terminal usage block, and that block must arrive.
fn stream_probe(config: &Config, model_flag: Option<&str>) -> Probe {
    let model = match probe_model(config, model_flag) {
        Ok(model) => model,
        Err(err) => return Probe::fail("stream", err),
    };
    let payload = json!({
        "model": model.clone(),
        "messages": [json!({"role": "user", "content": STREAM_PROMPT})],
        "stream": true,
        // Without this the server does not report usage on a streamed answer.
        "stream_options": {"include_usage": true},
        "max_tokens": STRUCTURED_MAX_TOKENS,
        "enable_thinking": THINKING_OFF,
    });
    let body = payload.to_string();
    let path = config.endpoint.joined(&config.paths.chat);
    let request = Request {
        method: "POST",
        path: &path,
        api_key: config.api_key.as_deref(),
        body: Some(body.as_bytes()),
        content_type: Some("application/json"),
    };
    let mut connection = match http::open(&config.endpoint, &request) {
        Ok(connection) => connection,
        Err(err) => return Probe::fail("stream", err),
    };
    if connection.head.status != 200 {
        let body = connection.read_to_vec().unwrap_or_default();
        return Probe::fail(
            "stream",
            http::upstream_error(connection.head.status, &body),
        );
    }
    let mut decoder = sse::Decoder::new();
    let mut shape = StreamShape::default();
    let read = connection.read_body(&mut |chunk| {
        for event in decoder.push(chunk) {
            absorb_event(&mut shape, &event);
        }
        Ok(())
    });
    match read {
        Ok(()) => stream_verdict(&model, &shape),
        Err(err) => Probe::fail("stream", err),
    }
}

/// Fold one SSE event into the observed shape: `[DONE]`, malformed JSON and the
/// usage-only frame are all part of the contract under test.
fn absorb_event(shape: &mut StreamShape, event: &str) {
    if event.trim() == "[DONE]" {
        return;
    }
    let Ok(value) = serde_json::from_str::<Value>(event) else {
        return;
    };
    shape.events += 1;
    let delta = value
        .pointer("/choices/0/delta/content")
        .and_then(Value::as_str);
    if delta.is_some_and(|text| !text.is_empty()) && shape.usage.is_none() {
        shape.deltas_before_usage += 1;
    }
    if let Some(usage) = value.get("usage").filter(|usage| !usage.is_null()) {
        if shape.usage.is_none() {
            shape.usage = Some(usage.clone());
        }
    }
}

/// Pure S4.4 verdict: a content delta before the usage block, and the block.
fn stream_verdict(model: &str, shape: &StreamShape) -> Probe {
    if shape.events == 0 {
        return Probe::fail("stream", format!("{model}: the server sent no SSE events"));
    }
    if shape.deltas_before_usage == 0 {
        return Probe::fail(
            "stream",
            format!(
                "{model}: {} SSE events but no content delta before the usage block",
                shape.events
            ),
        );
    }
    match &shape.usage {
        Some(usage) => Probe::pass(
            "stream",
            format!(
                "{model}: {} content deltas then usage ({})",
                shape.deltas_before_usage,
                usage_counts(usage)
            ),
        ),
        None => Probe::fail(
            "stream",
            format!(
                "{model}: {} content deltas but no final usage block",
                shape.deltas_before_usage
            ),
        ),
    }
}

/// The counters a terminal usage block reported, in one phrase.
fn usage_counts(usage: &Value) -> String {
    let number = |pointer: &str| usage.pointer(pointer).and_then(Value::as_u64);
    match (number("/prompt_tokens"), number("/completion_tokens")) {
        (Some(prompt), Some(completion)) => {
            format!("{prompt} prompt + {completion} completion tokens")
        }
        _ => "tokens not reported".to_string(),
    }
}

/// S4.5: one function-calling request with a trivial tool must come back as a
/// structured `tool_calls` entry with well-formed JSON arguments.
fn tools_probe(config: &Config, model_flag: Option<&str>) -> Probe {
    let model = match probe_model(config, model_flag) {
        Ok(model) => model,
        Err(err) => return Probe::fail("tools", err),
    };
    let payload = json!({
        "model": model.clone(),
        "messages": [json!({"role": "user", "content": TOOL_PROMPT})],
        "tools": [json!({
            "type": "function",
            "function": {
                "name": TOOL_NAME,
                "description": "Report the local time for one city.",
                "parameters": {
                    "type": "object",
                    "properties": {"city": {"type": "string", "description": "City name"}},
                    "required": ["city"],
                },
            },
        })],
        "tool_choice": "auto",
        "stream": false,
        "max_tokens": STRUCTURED_MAX_TOKENS,
        "enable_thinking": THINKING_OFF,
    });
    let path = config.endpoint.joined(&config.paths.chat);
    match post_json(config, &path, &payload) {
        Ok((200, body)) => match serde_json::from_slice::<Value>(&body) {
            Ok(value) => tools_verdict(&model, &value),
            Err(err) => Probe::fail("tools", format!("unreadable answer from {path}: {err}")),
        },
        Ok((status, body)) => Probe::fail("tools", http::upstream_error(status, &body)),
        Err(err) => Probe::fail("tools", err),
    }
}

/// Pure S4.5 verdict: the `tool_calls` finish reason, one structured entry with
/// a function name, and arguments that parse as a JSON object. A miss quotes
/// the shape the server actually sent.
fn tools_verdict(model: &str, value: &Value) -> Probe {
    let choice = value
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first());
    let finish = choice
        .and_then(|choice| choice.get("finish_reason"))
        .and_then(Value::as_str)
        .unwrap_or("absent");
    let call = choice
        .and_then(|choice| choice.pointer("/message/tool_calls"))
        .and_then(Value::as_array)
        .and_then(|calls| calls.first());
    let name = call
        .and_then(|call| call.pointer("/function/name"))
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty());
    let arguments = call.and_then(|call| call.pointer("/function/arguments"));
    let parsed = arguments.and_then(|arguments| match arguments {
        Value::String(text) => serde_json::from_str::<Value>(text).ok(),
        other => Some(other.clone()),
    });
    let observed = format!(
        "finish_reason {finish}, {}",
        if call.is_some() {
            "one tool_calls entry"
        } else {
            "no tool_calls entry"
        }
    );
    if finish != "tool_calls" {
        return Probe::fail(
            "tools",
            format!("{model}: {observed}; want finish_reason tool_calls"),
        );
    }
    let Some(name) = name else {
        return Probe::fail(
            "tools",
            format!("{model}: {observed}; the entry names no function"),
        );
    };
    match parsed {
        Some(Value::Object(arguments)) => Probe::pass(
            "tools",
            format!(
                "{model}: called {name}({}) with finish_reason tool_calls",
                compact(&Value::Object(arguments), 120)
            ),
        ),
        _ => Probe::fail(
            "tools",
            format!(
                "{model}: {name} arguments are not JSON: {}",
                arguments.map_or("absent".to_string(), |value| compact(value, 80))
            ),
        ),
    }
}

/// S4.6: a prompt of `target` tokens must be accepted. Its size is calibrated
/// through `/tokenize`, so the request carries tokens and not a character
/// guess; the verdict reports the TTFT and the tokens the server reused. A
/// `400` from the prefill memory guard is a failure that quotes the guard's own
/// numbers. Nothing here loads a model or changes a setting.
fn admission_probe(config: &Config, model_flag: Option<&str>, target: u64) -> Probe {
    let model = match probe_model(config, model_flag) {
        Ok(model) => model,
        Err(err) => return Probe::fail("admission", err),
    };
    let (prompt, expected, calibrated) = plan_prompt(target, tokenize_count(config, &model));
    let payload = json!({
        "model": model.clone(),
        "messages": [json!({"role": "user", "content": prompt})],
        "stream": false,
        "temperature": 0,
        "max_tokens": ADMISSION_MAX_TOKENS,
        // The prompt is sized in tokens and admission only asserts HTTP 200,
        // so thinking stays off for the same reason it does in the other
        // structured probes: its reasoning must not compete for the budget.
        "enable_thinking": THINKING_OFF,
    });
    let body = payload.to_string();
    let path = config.endpoint.joined(&config.paths.chat);
    let request = Request {
        method: "POST",
        path: &path,
        api_key: config.api_key.as_deref(),
        body: Some(body.as_bytes()),
        content_type: Some("application/json"),
    };
    let started = Instant::now();
    let mut connection = match http::open(&config.endpoint, &request) {
        Ok(connection) => connection,
        Err(err) => return Probe::fail("admission", err),
    };
    // The head arrives once the server admitted the prompt, which is the
    // wall-clock TTFT when the server does not report one itself.
    let local_ttft = started.elapsed().as_secs_f64();
    let status = connection.head.status;
    let body = connection.read_to_vec().unwrap_or_default();
    admission_verdict(
        &model,
        expected,
        calibrated,
        status,
        &body,
        Some(local_ttft),
    )
}

/// The admission prompt plus its expected token count: the seed repeated enough
/// times to reach `target`. `calibrated` is false when no `/tokenize` answered
/// and the character fallback had to guess, which the reason then says.
fn plan_prompt(target: u64, tokens_per_seed: Option<u64>) -> (String, u64, bool) {
    let seed_chars = ADMISSION_SEED.len() as u64;
    let (repeats, expected, calibrated) = match tokens_per_seed.filter(|count| *count > 0) {
        Some(count) => {
            let repeats = div_ceil(target, count);
            (repeats, count * repeats, true)
        }
        None => (
            div_ceil(target * CHARS_PER_TOKEN, seed_chars),
            target,
            false,
        ),
    };
    (
        ADMISSION_SEED.repeat(repeats.max(1) as usize),
        expected,
        calibrated,
    )
}

fn div_ceil(value: u64, by: u64) -> u64 {
    if by == 0 {
        return 0;
    }
    value.div_ceil(by)
}

/// How many tokens the admission seed costs, from the cheapest endpoint that
/// answers: `<prefix>/tokenize` first, then the server root, like the status
/// payload. `None` means no endpoint answered with a usable count.
fn tokenize_count(config: &Config, model: &str) -> Option<u64> {
    let payload = json!({"model": model, "text": ADMISSION_SEED});
    let paths = [
        config.endpoint.joined(TOKENIZE_PATH),
        TOKENIZE_PATH.to_string(),
    ];
    paths
        .iter()
        .find_map(|path| match post_json(config, path, &payload) {
            Ok((200, body)) => serde_json::from_slice::<Value>(&body)
                .ok()
                .and_then(|value| token_count(&value)),
            _ => None,
        })
}

/// The count out of whichever shape the server answers: a counter field, or the
/// token list itself. Zero is as unusable as absent.
fn token_count(value: &Value) -> Option<u64> {
    for pointer in ["/count", "/n_tokens", "/num_tokens", "/usage/total_tokens"] {
        if let Some(count) = value
            .pointer(pointer)
            .and_then(Value::as_u64)
            .filter(|count| *count > 0)
        {
            return Some(count);
        }
    }
    value
        .get("tokens")
        .and_then(Value::as_array)
        .map(|tokens| tokens.len() as u64)
        .filter(|count| *count > 0)
}

/// Pure S4.6 verdict: any HTTP 200 is an accepted prompt, and the numbers the
/// server reported ride the reason. A guard rejection quotes the guard.
fn admission_verdict(
    model: &str,
    expected: u64,
    calibrated: bool,
    status: u16,
    body: &[u8],
    local_ttft: Option<f64>,
) -> Probe {
    let sized = if calibrated {
        format!("the {expected}-token prompt sized by /tokenize")
    } else {
        format!("an about {expected}-token prompt (no usable /tokenize)")
    };
    let text = String::from_utf8_lossy(body);
    if status == 400 && text.contains(GUARD_REJECTION) {
        return Probe::fail(
            "admission",
            format!(
                "{model}: {sized} was rejected by the prefill memory guard: {}",
                guard_detail(body)
            ),
        );
    }
    if status != 200 {
        return Probe::fail(
            "admission",
            format!("{model}: {sized}: {}", http::upstream_error(status, body)),
        );
    }
    let value: Value = match serde_json::from_slice(body) {
        Ok(value) => value,
        Err(err) => {
            return Probe::fail(
                "admission",
                format!("{model}: accepted {sized} but the body is unreadable: {err}"),
            )
        }
    };
    let prompt_tokens = value
        .pointer("/usage/prompt_tokens")
        .and_then(Value::as_u64);
    let cached = value
        .pointer("/usage/prompt_tokens_details/cached_tokens")
        .and_then(Value::as_u64);
    // The server's own timing beats our wall clock whenever it reports one.
    let ttft = value
        .pointer("/usage/time_to_first_token")
        .and_then(Value::as_f64)
        .or(local_ttft);
    let size = prompt_tokens.unwrap_or(expected);
    Probe::pass(
        "admission",
        format!(
            "{model}: accepted {sized}; ttft {}, {}",
            ttft_text(ttft),
            reused_text(cached, size)
        ),
    )
}

/// The guard's own sentence, numbers included, so the failure quotes what the
/// server measured instead of paraphrasing it.
fn guard_detail(body: &[u8]) -> String {
    let message = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|value| {
            ["/error/message", "/error", "/message"]
                .iter()
                .find_map(|pointer| {
                    value
                        .pointer(pointer)
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
        })
        .unwrap_or_else(|| String::from_utf8_lossy(body).trim().to_string());
    shortened(first_line(&message), 300)
}

fn ttft_text(ttft: Option<f64>) -> String {
    match ttft {
        Some(seconds) => format!("{seconds:.2}s"),
        None => "not reported".to_string(),
    }
}

/// How much of the prompt the server did not have to prefill, or that it did
/// not say.
fn reused_text(cached: Option<u64>, prompt: u64) -> String {
    match cached {
        Some(cached) if prompt > 0 => format!("reused {cached} of {prompt} tokens"),
        Some(cached) => format!("reused {cached} tokens"),
        None => "reused tokens not reported".to_string(),
    }
}

/// The rerank probe (omlx-proxy-rerank T1): one tiny deterministic
/// query+documents request to the rerank route. It asserts HTTP 200,
/// non-empty `results`, and scores that are present and ordered. The model is
/// the configured one when it is a reranker, else the first reranker the
/// model list carries; with no reranker listed the probe skips — the harness
/// only observes and never loads a model to find out whether it works.
fn rerank_probe(config: &Config, model_flag: Option<&str>) -> Probe {
    let configured = model_flag.or(config.model.as_deref());
    // The configured model only saves the model list when it is a reranker.
    let model = match configured {
        Some(model) if is_reranker_id(model) => model.to_string(),
        _ => match catalog::fetch(config) {
            Ok(entries) => match rerank_model_from_list(&entries) {
                Some(model) => model,
                None => return Probe::skip("rerank", NO_RERANKER_LISTED),
            },
            Err(err) => return Probe::fail("rerank", err),
        },
    };
    let payload = json!({
        "model": model.clone(),
        "query": RERANK_QUERY,
        "documents": RERANK_DOCUMENTS,
    });
    let path = config.endpoint.joined(RERANK_PATH);
    match post_json(config, &path, &payload) {
        Ok((200, body)) => match serde_json::from_slice::<Value>(&body) {
            Ok(value) => rerank_verdict(&model, &value),
            Err(err) => Probe::fail("rerank", format!("unreadable answer from {path}: {err}")),
        },
        Ok((status, body)) => Probe::fail("rerank", http::upstream_error(status, &body)),
        Err(err) => Probe::fail("rerank", err),
    }
}

/// The id needle that marks a model as a reranker, like the capability
/// needles: `Qwen3-Reranker-0.6B` matches on `rerank`.
fn is_reranker_id(id: &str) -> bool {
    id.to_ascii_lowercase().contains("rerank")
}

/// The first listed reranker's id: the `model_type` field first, then the id
/// needle, so a server that reports the type is believed over a name guess.
/// `pub(crate)` so the doctor rerank line (omlx-proxy-rerank T2) uses the
/// very same pick and the surfaces never disagree.
pub(crate) fn rerank_model_from_list(entries: &[Value]) -> Option<String> {
    entries
        .iter()
        .find(|entry| {
            entry.get("model_type").and_then(Value::as_str) == Some("reranker")
                || entry
                    .get("id")
                    .and_then(Value::as_str)
                    .is_some_and(is_reranker_id)
        })
        .and_then(|entry| entry.get("id").and_then(Value::as_str).map(str::to_string))
}

/// Pure verdict: non-empty `results`, a numeric `relevance_score` on every
/// entry, and the scores ordered (non-increasing, the rerank contract). A
/// miss quotes what the server actually sent.
fn rerank_verdict(model: &str, value: &Value) -> Probe {
    let results = value
        .get("results")
        .and_then(Value::as_array)
        .filter(|rows| !rows.is_empty());
    let Some(results) = results else {
        return Probe::fail(
            "rerank",
            format!(
                "{model}: the answer carries no results; observed {}",
                compact(value, 120)
            ),
        );
    };
    let mut scores: Vec<f64> = Vec::with_capacity(results.len());
    for (position, row) in results.iter().enumerate() {
        match row.get("relevance_score").and_then(Value::as_f64) {
            Some(score) => scores.push(score),
            None => {
                return Probe::fail(
                    "rerank",
                    format!(
                        "{model}: result {position} carries no relevance_score; observed {}",
                        compact(row, 120)
                    ),
                )
            }
        }
    }
    if let Some(position) = scores.windows(2).position(|pair| pair[1] > pair[0]) {
        return Probe::fail(
            "rerank",
            format!(
                "{model}: scores are not ordered: {:.4} before {:.4}",
                scores[position],
                scores[position + 1]
            ),
        );
    }
    Probe::pass(
        "rerank",
        format!(
            "{model}: {} results, top relevance_score {:.3}",
            results.len(),
            scores[0]
        ),
    )
}

/// S4.2: the list must include the configured id or the alias it is served
/// under; `--model` beats the configured default.
fn models_probe(config: &Config, model_flag: Option<&str>) -> Probe {
    let Some(identifier) = model_flag.or(config.model.as_deref()) else {
        return Probe::skip("models", "no model configured; pass --model");
    };
    let entries = match catalog::fetch(config) {
        Ok(entries) => entries,
        Err(err) => return Probe::fail("models", err),
    };
    let ids = model_ids(&entries);
    // Only a miss pays for the alias map: `/models/status` carries id → alias.
    let alias = if ids.iter().any(|id| id == identifier) {
        None
    } else {
        stats::fetch(config, &config.endpoint.joined("/models/status"))
            .ok()
            .and_then(|status| {
                status
                    .pointer("/models")
                    .and_then(Value::as_array)
                    .and_then(|rows| {
                        rows.iter()
                            .find(|row| row.get("id").and_then(Value::as_str) == Some(identifier))
                    })
                    .and_then(|row| row.get("model_alias").and_then(Value::as_str))
                    .map(str::to_string)
            })
    };
    models_verdict(identifier, &ids, alias.as_deref())
}

/// Pure S4.2 verdict: the id first, then the alias it is served under, and
/// otherwise a failure that lists every identifier the server does report.
fn models_verdict(identifier: &str, ids: &[String], alias: Option<&str>) -> Probe {
    if ids.iter().any(|id| id == identifier) {
        Probe::pass("models", format!("{identifier} is served"))
    } else if let Some(alias) = alias.filter(|alias| ids.iter().any(|id| id == *alias)) {
        Probe::pass("models", format!("{identifier} is served as {alias}"))
    } else {
        Probe::fail(
            "models",
            format!("{identifier} is not served; available: {}", ids.join(", ")),
        )
    }
}

/// S5: optional capabilities are reported, never exercised. Each slot names the
/// registered model that would serve it, or says there is none; nothing here
/// loads, unloads or reconfigures a model, and none of it can fail a run.
fn capability_probes(config: &Config) -> Vec<Probe> {
    let ids = match catalog::fetch(config) {
        Ok(entries) => model_ids(&entries),
        Err(err) => {
            let reason = format!("could not read the model list: {}", first_line(&err));
            return CAPABILITIES
                .iter()
                .map(|&kind| Probe::skip(kind, reason.clone()))
                .collect();
        }
    };
    CAPABILITIES
        .iter()
        .map(|&kind| capability_probe(kind, &ids))
        .collect()
}

/// Every model id the server serves, in the order it listed them.
fn model_ids(entries: &[Value]) -> Vec<String> {
    entries
        .iter()
        .filter_map(|entry| entry.get("id").and_then(Value::as_str).map(str::to_string))
        .collect()
}

/// Pure S5 verdict for one capability: always a skip, naming what it found.
fn capability_probe(kind: &'static str, ids: &[String]) -> Probe {
    match ids.iter().find(|id| capability_matches(kind, id)) {
        Some(id) => Probe::skip(
            kind,
            format!("{kind} model {id} is registered; not exercised, the harness never loads one"),
        ),
        None => Probe::skip(kind, format!("no {kind} model registered")),
    }
}

/// The id substrings that mark a model as serving one optional capability.
fn capability_matches(kind: &str, id: &str) -> bool {
    let id = id.to_ascii_lowercase();
    let needles: &[&str] = match kind {
        "embeddings" => &["embed", "bge", "e5", "gte"],
        "vision" => &["vision", "llava", "vlm", "-vl"],
        "audio" => &["audio", "whisper", "tts", "parakeet", "speech"],
        _ => &[],
    };
    needles.iter().any(|needle| id.contains(needle))
}

/// Name every pid with its listening port; when lsof could not run, fall back
/// to `pgrep -l` and name the command instead of the port.
fn describe_processes(pids: &[String], ports_by_pid: Option<&HashMap<String, u16>>) -> String {
    match ports_by_pid {
        Some(ports) => pids
            .iter()
            .map(|pid| match ports.get(pid) {
                Some(port) => format!("pid {pid} (port {port})"),
                None => format!("pid {pid} (no listening port)"),
            })
            .collect::<Vec<_>>()
            .join(", "),
        None => {
            let names = pgrep_names();
            pids.iter()
                .map(|pid| {
                    let name = names.get(pid).map(String::as_str).unwrap_or("omlx-server");
                    format!("pid {pid} ({name})")
                })
                .collect::<Vec<_>>()
                .join(", ")
        }
    }
}

/// Every `omlx-server` process on the host: one pid per non-empty pgrep line.
/// pgrep exits 1 with no match, which is an empty list, not an error. The
/// tool resolves through `PATH` first, then `/usr/bin/pgrep`; when neither
/// exists the run fails with an explicit message instead of reporting an
/// empty list that would read as "no server".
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

/// Listening ports of the counted pids, from one lsof pass filtered by pid.
/// `None` means lsof could not run or could not be resolved (PATH first,
/// then `/usr/sbin/lsof`), which triggers the pgrep -l fallback for naming;
/// the JSON `ports` list is then empty.
fn listening_ports(pids: &[String]) -> Option<HashMap<String, u16>> {
    let lsof = tools::resolve("lsof", "/usr/sbin/lsof")?;
    let output = Command::new(lsof)
        .args(["-nP", "-iTCP", "-sTCP:LISTEN"])
        .output()
        .ok()?;
    Some(ports_from_lsof(
        &String::from_utf8_lossy(&output.stdout),
        pids,
    ))
}

/// Pure parse of `lsof -nP -iTCP -sTCP:LISTEN` output: the first listening
/// port per pid, only for pids in `pids`.
fn ports_from_lsof(text: &str, pids: &[String]) -> HashMap<String, u16> {
    let mut ports = HashMap::new();
    for line in text.lines() {
        if line.starts_with("COMMAND") {
            continue;
        }
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 9 || !pids.iter().any(|pid| *pid == fields[1]) {
            continue;
        }
        // NAME is `127.0.0.1:8000`, with a possible ` (LISTEN)` suffix.
        let name = fields[8..].join(" ");
        let address = name.split_whitespace().next().unwrap_or("");
        if let Some(port) = address
            .rsplit(':')
            .next()
            .and_then(|port| port.parse::<u16>().ok())
        {
            ports.entry(fields[1].to_string()).or_insert(port);
        }
    }
    ports
}

/// `pgrep -l omlx-server` as pid → command name, for the lsof fallback.
/// Resolved like `server_pids`: PATH first, then `/usr/bin/pgrep`; an
/// unresolvable tool yields no names, the same as a failed run.
fn pgrep_names() -> HashMap<String, String> {
    let Some(pgrep) = tools::resolve("pgrep", "/usr/bin/pgrep") else {
        return HashMap::new();
    };
    Command::new(pgrep)
        .args(["-l", "omlx-server"])
        .output()
        .map(|output| {
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .filter_map(|line| {
                    let mut parts = line.split_whitespace();
                    let pid = parts.next()?.to_string();
                    let name = parts.collect::<Vec<_>>().join(" ");
                    if name.is_empty() {
                        None
                    } else {
                        Some((pid, name))
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Does the configured base URL answer? Any HTTP head from it counts, even a
/// 401: the point is reachability, not permission.
fn base_url_answers(config: &Config) -> bool {
    let path = config.endpoint.joined(&config.paths.models);
    let request = Request {
        method: "GET",
        path: &path,
        api_key: config.api_key.as_deref(),
        body: None,
        content_type: None,
    };
    http::open(&config.endpoint, &request).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_answering_server_is_ready() {
        assert_eq!(preflight_exit(1, true, false), 0);
        assert_eq!(preflight_exit(1, true, true), 0);
    }

    #[test]
    fn no_process_is_informational_exit_2() {
        assert_eq!(preflight_exit(0, false, false), 2);
        // The count decides first: nothing to test even if something answers.
        assert_eq!(preflight_exit(0, true, false), 2);
    }

    #[test]
    fn a_process_that_does_not_answer_is_no_server() {
        assert_eq!(preflight_exit(1, false, false), 2);
    }

    #[test]
    fn require_server_upgrades_no_server_to_failure() {
        assert_eq!(preflight_exit(0, false, true), 1);
        assert_eq!(preflight_exit(1, false, true), 1);
    }

    #[test]
    fn more_than_one_process_is_always_three() {
        assert_eq!(preflight_exit(2, false, false), 3);
        // No flag can suppress the multiple-servers condition.
        assert_eq!(preflight_exit(2, true, true), 3);
        assert_eq!(preflight_exit(3, true, false), 3);
    }

    #[test]
    fn parses_listening_ports_for_the_named_pids_only() {
        let lsof = "COMMAND     PID USER   FD   TYPE DEVICE SIZE/OFF NODE NAME\n\
                    python3   22922 javitxy   20u  IPv4 0x0       0t0  TCP 127.0.0.1:8000 (LISTEN)\n\
                    sh          4242 javitxy    3u  IPv4 0x0       0t0  TCP *:49161 (LISTEN)\n";
        let ports = ports_from_lsof(lsof, &["4242".to_string()]);
        assert_eq!(ports.get("4242"), Some(&49161));
        // A real server outside the counted set must not leak into the ports.
        assert_eq!(ports.get("22922"), None);
    }

    #[test]
    fn health_passes_with_any_loaded_model_count_and_ok_pressure() {
        let one = health_verdict("0.8.6rc1", 1, Some("ok"));
        assert_eq!(one.status, "pass");
        assert!(one.reason.contains("0.8.6rc1"), "{}", one.reason);
        assert!(one.reason.contains("1 model loaded"), "{}", one.reason);
        assert!(one.reason.contains("memory pressure ok"), "{}", one.reason);
        // A primary plus embeddings and audio is normal, never a failure.
        let many = health_verdict("0.8.6rc1", 3, Some("ok"));
        assert_eq!(many.status, "pass");
        assert!(many.reason.contains("3 models loaded"), "{}", many.reason);
    }

    #[test]
    fn health_fails_on_zero_models_a_missing_version_or_bad_pressure() {
        let empty = health_verdict("0.8.6rc1", 0, Some("ok"));
        assert_eq!(empty.status, "fail");
        assert!(empty.reason.contains("0 models loaded"), "{}", empty.reason);
        let unversioned = health_verdict(VERSION_UNKNOWN, 1, Some("ok"));
        assert_eq!(unversioned.status, "fail");
        assert!(
            unversioned.reason.contains("no version"),
            "{}",
            unversioned.reason
        );
        for level in ["soft", "hard"] {
            let guarded = health_verdict("0.8.6rc1", 2, Some(level));
            assert_eq!(guarded.status, "fail");
            assert!(guarded.reason.contains(level), "{}", guarded.reason);
            assert!(
                guarded.reason.contains("admission is at risk"),
                "{}",
                guarded.reason
            );
        }
        let unreported = health_verdict("0.8.6rc1", 1, None);
        assert_eq!(unreported.status, "fail");
        assert!(
            unreported.reason.contains("no memory pressure level"),
            "{}",
            unreported.reason
        );
    }

    #[test]
    fn chat_needs_content_and_both_usage_counters() {
        let answered = json!({
            "model": "fake-small",
            "choices": [{"message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 14, "completion_tokens": 8},
        });
        let pass = chat_verdict("fake-small", &answered);
        assert_eq!(pass.status, "pass");
        assert!(pass.reason.contains("fake-small"), "{}", pass.reason);
        assert!(pass.reason.contains("14 prompt"), "{}", pass.reason);
        assert!(pass.reason.contains("8 completion"), "{}", pass.reason);

        let null_content = json!({
            "choices": [{"message": {"content": null}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 14, "completion_tokens": 8},
        });
        let null = chat_verdict("fake-small", &null_content);
        assert_eq!(null.status, "fail");
        assert!(null.reason.contains("non-null content"), "{}", null.reason);
        assert!(null.reason.contains("content null"), "{}", null.reason);

        let no_usage = json!({"choices": [{"message": {"content": "ok"}}]});
        let missing = chat_verdict("fake-small", &no_usage);
        assert_eq!(missing.status, "fail");
        assert!(
            missing.reason.contains("usage.prompt_tokens"),
            "{}",
            missing.reason
        );
        assert!(
            missing.reason.contains("usage.completion_tokens"),
            "{}",
            missing.reason
        );
        assert!(
            missing.reason.contains("usage absent"),
            "{}",
            missing.reason
        );
    }

    #[test]
    fn stream_needs_a_delta_before_the_usage_block() {
        let mut good = StreamShape::default();
        absorb_event(&mut good, r#"{"choices":[{"delta":{"content":"Ho"}}]}"#);
        absorb_event(&mut good, r#"{"choices":[{"delta":{"content":"la"}}]}"#);
        absorb_event(
            &mut good,
            r#"{"choices":[],"usage":{"prompt_tokens":14,"completion_tokens":8}}"#,
        );
        absorb_event(&mut good, "[DONE]");
        let pass = stream_verdict("fake-small", &good);
        assert_eq!(pass.status, "pass");
        assert!(
            pass.reason.contains("2 content deltas then usage"),
            "{}",
            pass.reason
        );
        assert!(
            pass.reason.contains("14 prompt + 8 completion tokens"),
            "{}",
            pass.reason
        );

        // Deltas but no terminal usage block.
        let mut unaccounted = StreamShape::default();
        absorb_event(
            &mut unaccounted,
            r#"{"choices":[{"delta":{"content":"Ho"}}]}"#,
        );
        let no_usage = stream_verdict("fake-small", &unaccounted);
        assert_eq!(no_usage.status, "fail");
        assert!(
            no_usage.reason.contains("no final usage block"),
            "{}",
            no_usage.reason
        );

        // The usage block alone is not a stream.
        let mut usage_only = StreamShape::default();
        absorb_event(
            &mut usage_only,
            r#"{"choices":[],"usage":{"prompt_tokens":1}}"#,
        );
        let no_delta = stream_verdict("fake-small", &usage_only);
        assert_eq!(no_delta.status, "fail");
        assert!(
            no_delta.reason.contains("no content delta"),
            "{}",
            no_delta.reason
        );

        let nothing = stream_verdict("fake-small", &StreamShape::default());
        assert_eq!(nothing.status, "fail");
        assert!(
            nothing.reason.contains("no SSE events"),
            "{}",
            nothing.reason
        );
    }

    #[test]
    fn tools_need_a_structured_call_with_json_arguments() {
        let called = json!({
            "choices": [{
                "message": {"role": "assistant", "content": null, "tool_calls": [{
                    "id": "call_1",
                    "type": "function",
                    "function": {"name": "omlx_e2e_clock", "arguments": "{\"city\":\"Madrid\"}"},
                }]},
                "finish_reason": "tool_calls",
            }],
        });
        let pass = tools_verdict("fake-small", &called);
        assert_eq!(pass.status, "pass");
        assert!(pass.reason.contains("omlx_e2e_clock"), "{}", pass.reason);
        assert!(pass.reason.contains("Madrid"), "{}", pass.reason);
        assert!(
            pass.reason.contains("finish_reason tool_calls"),
            "{}",
            pass.reason
        );

        let plain = json!({
            "choices": [{"message": {"content": "Madrid"}, "finish_reason": "stop"}],
        });
        let absent = tools_verdict("fake-small", &plain);
        assert_eq!(absent.status, "fail");
        assert!(
            absent.reason.contains("finish_reason stop"),
            "{}",
            absent.reason
        );
        assert!(
            absent.reason.contains("no tool_calls entry"),
            "{}",
            absent.reason
        );

        let malformed = json!({
            "choices": [{
                "message": {"tool_calls": [{"function": {"name": "omlx_e2e_clock", "arguments": "no-es-json"}}]},
                "finish_reason": "tool_calls",
            }],
        });
        let broken = tools_verdict("fake-small", &malformed);
        assert_eq!(broken.status, "fail");
        assert!(broken.reason.contains("not JSON"), "{}", broken.reason);
        assert!(broken.reason.contains("no-es-json"), "{}", broken.reason);
    }

    #[test]
    fn models_match_the_id_then_the_alias_then_list_what_is_served() {
        let ids = vec!["fake-small".to_string(), "fake-vision".to_string()];
        let direct = models_verdict("fake-small", &ids, None);
        assert_eq!(direct.status, "pass");
        assert!(direct.reason.contains("fake-small"), "{}", direct.reason);
        let aliased = models_verdict("Qwen4", &ids, Some("fake-small"));
        assert_eq!(aliased.status, "pass");
        assert!(aliased.reason.contains("fake-small"), "{}", aliased.reason);
        let miss = models_verdict("ghost", &ids, Some("other"));
        assert_eq!(miss.status, "fail");
        assert!(miss.reason.contains("ghost"), "{}", miss.reason);
        assert!(
            miss.reason.contains("fake-small, fake-vision"),
            "{}",
            miss.reason
        );
    }

    #[test]
    fn profiles_decide_which_probes_run() {
        for name in ["health", "models", "chat"] {
            assert!(Profile::Quick.includes(name), "{name}");
        }
        for name in ["stream", "tools", "admission"] {
            assert!(!Profile::Quick.includes(name), "{name}");
            assert!(Profile::Full.includes(name), "{name}");
        }
        assert_eq!(Profile::parse("quick"), Some(Profile::Quick));
        assert_eq!(Profile::parse("full"), Some(Profile::Full));
        assert_eq!(Profile::parse("huge"), None);
    }

    #[test]
    fn admission_prompt_is_sized_by_tokenize_and_falls_back_honestly() {
        // Ten-token seed: six repeats reach sixty tokens exactly.
        let (prompt, expected, calibrated) = plan_prompt(60, Some(10));
        assert_eq!(expected, 60);
        assert!(calibrated);
        assert_eq!(prompt.matches("ten").count(), 6);
        // A partial repeat overshoots once, never twice.
        assert_eq!(plan_prompt(65, Some(10)).1, 70);
        // Without a usable count the fallback assumes four characters per token.
        let (prompt, expected, calibrated) = plan_prompt(80, None);
        assert!(!calibrated);
        assert_eq!(expected, 80);
        assert!(prompt.len() >= 80 * 4, "{}", prompt.len());
        // A zero count is as unusable as no count.
        assert!(!plan_prompt(80, Some(0)).2);
    }

    #[test]
    fn admission_passes_a_sized_prompt_and_reports_ttft_and_reuse() {
        let answered = json!({"usage": {"prompt_tokens": 60, "completion_tokens": 8,
            "prompt_tokens_details": {"cached_tokens": 30}, "time_to_first_token": 0.33}});
        let pass = admission_verdict(
            "fake-small",
            60,
            true,
            200,
            answered.to_string().as_bytes(),
            Some(1.5),
        );
        assert_eq!(pass.status, "pass");
        assert!(
            pass.reason.contains("the 60-token prompt"),
            "{}",
            pass.reason
        );
        assert!(
            pass.reason.contains("sized by /tokenize"),
            "{}",
            pass.reason
        );
        // The server's own timing wins over our wall clock.
        assert!(pass.reason.contains("ttft 0.33s"), "{}", pass.reason);
        assert!(
            pass.reason.contains("reused 30 of 60 tokens"),
            "{}",
            pass.reason
        );

        // Unreported reuse and an uncalibrated size are said, not invented.
        let plain = admission_verdict(
            "fake-small",
            60,
            false,
            200,
            br#"{"usage": {"prompt_tokens": 60}}"#,
            Some(1.5),
        );
        assert_eq!(plain.status, "pass");
        assert!(
            plain.reason.contains("no usable /tokenize"),
            "{}",
            plain.reason
        );
        assert!(plain.reason.contains("ttft 1.50s"), "{}", plain.reason);
        assert!(
            plain.reason.contains("reused tokens not reported"),
            "{}",
            plain.reason
        );
    }

    #[test]
    fn admission_quotes_the_guard_numbers_when_it_rejects() {
        let guarded = json!({"error": {"message": "oMLX prefill memory guard rejected this prompt (KV+SDPA 2.24 MB; prefill limit 46.02 GB, below current 46.73 GB)"}});
        let rejected = admission_verdict(
            "fake-small",
            8000,
            true,
            400,
            guarded.to_string().as_bytes(),
            Some(0.2),
        );
        assert_eq!(rejected.status, "fail");
        assert!(
            rejected.reason.contains("prefill memory guard rejected"),
            "{}",
            rejected.reason
        );
        assert!(
            rejected.reason.contains("KV+SDPA 2.24 MB"),
            "{}",
            rejected.reason
        );
        assert!(
            rejected.reason.contains("prefill limit 46.02 GB"),
            "{}",
            rejected.reason
        );

        // Any other 400 is a plain upstream failure, not a guard verdict.
        let other = admission_verdict(
            "fake-small",
            60,
            true,
            400,
            br#"{"error": {"message": "bad model"}}"#,
            Some(0.2),
        );
        assert_eq!(other.status, "fail");
        assert!(
            other.reason.contains("upstream returned 400: bad model"),
            "{}",
            other.reason
        );

        // A 200 with an unreadable body fails instead of passing blind.
        let garbled = admission_verdict("fake-small", 60, true, 200, b"not json", None);
        assert_eq!(garbled.status, "fail");
        assert!(garbled.reason.contains("unreadable"), "{}", garbled.reason);
    }

    #[test]
    fn tokenize_counts_every_shape_the_server_may_answer() {
        assert_eq!(token_count(&json!({"count": 12})), Some(12));
        assert_eq!(token_count(&json!({"n_tokens": 7})), Some(7));
        assert_eq!(token_count(&json!({"tokens": [1, 2, 3]})), Some(3));
        assert_eq!(token_count(&json!({"count": 0})), None);
        assert_eq!(token_count(&json!({"nothing": true})), None);
    }

    #[test]
    fn capabilities_are_named_and_never_a_failure() {
        let ids = vec![
            "fake-small".to_string(),
            "fake-embed".to_string(),
            "fake-tts".to_string(),
        ];
        let embeddings = capability_probe("embeddings", &ids);
        assert_eq!(embeddings.status, "skip");
        assert!(
            embeddings.reason.contains("fake-embed"),
            "{}",
            embeddings.reason
        );
        let audio = capability_probe("audio", &ids);
        assert!(audio.reason.contains("fake-tts"), "{}", audio.reason);
        // Nothing registered is still a skip, never a failure.
        for kind in CAPABILITIES {
            let missing = capability_probe(kind, &[]);
            assert_eq!(missing.status, "skip");
            assert_eq!(missing.reason, format!("no {kind} model registered"));
        }
    }

    #[test]
    fn capability_report_names_the_registered_models_per_capability() {
        let entries = vec![
            json!({"id": "fake-small"}),
            json!({"id": "fake-embed"}),
            json!({"id": "fake-tts"}),
        ];
        let report = capability_report(&entries);
        let caps = report
            .get("capabilities")
            .and_then(Value::as_object)
            .expect("capabilities object");
        // One entry per optional capability plus the rerank line, no more.
        assert_eq!(caps.len(), CAPABILITIES.len() + 1);
        let embeddings = caps.get("embeddings").expect("embeddings entry");
        assert_eq!(embeddings["supported"], json!(true));
        assert_eq!(embeddings["model"], json!("fake-embed"));
        let audio = caps.get("audio").expect("audio entry");
        assert_eq!(audio["supported"], json!(true));
        assert_eq!(audio["model"], json!("fake-tts"));
        // Nothing registered is an honest false with a null model.
        let vision = caps.get("vision").expect("vision entry");
        assert_eq!(vision["supported"], json!(false));
        assert_eq!(vision["model"], json!(null));
        // No reranker listed here either.
        let rerank = caps.get("rerank").expect("rerank entry");
        assert_eq!(rerank["supported"], json!(false));
        assert_eq!(rerank["model"], json!(null));
    }

    #[test]
    fn capability_report_agrees_with_the_probe_verdicts() {
        // The report and the e2e capability probes must never disagree:
        // the same needles mark the same model for the same capability.
        let entries = vec![
            json!({"id": "fake-small"}),
            json!({"id": "fake-embed"}),
            json!({"id": "fake-vision"}),
            json!({"id": "fake-tts"}),
            json!({"id": "Qwen3-Reranker-0.6B", "model_type": "reranker"}),
        ];
        let ids = model_ids(&entries);
        let report = capability_report(&entries);
        let caps = report["capabilities"]
            .as_object()
            .expect("capabilities object");
        for &kind in &CAPABILITIES {
            let entry = caps.get(kind).unwrap_or_else(|| panic!("{kind} entry"));
            let expected = ids.iter().find(|id| capability_matches(kind, id)).cloned();
            assert_eq!(
                entry["supported"],
                json!(expected.is_some()),
                "{kind} support must match capability_matches"
            );
            assert_eq!(entry["model"], json!(expected), "{kind} model must match");
        }
        // The rerank entry must match the e2e rerank probe's own pick.
        let rerank = caps.get("rerank").unwrap_or_else(|| panic!("rerank entry"));
        let expected = rerank_model_from_list(&entries);
        assert_eq!(
            rerank["supported"],
            json!(expected.is_some()),
            "rerank support must match rerank_model_from_list"
        );
        assert_eq!(rerank["model"], json!(expected), "rerank model must match");
    }

    /// T2 (omlx-proxy-rerank): the capabilities report must carry a `rerank`
    /// entry with the same {supported, model} shape, picked by the same
    /// needle the e2e rerank probe uses.
    #[test]
    fn capability_report_includes_a_rerank_entry() {
        let entries = vec![
            json!({"id": "fake-small"}),
            json!({"id": "Qwen3-Reranker-0.6B"}),
        ];
        let report = capability_report(&entries);
        let rerank = report["capabilities"]["rerank"]
            .as_object()
            .expect("a rerank entry with the same {supported, model} shape");
        assert_eq!(rerank["supported"], json!(true));
        assert_eq!(rerank["model"], json!("Qwen3-Reranker-0.6B"));
    }

    /// T2: the rerank entry believes the `model_type` field over a name
    /// guess, exactly like the e2e rerank probe's pick, and stays honestly
    /// false when nothing listed is a reranker.
    #[test]
    fn capability_report_rerank_believes_the_type_then_the_needle() {
        // The type field alone is enough, even without the id needle.
        let typed = vec![json!({"id": "cross-encoder", "model_type": "reranker"})];
        let rerank = &capability_report(&typed)["capabilities"]["rerank"];
        assert_eq!(rerank["supported"], json!(true));
        assert_eq!(rerank["model"], json!("cross-encoder"));
        // The id needle alone is enough too.
        let by_id = vec![json!({"id": "bge-reranker-v2-m3"})];
        let rerank = &capability_report(&by_id)["capabilities"]["rerank"];
        assert_eq!(rerank["supported"], json!(true));
        assert_eq!(rerank["model"], json!("bge-reranker-v2-m3"));
        // Nothing listed is a reranker: honest false, null model.
        let none = vec![json!({"id": "qwen4", "model_type": "vlm"})];
        let rerank = &capability_report(&none)["capabilities"]["rerank"];
        assert_eq!(rerank["supported"], json!(false));
        assert_eq!(rerank["model"], json!(null));
    }

    #[test]
    fn capability_report_with_no_models_is_honest() {
        let report = capability_report(&[]);
        let caps = report["capabilities"]
            .as_object()
            .expect("capabilities object");
        for kind in CAPABILITIES {
            assert_eq!(caps[kind]["supported"], json!(false), "{kind}");
            assert_eq!(caps[kind]["model"], json!(null), "{kind}");
        }
        assert_eq!(caps["rerank"]["supported"], json!(false));
        assert_eq!(caps["rerank"]["model"], json!(null));
    }

    #[test]
    fn rerank_verdict_passes_non_empty_ordered_scores() {
        let answered = json!({
            "id": "rerank-test",
            "results": [
                {"index": 0, "relevance_score": 0.99, "document": {"text": "Paris is the capital of France."}},
                {"index": 1, "relevance_score": 0.11, "document": {"text": "Lyon is a city in France."}},
                {"index": 2, "relevance_score": 0.0001, "document": {"text": "Bananas are yellow."}},
            ],
            "model": "Qwen3-Reranker-0.6B",
        });
        let pass = rerank_verdict("Qwen3-Reranker-0.6B", &answered);
        assert_eq!(pass.status, "pass");
        assert!(
            pass.reason.contains("Qwen3-Reranker-0.6B"),
            "{}",
            pass.reason
        );
        assert!(pass.reason.contains("3 results"), "{}", pass.reason);
        assert!(
            pass.reason.contains("top relevance_score 0.990"),
            "{}",
            pass.reason
        );
    }

    #[test]
    fn rerank_verdict_fails_on_empty_missing_unscored_or_unordered_results() {
        // An empty `results` array is not coverage.
        let empty = rerank_verdict("fake-reranker", &json!({"results": []}));
        assert_eq!(empty.status, "fail");
        assert!(empty.reason.contains("no results"), "{}", empty.reason);
        // A missing `results` key fails the same way, quoting the answer.
        let missing = rerank_verdict("fake-reranker", &json!({"id": "rerank-x"}));
        assert_eq!(missing.status, "fail");
        assert!(missing.reason.contains("no results"), "{}", missing.reason);
        // A result without a numeric score fails, naming the position.
        let unscored = rerank_verdict(
            "fake-reranker",
            &json!({"results": [{"index": 0, "document": {"text": "x"}}]}),
        );
        assert_eq!(unscored.status, "fail");
        assert!(
            unscored
                .reason
                .contains("result 0 carries no relevance_score"),
            "{}",
            unscored.reason
        );
        // Scores in the wrong order fail, quoting the pair.
        let unordered = rerank_verdict(
            "fake-reranker",
            &json!({"results": [
                {"index": 0, "relevance_score": 0.11},
                {"index": 1, "relevance_score": 0.99},
            ]}),
        );
        assert_eq!(unordered.status, "fail");
        assert!(
            unordered.reason.contains("not ordered"),
            "{}",
            unordered.reason
        );
    }

    #[test]
    fn reranker_ids_are_named_by_the_rerank_needle() {
        assert!(is_reranker_id("Qwen3-Reranker-0.6B"));
        assert!(is_reranker_id("bge-reranker-v2-m3"));
        assert!(!is_reranker_id("qwen4"));
        assert!(!is_reranker_id("Qwen3-Embedding-8B"));
    }

    #[test]
    fn rerank_model_pick_falls_back_to_the_listed_reranker() {
        let entries = vec![
            json!({"id": "qwen4", "model_type": "vlm"}),
            json!({"id": "Qwen3-Reranker-0.6B", "model_type": "reranker"}),
        ];
        assert_eq!(
            rerank_model_from_list(&entries).as_deref(),
            Some("Qwen3-Reranker-0.6B")
        );
        // The type field alone is enough, even without the id needle.
        let typed = vec![json!({"id": "cross-encoder", "model_type": "reranker"})];
        assert_eq!(
            rerank_model_from_list(&typed).as_deref(),
            Some("cross-encoder")
        );
        // Nothing listed is a reranker: None, which the probe turns into a
        // skip, never a failure.
        let none = vec![json!({"id": "qwen4", "model_type": "vlm"})];
        assert_eq!(rerank_model_from_list(&none), None);
        assert_eq!(rerank_model_from_list(&[]), None);
    }

    #[test]
    fn probes_that_cannot_run_say_why_without_pretending() {
        let skipped = skipped_before_run(2);
        assert_eq!(skipped.len(), PROBES.len() + CAPABILITIES.len());
        for probe in &skipped {
            assert_eq!(probe.status, "skip");
            assert_eq!(
                probe.reason, "not run: no server to probe",
                "{}",
                probe.name
            );
        }
        assert_eq!(
            skipped_before_run(3)[0].reason,
            "not run: more than one omlx-server process"
        );
    }
}

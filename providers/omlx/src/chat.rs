//! `omlx-client chat`: one prompt from the terminal, with real control over
//! reasoning and sampling, and the server's own usage numbers.

use std::io::{self, IsTerminal, Read, Write};

use serde_json::{json, Map, Value};

use crate::catalog;
use crate::config;
use crate::context_cap;
use crate::http::{self, Request};
use crate::sse;

/// Bound on the whole-body fallback in `stream_answer_to`: the buffer kept
/// while waiting for the first SSE event. Two bounds exist on purpose and
/// guard different paths: `http.rs`'s `MAX_RESPONSE_BYTES` caps the
/// deliberate whole-body reads (`read_to_vec`, used by `chat --json`, `e2e`,
/// `stats`), while this one caps the *accidental* buffering of a server that
/// ignores `stream: true` — a path that drives `read_body` through its own
/// sink, so `http.rs`'s cap never applies here. Same 256 MB value: a
/// legitimate non-streamed answer is orders of magnitude smaller, and one
/// shared number keeps the two paths in agreement.
const MAX_FALLBACK_BYTES: usize = 256 * 1024 * 1024;

const USAGE: &str = "\
usage: omlx-client chat [flags] <prompt...>

model:
    -m, --model <ID>            model to use (default: config, else first served)
    -s, --system <TEXT>         system prompt
        --system-file <PATH>    read the system prompt from a file

reasoning (OMLX: reasoning_effort, thinking_budget, enable_thinking):
        --reasoning-effort <S>  effort level, passed through to the server
        --thinking-budget <N>   token budget for thinking
        --no-thinking           disable thinking for this request

sampling:
        --max-tokens <N>        maximum tokens to generate
        --temperature <F>       sampling temperature
        --top-p <F>             nucleus sampling
        --top-k <N>             top-k sampling
        --seed <N>              deterministic sampling seed
        --stop <TEXT>           stop sequence, repeatable

priority (reserved for a future scheduler, carried through inert):
        --priority <N>          integer 0-9, sent as the `priority` body
                                field; the proxy forwards it unchanged and
                                never uses it for scheduling yet

prompt:
    <prompt...>                 words are joined; no prompt reads stdin
    -                           read the prompt from stdin explicitly

output:
        --no-stream             wait for the whole answer
        --json                  print the raw upstream JSON (implies --no-stream)
        --envelope              print one JSON object with model, text and usage
                                for agents (implies --no-stream)
        --stats                 print token usage and speed to stderr
    -h, --help
";

#[derive(Debug)]
struct Options {
    model: Option<String>,
    system: Option<String>,
    system_file: Option<String>,
    envelope: bool,
    stream: bool,
    raw: bool,
    stats: bool,
    prompt: Vec<String>,
    priority: Option<i64>,
    params: Map<String, Value>,
}

pub fn run(args: &[String]) -> Result<(), String> {
    let options = parse(args)?;

    let prompt = match resolve_prompt(&options.prompt)? {
        Some(prompt) => prompt,
        None => return Err(format!("missing prompt\n{USAGE}")),
    };

    let config = config::resolve()?;
    let model = match options.model.clone().or_else(|| config.model.clone()) {
        Some(model) => model,
        None => catalog::first_id(&config)?,
    };

    let system = match (&options.system, &options.system_file) {
        (Some(text), _) => Some(text.clone()),
        (None, Some(path)) => Some(
            std::fs::read_to_string(path)
                .map_err(|err| format!("cannot read --system-file {path}: {err}"))?,
        ),
        (None, None) => None,
    };

    let body = request_body(&options, &model, &prompt, system.as_deref());
    // The per-model context cap: an over-cap prompt is refused before the
    // request is sent, and max_tokens is clamped to the remaining context
    // (chars/4 estimate over the serialized body, documented in the README).
    let body = apply_context_cap(&model, body)?;
    let path = config.endpoint.joined(&config.paths.chat);
    let request = Request {
        method: "POST",
        path: &path,
        api_key: config.api_key.as_deref(),
        body: Some(body.as_bytes()),
        content_type: Some("application/json"),
    };

    let mut connection = http::open(&config.endpoint, &request)?;
    if connection.head.status != 200 {
        let body = connection.read_to_vec()?;
        return Err(http::upstream_error(connection.head.status, &body));
    }

    if options.stream {
        let usage = stream_answer(&mut connection, &mut io::stdout())?;
        if options.stats {
            print_stats(usage.as_ref());
        }
        Ok(())
    } else {
        let body = connection.read_to_vec()?;
        let value: Value = serde_json::from_slice(&body)
            .map_err(|err| format!("invalid JSON from upstream: {err}"))?;
        if options.envelope {
            println!("{}", envelope_of(&value));
        } else if options.raw {
            println!("{}", String::from_utf8_lossy(&body).trim());
        } else {
            match value
                .pointer("/choices/0/message/content")
                .and_then(Value::as_str)
            {
                Some(text) => println!("{text}"),
                None => println!("{value}"),
            }
        }
        if options.stats {
            print_stats(value.get("usage"));
        }
        Ok(())
    }
}

/// The serialized request body `run` sends: model, messages, the stream flag,
/// the sampling and reasoning params, and the stream usage request. Split out
/// so the context cap is applied to the exact bytes the client would send.
fn request_body(options: &Options, model: &str, prompt: &str, system: Option<&str>) -> String {
    let mut messages: Vec<Value> = Vec::new();
    if let Some(system) = system {
        messages.push(json!({"role": "system", "content": system}));
    }
    messages.push(json!({"role": "user", "content": prompt}));

    let mut payload = Map::new();
    payload.insert("model".to_string(), Value::String(model.to_string()));
    payload.insert("messages".to_string(), Value::Array(messages));
    payload.insert("stream".to_string(), Value::Bool(options.stream));
    // The client-supplied scheduling hint (ODD gateway-control-dashboard T3,
    // S1/S8): reserved for a future scheduler, carried through inert. The
    // field rides only when the flag is supplied, so an absent flag leaves
    // the body byte-identical to a request without the option.
    if let Some(priority) = options.priority {
        payload.insert("priority".to_string(), json!(priority));
    }
    for (key, value) in &options.params {
        payload.insert(key.clone(), value.clone());
    }
    if options.stream && options.stats {
        // Without this, the server does not report usage on a streamed answer.
        payload.insert("stream_options".to_string(), json!({"include_usage": true}));
    }
    Value::Object(payload).to_string()
}

/// Apply the per-model context cap to a serialized request body: an over-cap
/// prompt is refused before any request is built (the caller propagates the
/// error with `?`, so nothing is forwarded), and a `max_tokens` past the
/// remaining context is clamped to it. Uncapped models come back untouched.
fn apply_context_cap(model: &str, body: String) -> Result<String, String> {
    let Some(cap) = context_cap::cap_for(model) else {
        return Ok(body);
    };
    let estimate = context_cap::prompt_estimate(body.as_bytes());
    if estimate > cap {
        return Err(context_cap::over_cap_message(model, cap, estimate));
    }
    match context_cap::clamp_body_max_tokens(body.as_bytes(), cap, estimate) {
        Some(clamped) => String::from_utf8(clamped)
            .map_err(|err| format!("cannot re-serialize the clamped request: {err}")),
        None => Ok(body),
    }
}

fn parse(args: &[String]) -> Result<Options, String> {
    let mut options = Options {
        model: None,
        system: None,
        system_file: None,
        envelope: false,
        stream: true,
        raw: false,
        stats: false,
        prompt: Vec::new(),
        priority: None,
        params: Map::new(),
    };
    let mut stops: Vec<Value> = Vec::new();

    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        match arg {
            "-m" | "--model" => options.model = Some(take(args, &mut index, arg)?),
            "-s" | "--system" => options.system = Some(take(args, &mut index, arg)?),
            "--system-file" => options.system_file = Some(take(args, &mut index, arg)?),
            "--envelope" => {
                options.envelope = true;
                options.stream = false;
            }
            "--no-stream" => options.stream = false,
            "--json" => {
                options.raw = true;
                options.stream = false;
            }
            "--stats" => options.stats = true,
            "--no-thinking" => {
                options
                    .params
                    .insert("enable_thinking".to_string(), Value::Bool(false));
            }
            "--reasoning-effort" => {
                let value = take(args, &mut index, arg)?;
                options
                    .params
                    .insert("reasoning_effort".to_string(), Value::String(value));
            }
            "--thinking-budget" => {
                let value = take(args, &mut index, arg)?;
                options
                    .params
                    .insert("thinking_budget".to_string(), number(&value, arg)?);
            }
            "--max-tokens" => {
                let value = take(args, &mut index, arg)?;
                options
                    .params
                    .insert("max_tokens".to_string(), number(&value, arg)?);
            }
            "--temperature" => {
                let value = take(args, &mut index, arg)?;
                options
                    .params
                    .insert("temperature".to_string(), number(&value, arg)?);
            }
            "--top-p" => {
                let value = take(args, &mut index, arg)?;
                options
                    .params
                    .insert("top_p".to_string(), number(&value, arg)?);
            }
            "--top-k" => {
                let value = take(args, &mut index, arg)?;
                options
                    .params
                    .insert("top_k".to_string(), number(&value, arg)?);
            }
            "--seed" => {
                let value = take(args, &mut index, arg)?;
                options
                    .params
                    .insert("seed".to_string(), number(&value, arg)?);
            }
            "--stop" => {
                let value = take(args, &mut index, arg)?;
                stops.push(Value::String(value));
            }
            "--priority" => {
                let value = take(args, &mut index, arg)?;
                options.priority = Some(priority(&value, arg)?);
            }
            "-h" | "--help" => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            // A bare dash is the prompt, not a flag: it means "read stdin".
            "-" => options.prompt.push("-".to_string()),
            other if other.starts_with('-') => {
                return Err(format!("unknown flag {other}\n{USAGE}"));
            }
            other => options.prompt.push(other.to_string()),
        }
        index += 1;
    }

    if !stops.is_empty() {
        options
            .params
            .insert("stop".to_string(), Value::Array(stops));
    }
    Ok(options)
}

/// Words from the command line, or stdin when there are none (or when the first
/// word is `-`). An agent piping a long context should not fight argv limits.
fn resolve_prompt(words: &[String]) -> Result<Option<String>, String> {
    resolve_prompt_with(words, io::stdin().is_terminal(), || {
        let mut buffer = String::new();
        io::stdin().read_to_string(&mut buffer)?;
        Ok(buffer)
    })
}

/// The prompt decision, pure: the terminal state and the stdin read are
/// injected so every branch is testable without a pipe.
fn resolve_prompt_with(
    words: &[String],
    stdin_is_terminal: bool,
    read_stdin: impl FnOnce() -> io::Result<String>,
) -> Result<Option<String>, String> {
    let wants_stdin = words.is_empty() || words.first().map(|word| word == "-").unwrap_or(false);
    if !wants_stdin {
        return Ok(Some(words.join(" ")));
    }
    if words.is_empty() && stdin_is_terminal {
        return Ok(None);
    }
    let buffer = read_stdin().map_err(|err| format!("cannot read the prompt from stdin: {err}"))?;
    let prompt = buffer.trim_end_matches('\n').to_string();
    if prompt.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(prompt))
}

/// The `--envelope` object for agents: model, text and usage, each null-safe.
fn envelope_of(value: &Value) -> Value {
    let text = value
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    json!({
        "model": value.get("model").cloned().unwrap_or(Value::Null),
        "text": text,
        "usage": value.get("usage").cloned().unwrap_or(Value::Null),
    })
}

fn take(args: &[String], index: &mut usize, flag: &str) -> Result<String, String> {
    *index += 1;
    args.get(*index)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("{flag} needs a value"))
}

/// Accept integers and decimals, but reject anything else with the flag's name
/// so the error points at the flag rather than at a JSON parser later.
fn number(raw: &str, flag: &str) -> Result<Value, String> {
    if let Ok(integer) = raw.parse::<i64>() {
        return Ok(json!(integer));
    }
    if let Ok(decimal) = raw.parse::<f64>() {
        return Ok(json!(decimal));
    }
    Err(format!("{flag} expects a number, got {raw:?}"))
}

/// The documented `--priority` range: a small integer band, reserved for a
/// future scheduler (ODD gateway-control-dashboard T3, S1/S8). The CLI is the
/// gate — the proxy forwards the field unchanged and never validates it — so
/// the range is checked here, at the only place a client-supplied value enters
/// the wire contract.
const PRIORITY_MIN: i64 = 0;
const PRIORITY_MAX: i64 = 9;

/// `--priority` accepts an integer in `PRIORITY_MIN..=PRIORITY_MAX` and
/// nothing else: a non-integer or an out-of-range value is refused with the
/// flag's name and the documented range, before any request is built.
fn priority(raw: &str, flag: &str) -> Result<i64, String> {
    let value: i64 = raw.parse().map_err(|_| {
        format!("{flag} expects an integer in {PRIORITY_MIN}-{PRIORITY_MAX}, got {raw:?}")
    })?;
    if !(PRIORITY_MIN..=PRIORITY_MAX).contains(&value) {
        return Err(format!(
            "{flag} expects an integer in {PRIORITY_MIN}-{PRIORITY_MAX}, got {value}"
        ));
    }
    Ok(value)
}

/// Print streaming deltas as they arrive; returns the usage object if the
/// upstream sent one. Falls back to a whole JSON document when the server
/// ignores `stream`.
fn stream_answer(
    connection: &mut http::Connection,
    out: &mut impl Write,
) -> Result<Option<Value>, String> {
    stream_answer_to(out, connection)
}

/// The streaming decision against an arbitrary sink, so the output behaviour
/// is testable without capturing stdout. Writes deltas as they arrive and
/// flushes each one; returns the usage object if the upstream sent one. Falls
/// back to a whole JSON document when the server ignores `stream`.
fn stream_answer_to(
    out: &mut impl Write,
    connection: &mut http::Connection,
) -> Result<Option<Value>, String> {
    stream_answer_with_cap(out, connection, MAX_FALLBACK_BYTES)
}

/// The streaming decision with the fallback cap as a parameter: the seam lets
/// the boundary be pinned at a shrunk test limit without allocating the
/// production size. Production callers pass `MAX_FALLBACK_BYTES`.
fn stream_answer_with_cap(
    out: &mut impl Write,
    connection: &mut http::Connection,
    cap: usize,
) -> Result<Option<Value>, String> {
    let mut decoder = sse::Decoder::new();
    // Whole-body fallback: while no SSE event has arrived, the body might be
    // a plain JSON document (a server that ignores `stream`), so it is kept
    // whole rather than cut at a window — a non-streamed answer is buffered
    // in full, but up to `cap` bytes plus one sentinel byte: the (cap + 1)-th
    // byte proves the body is over the limit, so an oversized body is refused
    // instead of truncated into a short answer. The first event proves the
    // server really streams; from then on nothing more is buffered.
    let mut body: Vec<u8> = Vec::new();
    let mut saw_event = false;
    let mut wrote = false;
    let mut usage: Option<Value> = None;

    connection.read_body(&mut |chunk| {
        if !saw_event {
            // Bound the fallback buffer at cap + 1 bytes: the (cap + 1)-th
            // byte is the sentinel that proves the body exceeds the limit,
            // so the read ends here with the limit named instead of growing
            // without bound or truncating into a short answer. Chunks arrive
            // whole from `read_body`, so the buffer holds at most the
            // sentinel plus the remainder of the current chunk.
            let room = cap + 1 - body.len();
            body.extend_from_slice(&chunk[..room.min(chunk.len())]);
            if body.len() > cap {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "non-streamed answer exceeds the {cap}-byte fallback limit: \
                         the server ignored stream:true; refusing to truncate the answer"
                    ),
                ));
            }
        }
        for event in decoder.push(chunk) {
            // The first event proves the server really streams: from here on
            // the fallback buffer stops growing.
            saw_event = true;
            if event.trim() == "[DONE]" {
                continue;
            }
            let value: Value = match serde_json::from_str(&event) {
                Ok(value) => value,
                Err(_) => continue,
            };
            if let Some(reported) = value.get("usage").filter(|usage| !usage.is_null()) {
                usage = Some(reported.clone());
            }
            if let Some(text) = value
                .pointer("/choices/0/delta/content")
                .and_then(Value::as_str)
            {
                if !text.is_empty() {
                    out.write_all(text.as_bytes())?;
                    out.flush()?;
                    wrote = true;
                }
            }
        }
        Ok(())
    })?;

    if wrote {
        write_out(out, b"\n")?;
        out.flush().map_err(write_error)?;
        return Ok(usage);
    }

    match serde_json::from_slice::<Value>(&body) {
        Ok(value) => {
            if let Some(reported) = value.get("usage").filter(|usage| !usage.is_null()) {
                usage = Some(reported.clone());
            }
            if let Some(text) = value
                .pointer("/choices/0/message/content")
                .and_then(Value::as_str)
            {
                write_out(out, format!("{text}\n").as_bytes())?;
            } else {
                write_out(out, format!("{value}\n").as_bytes())?;
            }
            out.flush().map_err(write_error)?;
            Ok(usage)
        }
        Err(err) => Err(format!("upstream sent no readable answer: {err}")),
    }
}

fn print_stats(usage: Option<&Value>) {
    match stats_line(usage) {
        Some(line) => eprintln!("{line}"),
        None => eprintln!("omlx-client: the server reported no usage for this request"),
    }
}

/// The one stats line, or `None` when the server reported no usage. Pure, so
/// the formatting is testable against a fixed usage struct.
fn stats_line(usage: Option<&Value>) -> Option<String> {
    let usage = usage?;
    let number = |pointer: &str| usage.pointer(pointer).and_then(Value::as_f64);
    let prompt = number("/prompt_tokens").unwrap_or(0.0);
    let completion = number("/completion_tokens").unwrap_or(0.0);
    let reasoning = number("/completion_tokens_details/reasoning_tokens").unwrap_or(0.0);

    let mut line = format!(
        "omlx-client: {prompt:.0} prompt + {completion:.0} output ({reasoning:.0} reasoning)"
    );
    // Prompt cache: how much of the prompt the server did not have to prefill.
    if let Some(cached) = number("/prompt_tokens_details/cached_tokens") {
        if prompt > 0.0 {
            line.push_str(&format!(
                " · {cached:.0} cached ({:.0}%)",
                cached / prompt * 100.0
            ));
        }
    }
    if let Some(tps) = number("/generation_tokens_per_second") {
        line.push_str(&format!(" · {tps:.1} tok/s"));
    }
    if let Some(ttft) = number("/time_to_first_token") {
        line.push_str(&format!(" · ttft {ttft:.2}s"));
    }
    if let Some(total) = number("/total_time") {
        line.push_str(&format!(" · total {total:.2}s"));
    }
    Some(line)
}

fn write_out(out: &mut impl Write, bytes: &[u8]) -> Result<(), String> {
    out.write_all(bytes).map_err(write_error)
}

fn write_error(err: io::Error) -> String {
    format!("writing output: {err}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::{BufRead, Read};
    use std::net::{Shutdown, TcpListener};

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|word| word.to_string()).collect()
    }

    // ------------------------------------------------------- flag parsing ---

    #[test]
    fn every_documented_flag_lands_in_the_right_place() {
        let options = parse(&args(&[
            "-m",
            "fake-small",
            "-s",
            "you are terse",
            "--system-file",
            "/tmp/system.md",
            "--reasoning-effort",
            "high",
            "--thinking-budget",
            "512",
            "--no-thinking",
            "--max-tokens",
            "200",
            "--temperature",
            "0.2",
            "--top-p",
            "0.9",
            "--top-k",
            "40",
            "--seed",
            "7",
            "--stop",
            "END",
            "--stop",
            "STOP",
            "--priority",
            "5",
            "--stats",
            "hola",
            "mundo",
        ]))
        .expect("the full flag set parses");

        assert_eq!(options.model.as_deref(), Some("fake-small"));
        assert_eq!(options.system.as_deref(), Some("you are terse"));
        assert_eq!(options.system_file.as_deref(), Some("/tmp/system.md"));
        assert!(options.stats);
        assert_eq!(options.priority, Some(5));
        assert!(options.stream, "streaming is the default");
        assert!(!options.raw && !options.envelope);
        assert_eq!(
            options.prompt,
            vec!["hola".to_string(), "mundo".to_string()]
        );

        let params = &options.params;
        assert_eq!(params["reasoning_effort"], json!("high"));
        assert_eq!(params["thinking_budget"], json!(512));
        assert_eq!(params["enable_thinking"], json!(false));
        assert_eq!(params["max_tokens"], json!(200));
        assert_eq!(params["temperature"], json!(0.2));
        assert_eq!(params["top_p"], json!(0.9));
        assert_eq!(params["top_k"], json!(40));
        assert_eq!(params["seed"], json!(7));
        // Repeatable --stop accumulates in the order given.
        assert_eq!(params["stop"], json!(["END", "STOP"]));
    }

    #[test]
    fn output_flags_imply_no_stream() {
        for (flag, raw, envelope) in [("--json", true, false), ("--envelope", false, true)] {
            let options = parse(&args(&[flag, "prompt"])).expect("the flag parses");
            assert!(!options.stream, "{flag} implies --no-stream");
            assert_eq!(options.raw, raw, "{flag} sets raw");
            assert_eq!(options.envelope, envelope, "{flag} sets envelope");
        }
        // --no-stream alone keeps the human answer shape.
        let options = parse(&args(&["--no-stream", "prompt"])).expect("the flag parses");
        assert!(!options.stream && !options.raw && !options.envelope);
        // The output flags combine with each other and with --stats.
        let options = parse(&args(&["--envelope", "--stats", "--no-stream", "p"])).expect("ok");
        assert!(options.envelope && options.stats && !options.stream);
    }

    #[test]
    fn an_unknown_flag_is_refused_with_the_usage() {
        let err = parse(&args(&["--bogus", "prompt"])).expect_err("unknown flag");
        assert!(err.starts_with("unknown flag --bogus\n"), "{err}");
        assert!(err.contains("usage: omlx-client chat"), "{err}");
        // A single dash is a prompt, not a flag: it never lands here.
        let options = parse(&args(&["-"])).expect("bare dash parses");
        assert_eq!(options.prompt, vec!["-".to_string()]);
    }

    #[test]
    fn a_flag_without_a_value_is_refused_naming_the_flag() {
        for flag in [
            "-m",
            "--model",
            "-s",
            "--system",
            "--system-file",
            "--reasoning-effort",
            "--thinking-budget",
            "--max-tokens",
            "--temperature",
            "--top-p",
            "--top-k",
            "--seed",
            "--stop",
            "--priority",
        ] {
            // At the end of argv: no value at all.
            let err = parse(&args(&[flag])).expect_err("{flag} needs a value");
            assert_eq!(err, format!("{flag} needs a value"), "{err}");
            // Present but empty after trimming: same refusal.
            let err = parse(&args(&[flag, "   ", "prompt"])).expect_err("empty value");
            assert_eq!(err, format!("{flag} needs a value"), "{err}");
        }
    }

    #[test]
    fn values_are_trimmed_before_they_are_used() {
        let options =
            parse(&args(&["--model", "  fake-small  ", "--stop", " END "])).expect("values parse");
        assert_eq!(options.model.as_deref(), Some("fake-small"));
        assert_eq!(options.params["stop"], json!(["END"]));
        // `take` trims every flag value, --stop included.
    }

    // ------------------------------------------------------ priority flag ---
    //
    // S1/T3 (gateway-control-dashboard): `--priority` is the client-supplied
    // scheduling hint for a future scheduler — carried through inert. The CLI
    // validates the documented range (0-9); the body carries the field only
    // when the flag is supplied, so an absent flag leaves the body
    // byte-identical to a request without the option.

    #[test]
    fn priority_lands_in_the_body_as_an_integer() {
        let options = parse(&args(&["--priority", "5", "hola"])).expect("--priority parses");
        assert_eq!(options.priority, Some(5));
        let body = request_body(&options, "fake-small", "hola", None);
        let value: Value = serde_json::from_str(&body).expect("the body is JSON");
        assert_eq!(value["priority"], json!(5));
    }

    #[test]
    fn priority_accepts_every_value_of_the_documented_range() {
        for value in 0..=9i64 {
            let options =
                parse(&args(&["--priority", &value.to_string(), "hola"])).expect("in range");
            assert_eq!(options.priority, Some(value));
        }
    }

    #[test]
    fn priority_out_of_range_or_not_an_integer_is_refused_naming_the_flag_and_range() {
        for bad in ["10", "99", "-1", "abc", "1.5"] {
            let err = parse(&args(&["--priority", bad, "hola"])).expect_err("refused");
            assert!(err.contains("--priority"), "names the flag: {err}");
            assert!(err.contains("0-9"), "names the range: {err}");
        }
    }

    #[test]
    fn an_absent_priority_leaves_the_body_byte_identical() {
        let without = chat_body(&["-m", "fake-small"], "fake-small", "hola", None);
        let with = chat_body(
            &["-m", "fake-small", "--priority", "5"],
            "fake-small",
            "hola",
            None,
        );
        let without_value: Value = serde_json::from_str(&without).expect("JSON");
        assert!(
            without_value.get("priority").is_none(),
            "no field when the flag is absent"
        );
        // The supplied flag adds exactly the field, nothing else changes.
        let with_value: Value = serde_json::from_str(&with).expect("JSON");
        assert_eq!(with_value["priority"], json!(5));
        let mut expected = without_value;
        expected["priority"] = json!(5);
        assert_eq!(with_value, expected, "only the priority field is added");
    }

    // ---------------------------------------------------------- number() ---

    #[test]
    fn number_accepts_integers_negatives_and_decimals() {
        assert_eq!(number("42", "--max-tokens").unwrap(), json!(42i64));
        assert_eq!(number("-7", "--seed").unwrap(), json!(-7i64));
        assert_eq!(number("0.5", "--temperature").unwrap(), json!(0.5f64));
        assert_eq!(number("-1.25", "--top-p").unwrap(), json!(-1.25f64));
        // An exponent is a valid f64 literal.
        assert_eq!(number("1e3", "--temperature").unwrap(), json!(1000.0f64));
    }

    #[test]
    fn number_rejects_junk_naming_the_flag() {
        let err = number("abc", "--temperature").expect_err("junk");
        assert_eq!(err, "--temperature expects a number, got \"abc\"");
        assert!(number("", "--seed").is_err());
        assert!(number("12abc", "--max-tokens").is_err());
        assert!(number("1.2.3", "--top-p").is_err());
    }

    #[test]
    fn an_overflowing_integer_falls_back_to_a_float() {
        // Past i64 the integer parse fails and the float parse takes it:
        // the value still reaches the server, as a number.
        let value = number("9223372036854775808", "--seed").expect("float fallback");
        assert!(value.is_f64(), "{value}");
        assert_eq!(value.as_f64(), Some(9.223372036854776e18));
    }

    // ---------------------------------------------------- resolve_prompt() ---

    #[test]
    fn words_are_joined_without_touching_stdin() {
        let mut touched = false;
        let prompt = resolve_prompt_with(&args(&["hola", "mundo"]), true, || {
            touched = true;
            Ok("ignored".to_string())
        })
        .expect("words win");
        assert_eq!(prompt.as_deref(), Some("hola mundo"));
        assert!(!touched, "argv words never read stdin");
    }

    #[test]
    fn no_words_on_a_terminal_is_missing_not_a_hang() {
        let mut touched = false;
        let prompt = resolve_prompt_with(&[], true, || {
            touched = true;
            Ok("x".to_string())
        })
        .expect("no error, just nothing");
        assert_eq!(prompt, None);
        assert!(!touched, "a terminal with no words must not block on stdin");
    }

    #[test]
    fn a_piped_prompt_trims_only_trailing_newlines() {
        let prompt = resolve_prompt_with(&[], false, || Ok("line one\nline two\n\n".to_string()))
            .expect("stdin reads");
        // Trailing newline characters all go; interior structure stays.
        assert_eq!(prompt.as_deref(), Some("line one\nline two"));
    }

    #[test]
    fn a_bare_dash_reads_stdin_even_with_trailing_words() {
        let prompt = resolve_prompt_with(&args(&["-", "--ignored"]), false, || {
            Ok("from pipe".to_string())
        })
        .expect("stdin reads");
        assert_eq!(prompt.as_deref(), Some("from pipe"));
    }

    #[test]
    fn empty_or_blank_stdin_is_missing() {
        for blank in ["", "\n", "\n\n", "   \n"] {
            let prompt =
                resolve_prompt_with(&[], false, move || Ok(blank.to_string())).expect("reads");
            assert_eq!(prompt, None, "{blank:?} is not a prompt");
        }
    }

    #[test]
    fn a_stdin_read_failure_is_reported() {
        let err = resolve_prompt_with(&[], false, || Err(io::Error::other("pipe broke")))
            .expect_err("the read failure surfaces");
        assert!(
            err.contains("cannot read the prompt from stdin: pipe broke"),
            "{err}"
        );
    }

    // ------------------------------------------------------- envelope_of() ---

    #[test]
    fn the_envelope_carries_model_text_and_usage() {
        let value = json!({
            "model": "fake-small",
            "choices": [{"message": {"role": "assistant", "content": "hola"}}],
            "usage": {"prompt_tokens": 14, "completion_tokens": 8},
        });
        assert_eq!(
            envelope_of(&value),
            json!({
                "model": "fake-small",
                "text": "hola",
                "usage": {"prompt_tokens": 14, "completion_tokens": 8},
            })
        );
    }

    #[test]
    fn the_envelope_is_null_safe_for_reasoning_tool_calls_and_junk() {
        // Reasoning-only: content absent, reasoning rides elsewhere.
        let reasoning = json!({
            "model": "fake-small",
            "choices": [{"message": {"role": "assistant", "reasoning_content": "think"}}],
        });
        assert_eq!(envelope_of(&reasoning)["text"], json!(""));
        // Tool-call-only: no content, a structured call instead.
        let tools = json!({
            "model": "fake-small",
            "choices": [{"message": {"role": "assistant", "content": null,
                "tool_calls": [{"id": "c1", "type": "function"}]}}],
        });
        assert_eq!(envelope_of(&tools)["text"], json!(""));
        // Malformed: nothing to point at, every field null-safe.
        let junk = json!({"error": {"message": "boom"}});
        assert_eq!(
            envelope_of(&junk),
            json!({"model": null, "text": "", "usage": null})
        );
    }

    // -------------------------------------------------------- stats_line() ---

    #[test]
    fn stats_line_formats_a_full_usage_block() {
        let usage = json!({
            "prompt_tokens": 14,
            "completion_tokens": 8,
            "completion_tokens_details": {"reasoning_tokens": 3},
            "prompt_tokens_details": {"cached_tokens": 7},
            "generation_tokens_per_second": 169.24,
            "time_to_first_token": 0.071,
            "total_time": 0.12,
        });
        assert_eq!(
            stats_line(Some(&usage)).as_deref(),
            Some("omlx-client: 14 prompt + 8 output (3 reasoning) · 7 cached (50%) · 169.2 tok/s · ttft 0.07s · total 0.12s")
        );
    }

    #[test]
    fn stats_line_handles_partial_and_missing_usage() {
        // No usage at all: the caller says so, the line is None.
        assert_eq!(stats_line(None), None);
        // Minimal usage: the optional segments are simply absent.
        let minimal = json!({"prompt_tokens": 5, "completion_tokens": 2});
        assert_eq!(
            stats_line(Some(&minimal)).as_deref(),
            Some("omlx-client: 5 prompt + 2 output (0 reasoning)")
        );
        // A cache figure with no prompt tokens is never a divide by zero.
        let zero_prompt = json!({"prompt_tokens": 0, "completion_tokens": 1,
            "prompt_tokens_details": {"cached_tokens": 4}});
        assert_eq!(
            stats_line(Some(&zero_prompt)).as_deref(),
            Some("omlx-client: 0 prompt + 1 output (0 reasoning)")
        );
    }

    // ------------------------------------------ stream_answer_to() wiring ---
    //
    // A one-shot loopback upstream answers the first request with a scripted
    // response. Loopback only: no external network, no sleeps.

    fn stub_upstream(response: Vec<u8>) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").expect("the stub binds");
        let port = listener.local_addr().expect("the stub port").port();
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            // Consume the request head so the write side stays clean.
            let mut reader = std::io::BufReader::new(stream.try_clone().expect("clone"));
            let mut line = Vec::new();
            let mut content_length = 0usize;
            loop {
                line.clear();
                if reader.read_until(b'\n', &mut line).unwrap_or(0) == 0 {
                    break;
                }
                if line == b"\r\n" || line == b"\n" {
                    break;
                }
                // Capture Content-Length so the request body can be drained
                // below (same pattern as `stub_answer`).
                if let Some((name, value)) = String::from_utf8_lossy(&line).split_once(':') {
                    if name.trim().eq_ignore_ascii_case("content-length") {
                        content_length = value.trim().parse().unwrap_or(0);
                    }
                }
            }
            // Drain the request body before answering: closing the socket
            // with unread bytes in the receive buffer makes the kernel reset
            // the connection (RST) instead of a clean FIN, and the reset can
            // land mid-response on a client still reading a large body
            // ("Connection reset by peer", os error 54). Draining keeps the
            // close graceful.
            let mut body = vec![0u8; content_length];
            let _ = reader.read_exact(&mut body);
            let _ = stream.write_all(&response);
            let _ = stream.flush();
        });
        port
    }

    fn open_to(port: u16) -> http::Connection {
        let endpoint =
            crate::config::parse_base_url(&format!("http://127.0.0.1:{port}/v1")).expect("url");
        let request = http::Request {
            method: "POST",
            path: "/v1/chat/completions",
            api_key: None,
            body: Some(br#"{"stream":true}"#),
            content_type: Some("application/json"),
        };
        http::open(&endpoint, &request).expect("the stub answers")
    }

    fn chunked(body: &[u8]) -> Vec<u8> {
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
            .to_string()
            .into_bytes()
            .into_iter()
            .chain(format!("{:x}\r\n", body.len()).into_bytes())
            .chain(body.to_vec())
            .chain(b"\r\n0\r\n\r\n".to_vec())
            .collect()
    }

    fn length_framed(body: &[u8]) -> Vec<u8> {
        let mut head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        head.extend_from_slice(body);
        head
    }

    #[test]
    fn streamed_deltas_pass_through_and_usage_comes_from_the_stream() {
        let events = [
            r#"{"choices":[{"delta":{"content":"Hola"}}]}"#,
            r#"{"choices":[{"delta":{"content":", mundo"}}]}"#,
            r#"{"choices":[],"usage":{"prompt_tokens":3,"completion_tokens":2}}"#,
            "[DONE]",
        ];
        let body: Vec<u8> = events
            .iter()
            .flat_map(|event| format!("data: {event}\n\n").into_bytes())
            .collect();
        let port = stub_upstream(chunked(&body));
        let mut connection = open_to(port);
        let mut out: Vec<u8> = Vec::new();

        let usage = stream_answer_to(&mut out, &mut connection).expect("the stream reads");
        assert_eq!(String::from_utf8(out).expect("utf8"), "Hola, mundo\n");
        assert_eq!(
            usage,
            Some(json!({"prompt_tokens": 3, "completion_tokens": 2}))
        );
    }

    #[test]
    fn a_whole_json_answer_beyond_the_old_64kb_window_is_still_read() {
        // A server that ignores `stream: true` answers with one big JSON
        // document. The whole answer must arrive, not just its first 64 KB.
        let text = "x".repeat(200 * 1024);
        let body = json!({
            "model": "fake-small",
            "choices": [{"message": {"role": "assistant", "content": text}}],
            "usage": {"prompt_tokens": 9, "completion_tokens": 4},
        })
        .to_string()
        .into_bytes();
        assert!(body.len() > 64 * 1024, "the fixture must beat the old cap");
        let port = stub_upstream(length_framed(&body));
        let mut connection = open_to(port);
        let mut out: Vec<u8> = Vec::new();

        let usage = stream_answer_to(&mut out, &mut connection).expect("the fallback reads");
        assert_eq!(String::from_utf8(out).expect("utf8"), format!("{text}\n"));
        assert_eq!(
            usage,
            Some(json!({"prompt_tokens": 9, "completion_tokens": 4}))
        );
    }

    #[test]
    fn a_malformed_answer_is_refused_as_unreadable() {
        let port = stub_upstream(length_framed(b"not json at all"));
        let mut connection = open_to(port);
        let mut out: Vec<u8> = Vec::new();

        let err = stream_answer_to(&mut out, &mut connection).expect_err("garbage fails");
        assert!(
            err.starts_with("upstream sent no readable answer:"),
            "{err}"
        );
        assert!(out.is_empty(), "nothing printable was written");
    }

    /// An in-process stub server: answers the first connection with the raw
    /// bytes given (one HTTP head and body), then closes. Returns the port
    /// and the server thread.
    fn stub_answer(response: Vec<u8>) -> (u16, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the stub");
        let port = listener.local_addr().expect("the stub port").port();
        let handle = std::thread::spawn(move || {
            let Ok(stream) = listener.incoming().next().expect("one connection") else {
                return;
            };
            // Drain the request first: an unread request would make the
            // kernel reset the connection and destroy the response.
            let mut reader = std::io::BufReader::new(stream.try_clone().expect("clone the stub"));
            let head =
                http::read_request_head(&mut reader).expect("the stub reads the request head");
            if let Some(length) = head
                .header("content-length")
                .and_then(|value| value.trim().parse::<usize>().ok())
            {
                let mut body = vec![0u8; length];
                reader
                    .read_exact(&mut body)
                    .expect("the stub reads the request body");
            }
            let mut stream = stream;
            stream.write_all(&response).expect("the stub writes");
            stream.flush().expect("the stub flushes");
            let _ = stream.shutdown(Shutdown::Write);
        });
        (port, handle)
    }

    /// Wrap a plain body in an HTTP 200 head with its exact length.
    fn json_response(content: &str) -> Vec<u8> {
        let body = json!({
            "choices": [{"message": {"content": content}}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 2},
        })
        .to_string();
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    fn open_stub(port: u16) -> http::Connection {
        let endpoint = config::Endpoint {
            host: "127.0.0.1".into(),
            port,
            path: String::new(),
        };
        let request = http::Request {
            method: "POST",
            path: "/v1/chat/completions",
            api_key: None,
            body: Some(b"{}"),
            content_type: Some("application/json"),
        };
        http::open(&endpoint, &request).expect("the stub answers")
    }

    /// A server that ignores `stream: true` and answers a plain JSON body
    /// larger than the 64 KiB head the stream reader keeps: the text must
    /// still be extracted, not reported as "no readable answer".
    #[test]
    fn a_plain_json_answer_larger_than_the_stream_head_is_the_answer() {
        let text = "x".repeat(80 * 1024); // deliberately over the 64 KiB head
        let (port, server) = stub_answer(json_response(&text));
        let mut connection = open_stub(port);
        let mut out: Vec<u8> = Vec::new();
        let usage = stream_answer_to(&mut out, &mut connection).expect("the whole body is read");
        server.join().expect("the stub finishes");
        assert_eq!(String::from_utf8(out).expect("utf8"), format!("{text}\n"));
        assert_eq!(
            usage.expect("usage").get("completion_tokens"),
            Some(&json!(2))
        );
    }

    /// A small plain JSON answer keeps its existing behaviour: the text is
    /// extracted and a trailing newline closes the line.
    #[test]
    fn a_small_plain_json_answer_is_still_extracted() {
        let (port, server) = stub_answer(json_response("hola"));
        let mut connection = open_stub(port);
        let mut out: Vec<u8> = Vec::new();
        stream_answer_to(&mut out, &mut connection).expect("readable");
        server.join().expect("the stub finishes");
        assert_eq!(String::from_utf8(out).expect("utf8"), "hola\n");
    }

    /// A real streamed answer keeps its existing behaviour: every delta is
    /// written as it arrives and the usage block is returned.
    /// The fallback limit is exercised at a shrunk cap: pinning the real
    /// 256 MB boundary would mean allocating and transferring 256 MB over
    /// loopback, which proves nothing extra. These tests pin the boundary
    /// mechanics — a body at the cap is the answer, a body over it is
    /// refused — at a size small enough to stay deterministic and fast. The
    /// production limit is `MAX_FALLBACK_BYTES`.
    const TEST_FALLBACK_CAP: usize = 4 * 1024;

    /// A plain JSON answer whose serialized form is exactly `total` bytes,
    /// plus its content text (for the expected-output assertion).
    fn plain_json_answer_of_length(total: usize) -> (String, String) {
        let base = json!({
            "model": "fake-small",
            "choices": [{"message": {"role": "assistant", "content": ""}}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 2},
        })
        .to_string();
        let content = "x".repeat(total - base.len());
        let document = json!({
            "model": "fake-small",
            "choices": [{"message": {"role": "assistant", "content": content}}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 2},
        })
        .to_string();
        assert_eq!(document.len(), total, "the fixture must be exact");
        (document, content)
    }

    /// The largest body the fallback accepts: exactly at the cap. It is read
    /// whole and parsed; nothing is cut at the boundary.
    #[test]
    fn a_fallback_body_at_the_cap_is_read_and_parsed() {
        let (document, content) = plain_json_answer_of_length(TEST_FALLBACK_CAP);
        let port = stub_upstream(length_framed(document.as_bytes()));
        let mut connection = open_to(port);
        let mut out: Vec<u8> = Vec::new();

        let usage = stream_answer_with_cap(&mut out, &mut connection, TEST_FALLBACK_CAP)
            .expect("a body at the cap is still the answer");
        assert_eq!(
            usage,
            Some(json!({"prompt_tokens": 1, "completion_tokens": 2}))
        );
        assert_eq!(
            String::from_utf8(out).expect("utf8"),
            format!("{content}\n"),
            "the text arrives whole, not truncated"
        );
    }

    /// One byte over the cap: the read stops at the sentinel byte with the
    /// limit named. The body is refused, never truncated into a successful
    /// but short answer, and never buffered whole.
    #[test]
    fn a_fallback_body_one_byte_over_the_cap_is_refused_not_truncated() {
        let (document, _) = plain_json_answer_of_length(TEST_FALLBACK_CAP + 1);
        let port = stub_upstream(length_framed(document.as_bytes()));
        let mut connection = open_to(port);
        let mut out: Vec<u8> = Vec::new();

        let err = stream_answer_with_cap(&mut out, &mut connection, TEST_FALLBACK_CAP)
            .expect_err("an over-cap body is refused");
        assert!(
            err.contains(&format!("{TEST_FALLBACK_CAP}-byte fallback limit")),
            "the error names the limit: {err}"
        );
        assert!(err.contains("ignored stream:true"), "{err}");
        assert!(
            !err.contains("no readable answer"),
            "a truncated body would surface as a parse failure, not this: {err}"
        );
        assert!(out.is_empty(), "nothing printable was written");
    }

    #[test]
    fn streamed_sse_deltas_are_written_and_the_usage_returned() {
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":2}}\n\n",
            "data: [DONE]\n\n"
        );
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{body}"
        )
        .into_bytes();
        let (port, server) = stub_answer(response);
        let mut connection = open_stub(port);
        let mut out: Vec<u8> = Vec::new();
        let usage = stream_answer_to(&mut out, &mut connection).expect("streamed");
        server.join().expect("the stub finishes");
        assert_eq!(String::from_utf8(out).expect("utf8"), "hi\n");
        assert_eq!(
            usage.expect("usage").get("completion_tokens"),
            Some(&json!(2))
        );
    }

    // ------------------------------------------------- context cap surface ---
    //
    // The cap sits between `request_body` and `http::open`: an over-cap prompt
    // is refused before the request is built, a `max_tokens` past the remaining
    // context is clamped, and uncapped models go out byte-for-byte.
    // `context_cap` owns the arithmetic; these tests pin the `chat` surface
    // that calls it, through the real parser and the real body builder.

    /// The serialized body a `chat` invocation would send, built through the
    /// real `parse` and `request_body`.
    fn chat_body(argv: &[&str], model: &str, prompt: &str, system: Option<&str>) -> String {
        let options = parse(&args(argv)).expect("fixture flags parse");
        request_body(&options, model, prompt, system)
    }

    /// The estimate is chars/4 over the serialized body, so a prompt of this
    /// size puts the body over the 300,000-token cap (~1.2 MB) without needing
    /// the cap itself to be small.
    const OVER_CAP_PROMPT_CHARS: usize = 1_200_000;

    #[test]
    fn an_over_cap_prompt_is_refused_with_the_documented_message() {
        let body = chat_body(
            &["-m", "qwen4", "--max-tokens", "300000"],
            "qwen4",
            &"x".repeat(OVER_CAP_PROMPT_CHARS),
            None,
        );
        let estimate = body.len() as u64 / 4;
        assert!(
            estimate > context_cap::QWEN4_CONTEXT_CAP,
            "the fixture must estimate over the cap: {estimate}"
        );

        // The refusal wins over the clamp: an over-cap prompt is refused, the
        // request is never built, so nothing is forwarded.
        let err = apply_context_cap("qwen4", body).expect_err("the over-cap prompt is refused");
        assert_eq!(
            err,
            format!(
                "model \"qwen4\" is capped at 300000 context tokens by omlx-client, \
                 but the prompt estimates at {estimate} tokens (chars/4 over the request body); \
                 reduce the prompt to fit the cap"
            ),
            "{err}"
        );
    }

    #[test]
    fn a_prompt_under_the_cap_is_forwarded_untouched() {
        let body = chat_body(
            &["-m", "qwen4", "--max-tokens", "800"],
            "qwen4",
            "hola mundo",
            Some("you are terse"),
        );
        assert!(
            body.len() as u64 / 4 <= context_cap::QWEN4_CONTEXT_CAP,
            "the fixture must sit under the cap"
        );

        let sent = apply_context_cap("qwen4", body.clone()).expect("under the cap");
        assert_eq!(sent, body, "an under-cap body is forwarded byte-for-byte");
    }

    #[test]
    fn a_max_tokens_past_the_remaining_context_is_clamped_and_nothing_else_changes() {
        let body = chat_body(
            &[
                "-m",
                "qwen4",
                "-s",
                "you are terse",
                "--max-tokens",
                "300000",
                "--temperature",
                "0.2",
                "--seed",
                "7",
                "--stop",
                "END",
            ],
            "qwen4",
            "hola mundo",
            Some("you are terse"),
        );
        let estimate = body.len() as u64 / 4;
        let remaining = context_cap::QWEN4_CONTEXT_CAP - estimate;
        assert!(
            remaining < 300_000,
            "the request must need clamping: {remaining}"
        );

        let sent = apply_context_cap("qwen4", body.clone()).expect("clamped, not refused");
        let original: Value = serde_json::from_str(&body).expect("the fixture is JSON");
        let clamped: Value = serde_json::from_str(&sent).expect("the rewrite is JSON");
        assert_eq!(clamped["max_tokens"], json!(remaining));
        // The clamp is the only body rewrite: every other field is identical.
        let mut expected = original;
        expected["max_tokens"] = json!(remaining);
        assert_eq!(clamped, expected, "only max_tokens may change: {sent}");
    }

    #[test]
    fn a_max_tokens_that_fits_the_remaining_context_is_forwarded_untouched() {
        let body = chat_body(
            &["-m", "qwen4", "--max-tokens", "1000"],
            "qwen4",
            "hola mundo",
            None,
        );
        let sent = apply_context_cap("qwen4", body.clone()).expect("fits");
        assert_eq!(sent, body, "a fitting max_tokens needs no rewrite");
    }

    #[test]
    fn neither_the_cap_nor_the_clamp_applies_to_an_uncapped_model() {
        for model in [
            "fake-small",
            "Qwen3-Embedding-8B-4bit-DWQ",
            "Qwen3-TTS-12Hz-0.6B-Base-8bit",
        ] {
            assert_eq!(context_cap::cap_for(model), None, "{model} is uncapped");
            // A huge max_tokens goes out as given: never clamped.
            let body = chat_body(
                &["-m", model, "--max-tokens", "300000"],
                model,
                "hola mundo",
                None,
            );
            let sent = apply_context_cap(model, body.clone()).expect("uncapped");
            assert_eq!(sent, body, "{model} must be forwarded byte-for-byte");
            // A prompt past the qwen4 cap is still forwarded: the cap belongs
            // to the capped model, not to every request.
            let long = chat_body(
                &["-m", model],
                model,
                &"x".repeat(OVER_CAP_PROMPT_CHARS),
                None,
            );
            let sent = apply_context_cap(model, long.clone()).expect("uncapped over-cap prompt");
            assert_eq!(sent, long, "{model} is never capped, however long");
        }
    }

    #[test]
    fn the_model_name_match_is_case_insensitive() {
        for model in [
            "qwen4",
            "Qwen4",
            "QWEN4",
            "QWEN4-27B-4bit",
            "my-Qwen4-local",
        ] {
            assert_eq!(
                context_cap::cap_for(model),
                Some(context_cap::QWEN4_CONTEXT_CAP),
                "{model}"
            );
            // Over-cap prompt: refused, whatever the spelling.
            let over = chat_body(
                &["-m", model],
                model,
                &"x".repeat(OVER_CAP_PROMPT_CHARS),
                None,
            );
            let err = apply_context_cap(model, over).expect_err("over the cap");
            assert!(
                err.contains(&format!(
                    "model {model:?} is capped at 300000 context tokens"
                )),
                "{err}"
            );
            // Huge max_tokens: clamped, whatever the spelling.
            let body = chat_body(&["--max-tokens", "300000"], model, "hola", None);
            let estimate = body.len() as u64 / 4;
            let sent = apply_context_cap(model, body).expect("clamped");
            let clamped: Value = serde_json::from_str(&sent).expect("JSON");
            assert_eq!(
                clamped["max_tokens"],
                json!(context_cap::QWEN4_CONTEXT_CAP - estimate),
                "{model}"
            );
        }
    }
}

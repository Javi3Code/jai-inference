//! `omlx-client chat`: one prompt from the terminal, with real control over
//! reasoning and sampling, and the server's own usage numbers.

use std::io::{self, IsTerminal, Read, Write};

use serde_json::{json, Map, Value};

use crate::catalog;
use crate::config;
use crate::http::{self, Request};
use crate::sse;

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

struct Options {
    model: Option<String>,
    system: Option<String>,
    system_file: Option<String>,
    envelope: bool,
    stream: bool,
    raw: bool,
    stats: bool,
    prompt: Vec<String>,
    params: Map<String, Value>,
}

pub fn run(args: &[String]) -> Result<(), String> {
    let options = parse(args)?;

    let prompt = match resolve_prompt(&options.prompt)? {
        Some(prompt) => prompt,
        None => return Err(format!("missing prompt\n{USAGE}")),
    };

    let config = config::resolve()?;
    let model = match options.model.or_else(|| config.model.clone()) {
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

    let mut messages: Vec<Value> = Vec::new();
    if let Some(system) = &system {
        messages.push(json!({"role": "system", "content": system}));
    }
    messages.push(json!({"role": "user", "content": prompt}));

    let mut payload = Map::new();
    payload.insert("model".to_string(), Value::String(model));
    payload.insert("messages".to_string(), Value::Array(messages));
    payload.insert("stream".to_string(), Value::Bool(options.stream));
    for (key, value) in options.params.clone() {
        payload.insert(key, value);
    }
    if options.stream && options.stats {
        // Without this, the server does not report usage on a streamed answer.
        payload.insert("stream_options".to_string(), json!({"include_usage": true}));
    }

    let body = Value::Object(payload).to_string();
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
        let usage = stream_answer(&mut connection)?;
        if options.stats {
            print_stats(usage.as_ref());
        }
        Ok(())
    } else {
        let body = connection.read_to_vec()?;
        let value: Value = serde_json::from_slice(&body)
            .map_err(|err| format!("invalid JSON from upstream: {err}"))?;
        if options.envelope {
            let text = value
                .pointer("/choices/0/message/content")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let model = value.get("model").cloned().unwrap_or(Value::Null);
            let usage = value.get("usage").cloned().unwrap_or(Value::Null);
            println!("{}", json!({"model": model, "text": text, "usage": usage}));
        } else if options.raw {
            println!("{}", String::from_utf8_lossy(&body).trim());
        } else {
            match value.pointer("/choices/0/message/content").and_then(Value::as_str) {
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
                options.params.insert("enable_thinking".to_string(), Value::Bool(false));
            }
            "--reasoning-effort" => {
                let value = take(args, &mut index, arg)?;
                options.params.insert("reasoning_effort".to_string(), Value::String(value));
            }
            "--thinking-budget" => {
                let value = take(args, &mut index, arg)?;
                options.params.insert("thinking_budget".to_string(), number(&value, arg)?);
            }
            "--max-tokens" => {
                let value = take(args, &mut index, arg)?;
                options.params.insert("max_tokens".to_string(), number(&value, arg)?);
            }
            "--temperature" => {
                let value = take(args, &mut index, arg)?;
                options.params.insert("temperature".to_string(), number(&value, arg)?);
            }
            "--top-p" => {
                let value = take(args, &mut index, arg)?;
                options.params.insert("top_p".to_string(), number(&value, arg)?);
            }
            "--top-k" => {
                let value = take(args, &mut index, arg)?;
                options.params.insert("top_k".to_string(), number(&value, arg)?);
            }
            "--seed" => {
                let value = take(args, &mut index, arg)?;
                options.params.insert("seed".to_string(), number(&value, arg)?);
            }
            "--stop" => {
                let value = take(args, &mut index, arg)?;
                stops.push(Value::String(value));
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
        options.params.insert("stop".to_string(), Value::Array(stops));
    }
    Ok(options)
}

/// Words from the command line, or stdin when there are none (or when the first
/// word is `-`). An agent piping a long context should not fight argv limits.
fn resolve_prompt(words: &[String]) -> Result<Option<String>, String> {
    let wants_stdin = words.is_empty() || words.first().map(|word| word == "-").unwrap_or(false);
    if !wants_stdin {
        return Ok(Some(words.join(" ")));
    }
    if words.is_empty() && io::stdin().is_terminal() {
        return Ok(None);
    }
    let mut buffer = String::new();
    io::stdin()
        .read_to_string(&mut buffer)
        .map_err(|err| format!("cannot read the prompt from stdin: {err}"))?;
    let prompt = buffer.trim_end_matches('\n').to_string();
    if prompt.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(prompt))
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

/// Print streaming deltas as they arrive; returns the usage object if the
/// upstream sent one. Falls back to a whole JSON document when the server
/// ignores `stream`.
fn stream_answer(connection: &mut http::Connection) -> Result<Option<Value>, String> {
    let stdout = io::stdout();
    let mut out = stdout.lock();
    let mut decoder = sse::Decoder::new();
    let mut head: Vec<u8> = Vec::new();
    let mut wrote = false;
    let mut usage: Option<Value> = None;

    connection.read_body(&mut |chunk| {
        if head.len() < 64 * 1024 {
            head.extend_from_slice(chunk);
        }
        for event in decoder.push(chunk) {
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
            if let Some(text) = value.pointer("/choices/0/delta/content").and_then(Value::as_str) {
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
        write_out(&mut out, b"\n")?;
        out.flush().map_err(write_error)?;
        return Ok(usage);
    }

    match serde_json::from_slice::<Value>(&head) {
        Ok(value) => {
            if let Some(reported) = value.get("usage").filter(|usage| !usage.is_null()) {
                usage = Some(reported.clone());
            }
            if let Some(text) = value.pointer("/choices/0/message/content").and_then(Value::as_str) {
                write_out(&mut out, format!("{text}\n").as_bytes())?;
            } else {
                write_out(&mut out, format!("{value}\n").as_bytes())?;
            }
            out.flush().map_err(write_error)?;
            Ok(usage)
        }
        Err(err) => Err(format!("upstream sent no readable answer: {err}")),
    }
}

fn print_stats(usage: Option<&Value>) {
    let Some(usage) = usage else {
        eprintln!("omlx-client: the server reported no usage for this request");
        return;
    };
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
            line.push_str(&format!(" · {cached:.0} cached ({:.0}%)", cached / prompt * 100.0));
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
    eprintln!("{line}");
}

fn write_out(out: &mut impl Write, bytes: &[u8]) -> Result<(), String> {
    out.write_all(bytes).map_err(write_error)
}

fn write_error(err: io::Error) -> String {
    format!("writing output: {err}")
}

//! omlx — a lightweight client for a local OMLX (MLX) model server.
//!
//! One binary, no runtime: `models`, `chat`, `stats`, `config`, `doctor`,
//! `e2e`, `capabilities`, `setup`, `serve`. It talks to the OMLX server on the server's own
//! host, port and `/v1` path; `serve` additionally opens a port of its own, a
//! minimal rate-limited forwarding proxy (ADR 0002).

mod catalog;
mod chat;
mod config;
mod config_cmd;
mod context_cap;
mod doctor;
mod e2e;
mod errors;
mod http;
mod models;
mod serve;
mod setup;
mod sse;
mod stats;
mod tools;

use std::process::ExitCode;

const VERSION: &str = env!("CARGO_PKG_VERSION");

const USAGE: &str = "\
omlx — lightweight client for a local OMLX server

usage:
    omlx-client chat [--model ID] [--system TEXT] [--no-stream] [--json] <prompt...>
    omlx-client models [--status] [--json]
    omlx-client stats [--json] [--usage]
    omlx-client config [--json] [--show-key]
    omlx-client doctor [--json]
    omlx-client e2e [--profile quick|full] [--model ID] [--json] [--require-server]
                    [--admission-tokens N]
    omlx-client capabilities [--json]
    omlx-client serve [--port N] [--request-log PATH]
    omlx-client setup [--model ID] [--yes] [--dry-run]
    omlx-client --version | --help

configuration (first match wins):
    OMLX_BASE_URL, OMLX_API_KEY   explicit overrides
    OMLX_CONFIG                   config file (default ~/ai_suite/configs/omlx/env.json)
    OMLX_SETTINGS_PATH            OMLX settings (default ~/.omlx/settings.json)
    OMLX_LIMITS_JSON              proxy limits (max_concurrent, max_requests_per_minute, slot_ttl_secs)
    OMLX_SERVE_JSON               proxy settings (port, max_connections, read_timeout_secs, header_timeout_secs, max_body_bytes, log_tail_bytes, stats_window, default_completion_reserve, token_window_secs, token_poll_ms, token_wait_secs, max_inflight_body_bytes)

context caps:
    qwen4 models are capped at 300000 context tokens on every surface: the
    models listing reports the cap, and chat/serve refuse an over-cap prompt
    (chars/4 estimate) with a clear error instead of forwarding it
";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match dispatch(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("omlx-client: {err}");
            ExitCode::from(1)
        }
    }
}

fn dispatch(args: &[String]) -> Result<(), String> {
    let command = match args.first() {
        Some(command) => command.as_str(),
        None => {
            print!("{USAGE}");
            return Err("missing subcommand".to_string());
        }
    };
    let rest = &args[1..];
    match command {
        "models" => models::run(rest),
        "stats" => stats::run(rest),
        "setup" => setup::run(rest),
        "chat" => chat::run(rest),
        "config" => config_cmd::run(rest),
        "doctor" => doctor::run(rest),
        "e2e" => e2e::run(rest),
        "capabilities" => e2e::run_capabilities(rest),
        "serve" => serve::run(rest),
        "-h" | "--help" | "help" => {
            print!("{USAGE}");
            Ok(())
        }
        "-V" | "--version" | "version" => {
            println!("omlx-client {VERSION}");
            Ok(())
        }
        other => Err(format!("unknown subcommand {other:?}\n\n{USAGE}")),
    }
}

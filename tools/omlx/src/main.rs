//! omlx — a lightweight client for a local OMLX (MLX) model server.
//!
//! One binary, no runtime: `models`, `chat`, `stats`, `config`, `doctor`,
//! `e2e`, `setup`, `serve`. It talks to the OMLX server on the server's own
//! host, port and `/v1` path; `serve` additionally opens a port of its own, a
//! minimal rate-limited forwarding proxy (ADR 0002).

mod catalog;
mod chat;
mod config;
mod config_cmd;
mod doctor;
mod e2e;
mod http;
mod models;
mod serve;
mod setup;
mod stats;
mod sse;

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
    omlx-client serve [--port N] [--request-log PATH]
    omlx-client setup [--model ID] [--yes] [--dry-run]
    omlx-client --version | --help

configuration (first match wins):
    OMLX_BASE_URL, OMLX_API_KEY   explicit overrides
    OMLX_CONFIG                   config file (default ~/ai_suite/configs/omlx/env.json)
    OMLX_SETTINGS_PATH            OMLX settings (default ~/.omlx/settings.json)
    OMLX_LIMITS_JSON              proxy limits (max_concurrent, max_requests_per_minute, slot_ttl_secs)
    OMLX_SERVE_JSON               proxy settings (port)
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

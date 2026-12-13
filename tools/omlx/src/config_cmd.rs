//! `omlx config`: where every setting came from, without leaking the key.
//!
//! This is the single resolver the shell scripts and the e2e run consult, so the
//! precedence rules exist in exactly one place.

use serde_json::{Map, Value};

use crate::config::{self, Config};

const USAGE: &str = "\
usage: omlx-client config [--json] [--show-key]

flags:
    --json        machine-readable output, for jq / yq / scripts
    --show-key    include the api key itself (redacted by default)
    -h, --help

read order (first match wins):
    OMLX_BASE_URL / OMLX_API_KEY
    OMLX_CONFIG, else ~/ai_suite/configs/omlx/env.json
    ~/.omlx/settings.json
";

pub fn run(args: &[String]) -> Result<(), String> {
    let mut as_json = false;
    let mut show_key = false;

    for arg in args {
        match arg.as_str() {
            "--json" => as_json = true,
            "--show-key" => show_key = true,
            "-h" | "--help" => {
                print!("{USAGE}");
                return Ok(());
            }
            other => {
                return Err(format!("unexpected argument {other:?} for `omlx config`\n{USAGE}"));
            }
        }
    }

    let config = config::resolve()?;
    if as_json {
        println!("{}", render_json(&config, show_key));
    } else {
        render_human(&config);
    }
    Ok(())
}

fn render_json(config: &Config, show_key: bool) -> String {
    let mut map = Map::new();
    map.insert(
        "config_file".to_string(),
        match &config.config_file {
            Some(path) => Value::String(path.display().to_string()),
            None => Value::Null,
        },
    );
    map.insert("base_url".to_string(), Value::String(config.base_url.clone()));
    map.insert(
        "base_url_source".to_string(),
        Value::String(config.base_url_source.clone()),
    );
    map.insert(
        "api_key_present".to_string(),
        Value::Bool(config.api_key.is_some()),
    );
    map.insert(
        "api_key_source".to_string(),
        Value::String(config.api_key_source.clone()),
    );
    if show_key {
        map.insert(
            "api_key".to_string(),
            match &config.api_key {
                Some(key) => Value::String(key.clone()),
                None => Value::Null,
            },
        );
    }
    map.insert(
        "model".to_string(),
        match &config.model {
            Some(model) => Value::String(model.clone()),
            None => Value::Null,
        },
    );
    map.insert(
        "paths".to_string(),
        serde_json::json!({
            "models": config.paths.models,
            "chat": config.paths.chat,
        }),
    );
    Value::Object(map).to_string()
}

fn render_human(config: &Config) {
    let config_file = match &config.config_file {
        Some(path) => path.display().to_string(),
        None => "(none)".to_string(),
    };
    println!("config file:   {config_file}");
    println!("base url:      {}  [from {}]", config.base_url, config.base_url_source);
    if config.api_key.is_some() {
        println!("api key:       present  [from {}]", config.api_key_source);
    } else {
        println!("api key:       missing  (requests will be unauthenticated)");
    }
    match &config.model {
        Some(model) => println!("default model: {model}"),
        None => println!("default model: (first one the server reports)"),
    }
    println!("paths:         {} {}", config.paths.models, config.paths.chat);
}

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
                return Err(format!(
                    "unexpected argument {other:?} for `omlx config`\n{USAGE}"
                ));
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
    map.insert(
        "base_url".to_string(),
        Value::String(config.base_url.clone()),
    );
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
    for line in human_lines(config) {
        println!("{line}");
    }
}

/// The human rendering as lines, pure so the redaction invariant (the key is
/// never rendered here, with or without `--show-key`) is testable.
fn human_lines(config: &Config) -> Vec<String> {
    let config_file = match &config.config_file {
        Some(path) => path.display().to_string(),
        None => "(none)".to_string(),
    };
    vec![
        format!("config file:   {config_file}"),
        format!(
            "base url:      {}  [from {}]",
            config.base_url, config.base_url_source
        ),
        if config.api_key.is_some() {
            format!("api key:       present  [from {}]", config.api_key_source)
        } else {
            "api key:       missing  (requests will be unauthenticated)".to_string()
        },
        match &config.model {
            Some(model) => format!("default model: {model}"),
            None => "default model: (first one the server reports)".to_string(),
        },
        format!(
            "paths:         {} {}",
            config.paths.models, config.paths.chat
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    const SECRET: &str = "sk-test-never-rendered-0123456789";

    fn config_with_key() -> Config {
        Config {
            base_url: "http://127.0.0.1:8000/v1".to_string(),
            endpoint: crate::config::parse_base_url("http://127.0.0.1:8000/v1").unwrap(),
            api_key: Some(SECRET.to_string()),
            base_url_source: "OMLX_BASE_URL".to_string(),
            api_key_source: "OMLX_API_KEY".to_string(),
            config_file: Some(PathBuf::from("/tmp/omlx-test/env.json")),
            model: Some("fake-small".to_string()),
            paths: crate::config::Paths::default(),
            limits: crate::config::Limits::default(),
            serve: crate::config::ServeConfig::default(),
        }
    }

    #[test]
    fn the_json_rendering_hides_the_key_unless_show_key_is_passed() {
        let config = config_with_key();

        // Default: presence and origin only, the key itself never appears.
        let rendered = render_json(&config, false);
        let value: serde_json::Value = serde_json::from_str(&rendered).expect("valid JSON");
        assert_eq!(value["api_key_present"], json!(true));
        assert_eq!(value["api_key_source"], json!("OMLX_API_KEY"));
        assert!(
            value.get("api_key").is_none(),
            "the key field must be absent"
        );
        assert!(!rendered.contains(SECRET), "the key must not leak");
        assert!(
            !rendered.contains("never-rendered"),
            "the key must not leak"
        );

        // --show-key: the key itself is rendered, verbatim.
        let rendered = render_json(&config, true);
        let value: serde_json::Value = serde_json::from_str(&rendered).expect("valid JSON");
        assert_eq!(value["api_key"], json!(SECRET));
        assert!(rendered.contains(SECRET));

        // The other fields are unchanged by the flag.
        assert_eq!(value["base_url"], json!("http://127.0.0.1:8000/v1"));
        assert_eq!(value["model"], json!("fake-small"));
        assert_eq!(value["config_file"], json!("/tmp/omlx-test/env.json"));
        assert_eq!(value["paths"]["models"], json!("/models"));
        assert_eq!(value["paths"]["chat"], json!("/chat/completions"));
    }

    #[test]
    fn a_missing_key_renders_as_null_only_under_show_key() {
        let mut config = config_with_key();
        config.api_key = None;
        config.api_key_source = "missing".to_string();

        let hidden: serde_json::Value = serde_json::from_str(&render_json(&config, false)).unwrap();
        assert_eq!(hidden["api_key_present"], json!(false));
        assert!(hidden.get("api_key").is_none());

        let shown: serde_json::Value = serde_json::from_str(&render_json(&config, true)).unwrap();
        assert_eq!(shown["api_key_present"], json!(false));
        assert_eq!(shown["api_key"], serde_json::Value::Null);
    }

    #[test]
    fn the_human_rendering_never_shows_the_key() {
        let config = config_with_key();
        let rendered = human_lines(&config).join("\n");
        assert!(!rendered.contains(SECRET), "{rendered}");
        assert!(rendered.contains("api key:       present  [from OMLX_API_KEY]"));
        assert!(rendered.contains("default model: fake-small"));

        let mut without = config_with_key();
        without.api_key = None;
        let rendered = human_lines(&without).join("\n");
        assert!(rendered.contains("api key:       missing"));
    }

    #[test]
    fn argument_errors_are_refused_before_any_config_resolution() {
        // The parse runs before `config::resolve`, so these paths never touch
        // the machine's real config: they are deterministic here.
        let err = run(&["--bogus".to_string()]).expect_err("unknown flag");
        assert!(
            err.starts_with("unexpected argument \"--bogus\" for `omlx config`"),
            "{err}"
        );
        assert!(err.contains("usage: omlx-client config"), "{err}");
        assert!(run(&["--show".to_string()]).is_err());
    }

    #[test]
    fn help_prints_the_usage_and_succeeds() {
        assert!(run(&["--help".to_string()]).is_ok());
        assert!(run(&["-h".to_string()]).is_ok());
    }
}

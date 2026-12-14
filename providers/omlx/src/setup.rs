//! `omlx-client setup`: pick the default model and write it down, without
//! guessing anything else.
//!
//! The config file is the source of truth. Setup only sets `model` there — the
//! base URL and the key keep coming from wherever they already came from.

use std::io::{BufRead, IsTerminal, Write};

use serde_json::Value;

use crate::catalog;
use crate::config::{self, Config};

const USAGE: &str = "\
usage: omlx-client setup [flags]

flags:
        --model <ID>   set this model as the default (skips the prompt)
        --yes          take the first model the server reports, no prompt
        --dry-run      show what would be written, change nothing
    -h, --help

Requires an existing config file (bash bash/init-config.sh creates one) and a
reachable server. Setup only writes the `model` key.
";

pub fn run(args: &[String]) -> Result<(), String> {
    let mut model: Option<String> = None;
    let mut assume_yes = false;
    let mut dry_run = false;

    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--model" => {
                index += 1;
                model = args.get(index).map(|value| value.trim().to_string());
                if model.as_deref().unwrap_or("").is_empty() {
                    return Err("--model needs a model id".to_string());
                }
            }
            "--yes" => assume_yes = true,
            "--dry-run" => dry_run = true,
            "-h" | "--help" => {
                print!("{USAGE}");
                return Ok(());
            }
            other => {
                return Err(format!(
                    "unexpected argument {other:?} for `omlx-client setup`\n{USAGE}"
                ))
            }
        }
        index += 1;
    }

    let config = config::resolve()?;
    let path = config.config_file.clone().ok_or_else(|| {
        "setup writes to a config file and none is in use\n  hint: bash bash/init-config.sh"
            .to_string()
    })?;

    let served = served_models(&config)?;
    if served.is_empty() {
        return Err("the server reports no models; load one in OMLX first".to_string());
    }

    let chosen = match model {
        Some(model) => {
            if !served.iter().any(|id| id == &model) {
                return Err(format!(
                    "{model} is not served\n  served: {}",
                    served.join(", ")
                ));
            }
            model
        }
        None if assume_yes => served[0].clone(),
        None => ask(&served)?,
    };

    if dry_run {
        println!("would set model = {chosen} in {}", path.display());
        return Ok(());
    }

    config::set_model_in_file(&path, &chosen)?;
    println!("default model  {chosen}");
    println!("config file    {}", path.display());
    println!();
    println!("next:");
    println!("  omlx-client doctor           # confirm the whole wiring");
    println!("  omlx-client chat \"hola\"      # one prompt");
    println!("  omlx-sync --dry-run          # if an agent keeps a provider list");
    Ok(())
}

fn served_models(config: &Config) -> Result<Vec<String>, String> {
    let models = catalog::fetch(config)?;
    Ok(models
        .iter()
        .filter_map(|model| {
            model
                .get("id")
                .and_then(Value::as_str)
                .map(|id| id.to_string())
        })
        .collect())
}

/// Numbered prompt. Without a terminal there is nothing to answer, so it fails
/// instead of hanging an agent's pipe.
fn ask(served: &[String]) -> Result<String, String> {
    let stdin = std::io::stdin();
    if !stdin.is_terminal() {
        return Err(format!(
            "no terminal to ask in\n  hint: pass --model <id>, or --yes for the first of: {}",
            served.join(", ")
        ));
    }

    println!("served models:");
    for (index, id) in served.iter().enumerate() {
        println!("  {}. {id}", index + 1);
    }
    print!("pick one [1-{}] (enter for 1): ", served.len());
    let _ = std::io::stdout().flush();

    let mut answer = String::new();
    stdin
        .lock()
        .read_line(&mut answer)
        .map_err(|err| format!("cannot read the answer: {err}"))?;
    let answer = answer.trim();
    if answer.is_empty() {
        return Ok(served[0].clone());
    }
    if let Some(id) = served.iter().find(|id| id.as_str() == answer) {
        return Ok(id.clone());
    }
    match answer.parse::<usize>() {
        Ok(number) if number >= 1 && number <= served.len() => Ok(served[number - 1].clone()),
        _ => Err(format!("{answer} is not one of the served models")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// A unique scratch directory outside `$HOME`, removed by the test that
    /// creates it: the real config is never touched.
    fn scratch_dir(name: &str) -> std::path::PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|since| since.as_nanos())
            .unwrap_or_default();
        let dir = std::env::temp_dir().join(format!(
            "omlx-setup-{name}-{}-{}-{unique}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("the scratch dir is created");
        dir
    }

    fn write_config(dir: &std::path::Path, contents: &str) -> std::path::PathBuf {
        let path = dir.join("env.json");
        std::fs::write(&path, contents).expect("the config is written");
        path
    }

    #[test]
    fn argument_errors_are_refused_before_the_server_is_contacted() {
        // The parse runs before `config::resolve`, so these paths are
        // deterministic without a server or a config file.
        let err = run(&["--bogus".to_string()]).expect_err("unknown argument");
        assert!(
            err.starts_with("unexpected argument \"--bogus\" for `omlx-client setup`"),
            "{err}"
        );
        assert!(err.contains("usage: omlx-client setup"), "{err}");
        // A trailing flag: no value at all, and an empty one.
        let err = run(&["--model".to_string()]).expect_err("--model needs a value");
        assert_eq!(err, "--model needs a model id");
        let err = run(&["--model".to_string(), "  ".to_string()]).expect_err("empty value");
        assert_eq!(err, "--model needs a model id");
        // Help is the one path that succeeds without any configuration.
        assert!(run(&["--help".to_string()]).is_ok());
        assert!(run(&["-h".to_string()]).is_ok());
    }

    #[test]
    fn the_model_write_is_atomic_and_keeps_everything_else() {
        let dir = scratch_dir("atomic");
        let path = write_config(
            &dir,
            r#"{"base_url": "http://127.0.0.1:8000/v1", "api_key_from": "~/secret.txt"}"#,
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }

        config::set_model_in_file(&path, "fake-small").expect("the write succeeds");

        // The model is set and every other key survives untouched.
        let value: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(value["model"], Value::String("fake-small".to_string()));
        assert_eq!(
            value["base_url"],
            Value::String("http://127.0.0.1:8000/v1".to_string())
        );
        assert_eq!(
            value["api_key_from"],
            Value::String("~/secret.txt".to_string())
        );
        // Atomic: no half-written temporary left behind.
        assert!(
            !dir.join("env.json.tmp").exists(),
            "the temp file must be gone"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "the file mode is preserved");
        }

        std::fs::remove_file(&path).unwrap();
        std::fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn a_missing_or_non_object_config_file_is_refused() {
        let dir = scratch_dir("refused");
        // A file that does not exist: setup never invents one.
        let missing = dir.join("nope.json");
        let err = config::set_model_in_file(&missing, "fake-small").expect_err("must refuse");
        assert!(err.contains("no config file at"), "{err}");
        // A config file that is not a JSON object: nothing to set a key in.
        let path = write_config(&dir, "[1, 2, 3]");
        let err = config::set_model_in_file(&path, "fake-small").expect_err("must refuse");
        assert!(err.contains("is not a JSON object"), "{err}");

        std::fs::remove_file(&path).unwrap();
        std::fs::remove_dir(&dir).unwrap();
    }
}

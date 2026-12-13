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
            other => return Err(format!("unexpected argument {other:?} for `omlx-client setup`\n{USAGE}")),
        }
        index += 1;
    }

    let config = config::resolve()?;
    let path = config
        .config_file
        .clone()
        .ok_or_else(|| {
            "setup writes to a config file and none is in use\n  hint: bash bash/init-config.sh".to_string()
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
        .filter_map(|model| model.get("id").and_then(Value::as_str).map(|id| id.to_string()))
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

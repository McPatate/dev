//! `dev stack`: what an agent does to a stack of pull requests through the
//! MCP server, by hand.

use std::ffi::OsString;
use std::io::{self, Write};

use anyhow::{Context, Result};
use serde_json::{Value, json};

use crate::Daemon;

pub enum Stack {
    Restack { tree: Option<String> },
}

pub fn parse(rest: Vec<OsString>) -> Result<Stack, String> {
    let words: Vec<String> = rest
        .into_iter()
        .map(|word| word.to_string_lossy().into_owned())
        .collect();
    match words.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["restack"] => Ok(Stack::Restack { tree: None }),
        ["restack", tree] => Ok(Stack::Restack {
            tree: Some(tree.to_owned()),
        }),
        _ => Err("usage: dev stack restack [TREE]".into()),
    }
}

pub fn run(stack: Stack) -> Result<()> {
    let Stack::Restack { tree } = stack;
    let tree = match tree {
        Some(tree) => std::path::PathBuf::from(tree),
        None => std::env::current_dir().context("no current directory")?,
    };
    let tree = tree.canonicalize().context("no such tree")?;
    let mut daemon = Daemon::connect()?;
    let done = daemon.request("dev/stack/restack", json!({ "root": tree }))?;
    writeln!(io::stdout().lock(), "{}", told(&done))?;
    Ok(())
}

/// What `dev/stack/restack` answered, in words: the trees left as they were last.
pub fn told(done: &Value) -> String {
    let short = |id: &Value| {
        id.as_str()
            .unwrap_or_default()
            .chars()
            .take(9)
            .collect::<String>()
    };
    match done["state"].as_str() {
        Some("current") => "GitHub has this branch as it is here: nothing to restack".to_owned(),
        Some("conflict") => format!(
            "nothing was pushed: commit {} of {} does not apply on the new commits. Rebase that branch in its tree, resolve it there, then restack from it",
            short(&done["commit"]),
            done["branch"].as_str().unwrap_or("a branch above"),
        ),
        _ => {
            let names = |list: &Value, key: &str| -> Vec<String> {
                list.as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|entry| entry[key].as_str().map(str::to_owned))
                    .collect()
            };
            let mut text = format!("pushed {}", names(&done["branches"], "branch").join(", "));
            let followed = done["trees"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|tree| tree["error"].is_null() && tree["state"] != "diverged")
                .count();
            text.push_str(&format!("; {followed} tree(s) brought to them"));
            let skipped = done["skipped"].as_array().map_or(&[][..], Vec::as_slice);
            if !skipped.is_empty() {
                text.push_str("\nNOT updated, tell the user of each:");
                for tree in skipped {
                    text.push_str(&format!(
                        "\n- {} ({}): {}",
                        tree["path"].as_str().unwrap_or_default(),
                        tree["branch"].as_str().unwrap_or_default(),
                        tree["why"].as_str().unwrap_or_default(),
                    ));
                }
            }
            text
        }
    }
}

//! The GitHub CLI, which holds the user's GitHub login: its failures become one
//! line saying what is wrong and what to run.

use std::io::ErrorKind;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde::de::DeserializeOwned;
use tokio::process::Command;

use crate::wire::RpcError;

/// Longer than any answer GitHub gives, short enough for a network that is gone.
const TIMEOUT: Duration = Duration::from_secs(60);

/// Runs `gh args` in `cwd`, which picks the repository, and parses its JSON output.
pub async fn json<T: DeserializeOwned>(cwd: &Path, args: &[&str]) -> Result<T, RpcError> {
    let mut command = Command::new("gh");
    command
        .current_dir(cwd)
        .args(args)
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    let output = match tokio::time::timeout(TIMEOUT, command.output()).await {
        Err(_) => {
            return Err(RpcError::new(
                "GitHub did not answer within a minute: check the network",
            ));
        }
        Ok(Err(error)) if error.kind() == ErrorKind::NotFound => {
            return Err(RpcError::new(
                "the GitHub CLI `gh` is not installed: install it (https://cli.github.com), then run `gh auth login`",
            ));
        }
        Ok(Err(error)) => return Err(RpcError::new(format!("cannot run gh: {error}"))),
        Ok(Ok(output)) => output,
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(RpcError::new(failure(args, output.status.code(), &stderr)));
    }
    serde_json::from_slice(&output.stdout).map_err(|error| {
        RpcError::new(format!(
            "gh {} gave an unexpected answer: {error}",
            args[..2.min(args.len())].join(" ")
        ))
    })
}

/// What a failed `gh` run means, in one line.
fn failure(args: &[&str], code: Option<i32>, stderr: &str) -> String {
    let lower = stderr.to_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|needle| lower.contains(needle));
    if has(&[
        "none of the git remotes",
        "no git remotes",
        "not a git repository",
        "could not determine base repo",
    ]) {
        return "this repository has no GitHub remote gh knows of: add one, or pick one with `gh repo set-default`".to_owned();
    }
    if code == Some(4) || has(&["gh auth login", "not logged in", "authentication required"]) {
        return "gh is not logged in to GitHub: run `gh auth login`".to_owned();
    }
    let line = stderr
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("no message");
    if has(&[
        "error connecting to",
        "could not resolve host",
        "no such host",
        "dial tcp",
        "network is unreachable",
        "connection refused",
        "i/o timeout",
        "tls handshake",
    ]) {
        return format!("cannot reach GitHub, check the network: {line}");
    }
    format!("gh {} failed: {line}", args[..2.min(args.len())].join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failures_say_what_to_do() {
        let args = ["pr", "list"];
        let login = "To get started with GitHub CLI, please run:  gh auth login\nAlternatively, populate the GH_TOKEN environment variable";
        assert_eq!(
            failure(&args, Some(4), login),
            "gh is not logged in to GitHub: run `gh auth login`"
        );
        let remotes = "none of the git remotes configured for this repository point to a known GitHub host. To tell gh about a new GitHub host, please use `gh auth login`";
        assert!(failure(&args, Some(1), remotes).contains("no GitHub remote"));
        let offline = "error connecting to api.github.com\ncheck your internet connection or https://githubstatus.com\n";
        assert_eq!(
            failure(&args, Some(1), offline),
            "cannot reach GitHub, check the network: error connecting to api.github.com"
        );
        assert_eq!(
            failure(
                &args,
                Some(1),
                "\nGraphQL: Could not resolve to a PullRequest with the number of 9. (repository.pullRequest)\n"
            ),
            "gh pr list failed: GraphQL: Could not resolve to a PullRequest with the number of 9. (repository.pullRequest)"
        );
    }
}

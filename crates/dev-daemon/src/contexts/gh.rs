//! The GitHub CLI, which holds the user's GitHub login: its failures become one
//! line saying what is wrong and what to run.

use std::io::ErrorKind;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::wire::RpcError;

/// Longer than any answer GitHub gives, short enough for a network that is gone.
const TIMEOUT: Duration = Duration::from_secs(60);

/// Where `gh` runs: `cwd`, which picks the repository unless `repo` (`owner/name`)
/// does, for `{owner}/{repo}` in endpoints and the `pr` commands alike.
#[derive(Clone, Copy)]
pub struct Gh<'a> {
    cwd: &'a Path,
    repo: Option<&'a str>,
}

/// A conditional `GET`'s answer.
pub enum Fetched {
    /// `304 Not Modified`, which costs no rate limit.
    Unchanged,
    Changed {
        etag: Option<String>,
        body: Value,
    },
}

impl<'a> Gh<'a> {
    pub fn new(cwd: &'a Path, repo: Option<&'a str>) -> Self {
        Self { cwd, repo }
    }

    /// Runs `gh args` and parses its JSON output.
    pub async fn json<T: DeserializeOwned>(self, args: &[&str]) -> Result<T, RpcError> {
        let output = self.checked(args, None).await?;
        parse(args, &output.stdout)
    }

    /// [`Gh::json`] for `gh api ... --input -`, which reads its request body from `input`.
    pub async fn send<T: DeserializeOwned>(
        self,
        args: &[&str],
        input: &Value,
    ) -> Result<T, RpcError> {
        let output = self
            .checked(args, Some(input.to_string().into_bytes()))
            .await?;
        parse(args, &output.stdout)
    }

    /// Runs `gh args` for its output as text, trimmed.
    pub async fn text(self, args: &[&str]) -> Result<String, RpcError> {
        let output = self.checked(args, None).await?;
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    /// `GET endpoint`, sent with `If-None-Match: etag` when there is one.
    pub async fn conditional(
        self,
        endpoint: &str,
        etag: Option<&str>,
    ) -> Result<Fetched, RpcError> {
        let header = etag.map(|etag| format!("If-None-Match: {etag}"));
        let mut args = vec!["api", "-i", endpoint];
        if let Some(header) = &header {
            args.extend(["-H", header.as_str()]);
        }
        let output = self.run(&args, None).await?;
        let text = String::from_utf8_lossy(&output.stdout);
        let (head, body) = text
            .split_once("\r\n\r\n")
            .or_else(|| text.split_once("\n\n"))
            .unwrap_or((&text, ""));
        let status = head
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse::<u16>().ok());
        if status == Some(304) {
            return Ok(Fetched::Unchanged);
        }
        if !output.status.success() {
            return Err(self.failed(&args, &output));
        }
        let etag = head.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("etag")
                .then(|| value.trim().to_owned())
        });
        let body = parse(&args, body.as_bytes())?;
        Ok(Fetched::Changed { etag, body })
    }

    async fn checked(
        self,
        args: &[&str],
        input: Option<Vec<u8>>,
    ) -> Result<std::process::Output, RpcError> {
        let output = self.run(args, input).await?;
        if !output.status.success() {
            return Err(self.failed(args, &output));
        }
        Ok(output)
    }

    fn failed(self, args: &[&str], output: &std::process::Output) -> RpcError {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let mut message = failure(args, output.status.code(), &stderr);
        if let Some(details) = details(&output.stdout) {
            message.push_str(&format!(": {details}"));
        }
        RpcError::new(message)
    }

    async fn run(
        self,
        args: &[&str],
        input: Option<Vec<u8>>,
    ) -> Result<std::process::Output, RpcError> {
        let mut command = Command::new("gh");
        command
            .current_dir(self.cwd)
            .args(args)
            .env("GH_PROMPT_DISABLED", "1")
            .env("GH_NO_UPDATE_NOTIFIER", "1")
            .env("NO_COLOR", "1")
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(repo) = self.repo {
            command.env("GH_REPO", repo);
        }
        let output = async {
            let mut child = command.spawn()?;
            if let (Some(input), Some(mut stdin)) = (input, child.stdin.take()) {
                stdin.write_all(&input).await?;
            }
            child.wait_with_output().await
        };
        match tokio::time::timeout(TIMEOUT, output).await {
            Err(_) => Err(RpcError::new(
                "GitHub did not answer within a minute: check the network",
            )),
            Ok(Err(error)) if error.kind() == ErrorKind::NotFound => Err(RpcError::new(
                "the GitHub CLI `gh` is not installed: install it (https://cli.github.com), then run `gh auth login`",
            )),
            Ok(Err(error)) => Err(RpcError::new(format!("cannot run gh: {error}"))),
            Ok(Ok(output)) => Ok(output),
        }
    }
}

fn parse<T: DeserializeOwned>(args: &[&str], stdout: &[u8]) -> Result<T, RpcError> {
    serde_json::from_slice(stdout).map_err(|error| {
        RpcError::new(format!(
            "{} gave an unexpected answer: {error}",
            named(args)
        ))
    })
}

/// What the body of a failed `gh api` request says beyond its status, in one line.
fn details(stdout: &[u8]) -> Option<String> {
    let body: Value = serde_json::from_slice(stdout).ok()?;
    let errors: Vec<&str> = body["errors"]
        .as_array()?
        .iter()
        .filter_map(|error| error.as_str().or_else(|| error["message"].as_str()))
        .collect();
    (!errors.is_empty()).then(|| errors.join("; ").replace('\n', " "))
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
    format!("{} failed: {line}", named(args))
}

/// The command `args` run, for a message: `gh pr list`, `gh api POST <endpoint>`.
fn named(args: &[&str]) -> String {
    if args.first() != Some(&"api") {
        return format!("gh {}", args[..2.min(args.len())].join(" "));
    }
    let (mut method, mut endpoint) = (None, None);
    let mut rest = args[1..].iter();
    while let Some(&arg) = rest.next() {
        match arg {
            "--method" | "-X" => method = rest.next(),
            "-f" | "-F" | "--input" | "-H" => {
                rest.next();
            }
            _ if endpoint.is_none() && !arg.starts_with('-') => endpoint = Some(arg),
            _ => {}
        }
    }
    let method = method
        .map(|method| format!("{method} "))
        .unwrap_or_default();
    format!("gh api {method}{}", endpoint.unwrap_or_default())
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
        let post = [
            "api",
            "--method",
            "POST",
            "repos/{owner}/{repo}/pulls/1/reviews",
            "--input",
            "-",
        ];
        assert_eq!(
            failure(&post, Some(1), "gh: Unprocessable Entity (HTTP 422)"),
            "gh api POST repos/{owner}/{repo}/pulls/1/reviews failed: gh: Unprocessable Entity (HTTP 422)"
        );
        let body = br#"{"message":"Unprocessable Entity","errors":["Line could not be resolved"]}"#;
        assert_eq!(details(body).as_deref(), Some("Line could not be resolved"));
    }
}

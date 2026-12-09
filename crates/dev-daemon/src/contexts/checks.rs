//! The checks of a PR, as GitHub rolls them up, and what a job of GitHub
//! Actions says: its steps while it runs, its log once it is done. GitHub
//! serves no log of a job that runs: its steps are what can be followed.

use std::path::Path;

use serde::Deserialize;
use serde_json::{Value, json};

use super::gh::Gh;
use crate::wire::RpcError;

/// The most of a log sent to an editor, its end.
const LOG: usize = 400_000;

#[derive(Deserialize)]
pub struct Of {
    /// The PR, when it is not the one of the root's context or branch.
    number: Option<u64>,
    repo: Option<String>,
}

#[derive(Deserialize)]
pub struct Job {
    job: u64,
    repo: Option<String>,
}

/// `passed`, `failed`, `running` or `skipped`, from a check run's status and
/// conclusion or a commit status' state.
fn state(check: &Value) -> &'static str {
    let conclusion = check["conclusion"].as_str().unwrap_or_default();
    match check["state"].as_str() {
        Some("SUCCESS") => return "passed",
        Some("FAILURE" | "ERROR") => return "failed",
        Some(_) => return "running",
        None => {}
    }
    if check["status"].as_str() != Some("COMPLETED") {
        return "running";
    }
    match conclusion {
        "SUCCESS" => "passed",
        "SKIPPED" | "NEUTRAL" => "skipped",
        _ => "failed",
    }
}

/// The job a check's link leads to, on GitHub Actions.
fn job(url: &str) -> Option<u64> {
    let (_, rest) = url.split_once("/job/")?;
    rest.split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

/// `dev/pr/checks`: the checks of the head of the PR, failed ones first, then
/// those that run; with whether it is a draft and what its reviews decided.
pub async fn checks(root: &Path, of: Of) -> Result<Value, RpcError> {
    let number = match of.number {
        Some(number) => number,
        None => super::comments::pr_number(root).await?,
    };
    let repo = of.repo.or_else(|| super::comments::repo_of(root));
    let number = number.to_string();
    let pr: Value = Gh::new(root, repo.as_deref())
        .json(&[
            "pr",
            "view",
            &number,
            "--json",
            "statusCheckRollup,isDraft,reviewDecision,mergeable,state",
        ])
        .await?;
    let mut checks: Vec<Value> = pr["statusCheckRollup"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|check| {
            let url = check["detailsUrl"]
                .as_str()
                .or(check["targetUrl"].as_str())
                .unwrap_or_default();
            let name = check["name"].as_str().or(check["context"].as_str());
            json!({
                "name": name,
                "workflow": check["workflowName"],
                "state": state(check),
                "url": url,
                "job": job(url),
                "started": check["startedAt"],
                "completed": check["completedAt"],
            })
        })
        .collect();
    let order = |check: &Value| match check["state"].as_str() {
        Some("failed") => 0,
        Some("running") => 1,
        Some("passed") => 2,
        _ => 3,
    };
    checks.sort_by_key(|check| {
        (
            order(check),
            check["workflow"].as_str().unwrap_or_default().to_owned(),
            check["name"].as_str().unwrap_or_default().to_owned(),
        )
    });
    Ok(json!({
        "number": pr["number"].as_u64().or(number.parse().ok()),
        "draft": pr["isDraft"],
        "state": pr["state"],
        "review": pr["reviewDecision"],
        "mergeable": pr["mergeable"],
        "checks": checks,
    }))
}

/// `dev/pr/checkLog`: a job of GitHub Actions: its steps, and once it is done
/// its log, that of the failed steps when it failed, cut to its end.
pub async fn log(root: &Path, job: Job) -> Result<Value, RpcError> {
    let repo = job.repo.or_else(|| super::comments::repo_of(root));
    let gh = Gh::new(root, repo.as_deref());
    let id = job.job.to_string();
    let endpoint = format!("repos/{{owner}}/{{repo}}/actions/jobs/{id}");
    let found: Value = gh.json(&["api", &endpoint]).await?;
    let steps: Vec<Value> = found["steps"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|step| {
            json!({
                "name": step["name"],
                "state": state(&json!({
                    "status": step["status"].as_str().map(str::to_uppercase),
                    "conclusion": step["conclusion"].as_str().map(str::to_uppercase),
                })),
            })
        })
        .collect();
    let done = found["status"] == "completed";
    let failed = done && !matches!(found["conclusion"].as_str(), Some("success" | "skipped"));
    let mut log = None;
    if done {
        let which = if failed { "--log-failed" } else { "--log" };
        let text = gh.text(&["run", "view", "--job", &id, which]).await?;
        // Each line starts with the job's name and the step's: the step's is enough.
        let mut lines: Vec<&str> = text
            .lines()
            .map(|line| line.split_once('\t').map_or(line, |(_, rest)| rest))
            .collect();
        let mut size = 0;
        let kept = lines
            .iter()
            .rev()
            .take_while(|line| {
                size += line.len() + 1;
                size <= LOG
            })
            .count();
        let cut = lines.len() - kept;
        lines.drain(..cut);
        log = Some(json!({ "lines": lines, "cut": cut > 0, "failed_only": failed }));
    }
    Ok(json!({
        "name": found["name"],
        "url": found["html_url"],
        "done": done,
        "failed": failed,
        "steps": steps,
        "log": log,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_check_is_passed_failed_running_or_skipped() {
        let run =
            |status: &str, conclusion: &str| json!({ "status": status, "conclusion": conclusion });
        assert_eq!(state(&run("COMPLETED", "SUCCESS")), "passed");
        assert_eq!(state(&run("COMPLETED", "FAILURE")), "failed");
        assert_eq!(state(&run("COMPLETED", "CANCELLED")), "failed");
        assert_eq!(state(&run("COMPLETED", "SKIPPED")), "skipped");
        assert_eq!(state(&run("IN_PROGRESS", "")), "running");
        assert_eq!(state(&run("QUEUED", "")), "running");
        assert_eq!(state(&json!({ "state": "SUCCESS" })), "passed");
        assert_eq!(state(&json!({ "state": "PENDING" })), "running");
        assert_eq!(state(&json!({ "state": "ERROR" })), "failed");
    }

    #[test]
    fn a_job_is_read_from_its_link() {
        let url = "https://github.com/acme/widget/actions/runs/123/job/4567?pr=1";
        assert_eq!(job(url), Some(4567));
        assert_eq!(job("https://ci.example.com/build/9"), None);
    }
}

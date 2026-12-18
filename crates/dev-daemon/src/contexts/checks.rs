//! The checks of a PR, as GitHub rolls them up, and what a job of GitHub
//! Actions says: its steps while it runs, its log once it is done. GitHub
//! serves no log of a job that runs: its steps are what can be followed.

use std::path::Path;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};

use super::gh::Gh;
use crate::changes::{self, Rebased};
use crate::snapshot::Repo;
use crate::state::Daemon;
use crate::wire::RpcError;

/// The most of a log sent to an editor, its end.
const LOG: usize = 400_000;

#[derive(Deserialize)]
pub struct Of {
    /// The PR, when it is not the one of the root's context or branch.
    pub(super) number: Option<u64>,
    pub(super) repo: Option<String>,
}

#[derive(Deserialize)]
pub struct Job {
    job: u64,
    repo: Option<String>,
}

/// `passed`, `failed`, `cancelled`, `running` or `skipped`, from a check run's status and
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
        "CANCELLED" => "cancelled",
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
/// those that run; with whether it is a draft and what its reviews decided,
/// and, for a PR of a stack of GitHub's, the `stack`: its `number`, the PR's
/// `position` in it from the bottom and its `size`.
pub async fn checks(root: &Path, of: Of) -> Result<Value, RpcError> {
    let number = match of.number {
        Some(number) => number,
        None => super::comments::pr_number(root).await?,
    };
    let repo = of.repo.or_else(|| super::comments::repo_of(root));
    let number = number.to_string();
    let gh = Gh::new(root, repo.as_deref());
    let stacked = format!("repos/{{owner}}/{{repo}}/pulls/{number}");
    // Only the REST API tells the stack.
    let view = [
        "pr",
        "view",
        &number,
        "--json",
        "statusCheckRollup,isDraft,reviewDecision,mergeable,mergeStateStatus,state,headRefOid,headRefName,isCrossRepository",
    ];
    let of_stack = ["api", &stacked, "--jq", ".stack"];
    let (pr, stack) = tokio::join!(gh.json::<Value>(&view), gh.json::<Value>(&of_stack));
    let pr = pr?;
    let stack = stack.ok().filter(|stack| stack["number"].is_u64());
    // Only the runs of a fork's PR wait for an approval.
    let awaiting = if pr["isCrossRepository"] == true && pr["state"] == "OPEN" {
        let gh = Gh::new(root, repo.as_deref());
        awaiting(&gh, pr["headRefOid"].as_str().unwrap_or_default())
            .await
            .unwrap_or_default()
    } else {
        Vec::new()
    };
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
        Some("cancelled") => 1,
        Some("running") => 2,
        Some("passed") => 3,
        _ => 4,
    };
    checks.sort_by_key(|check| {
        (
            order(check),
            check["workflow"].as_str().unwrap_or_default().to_owned(),
            check["name"].as_str().unwrap_or_default().to_owned(),
        )
    });
    let mut merge = readiness(&pr, &checks, awaiting.len());
    if merge["why"] == UNTOLD
        && let Some(why) = workflow_scope(root, repo.as_deref(), &number).await
    {
        merge["why"] = why.into();
        merge["admin"] = false.into();
    }
    let behind = behind(root, &pr).await;
    Ok(json!({
        "number": pr["number"].as_u64().or(number.parse().ok()),
        "behind": behind,
        "stack": stack.map(|stack| json!({
            "number": stack["number"],
            "position": stack["position"],
            "size": stack["size"],
        })),
        "draft": pr["isDraft"],
        "state": pr["state"],
        "review": pr["reviewDecision"],
        "mergeable": pr["mergeable"],
        "merge": merge,
        "checks": checks,
        "awaiting": awaiting
            .iter()
            .map(|(_, name)| name.as_str())
            .collect::<Vec<_>>(),
    }))
}

/// The runs of GitHub Actions on commit `head` that wait for a maintainer's
/// approval, as a fork's do: their ids and the names of their workflows.
async fn awaiting(gh: &Gh<'_>, head: &str) -> Result<Vec<(u64, String)>, RpcError> {
    let endpoint = format!(
        "repos/{{owner}}/{{repo}}/actions/runs?head_sha={head}&status=action_required&per_page=100"
    );
    let found: Value = gh.json(&["api", &endpoint]).await?;
    Ok(found["workflow_runs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|run| {
            let name = run["name"].as_str().unwrap_or("workflow").to_owned();
            Some((run["id"].as_u64()?, name))
        })
        .collect())
}

#[derive(Deserialize)]
pub struct Approve {
    #[serde(flatten)]
    of: Of,
    #[serde(default)]
    confirm: bool,
}

/// `dev/pr/approveRuns`: lets the workflows of the PR's head that wait for an
/// approval run. Without `confirm`, nothing.
pub async fn approve_runs(root: &Path, approve: Approve) -> Result<Value, RpcError> {
    if !approve.confirm {
        return Err(RpcError::new(
            "approving runs a contributor's code in the repository's CI: ask the user, then send confirm: true",
        ));
    }
    let number = named(root, &approve.of).await?;
    let repo = approve.of.repo.or_else(|| super::comments::repo_of(root));
    let gh = Gh::new(root, repo.as_deref());
    let pr: Value = gh
        .json(&["pr", "view", &number, "--json", "headRefOid"])
        .await?;
    let runs = awaiting(&gh, pr["headRefOid"].as_str().unwrap_or_default()).await?;
    if runs.is_empty() {
        return Err(RpcError::new(
            "no workflow of this PR waits for an approval",
        ));
    }
    for (run, _) in &runs {
        let endpoint = format!("repos/{{owner}}/{{repo}}/actions/runs/{run}/approve");
        gh.text(&["api", "--method", "POST", &endpoint]).await?;
    }
    Ok(json!({ "runs": runs.len() }))
}

/// How the tree at `root`, on the branch of the open PR `pr` or detached, is
/// behind the head GitHub has: `{kind, head, commits?}`, `kind` being `forward`
/// when its `commits` only add to the tree's, `rewritten` when they replace
/// some of them, `moved` when they were not fetched yet, which tells neither.
/// None when the tree has that head, or more, or is no tree of the PR's.
async fn behind(root: &Path, pr: &Value) -> Option<Value> {
    let new = pr["headRefOid"]
        .as_str()
        .filter(|_| pr["state"] == "OPEN")?;
    let repo = Repo::open(root).await.ok()?;
    let git = async |args: &[&str]| repo.git(args, &[]).await.map(|out| out.trim().to_owned());
    let branch = git(&["branch", "--show-current"]).await.ok()?;
    if !branch.is_empty() && pr["headRefName"] != branch.as_str() {
        return None;
    }
    let old = git(&["rev-parse", "HEAD"]).await.ok()?;
    if old == new {
        return None;
    }
    if git(&["cat-file", "-e", &format!("{new}^{{commit}}")])
        .await
        .is_err()
    {
        return Some(json!({ "kind": "moved", "head": new }));
    }
    let ancestor =
        async |a: &str, b: &str| git(&["merge-base", "--is-ancestor", a, b]).await.is_ok();
    if ancestor(new, &old).await {
        return None;
    }
    if !ancestor(&old, new).await {
        return Some(json!({ "kind": "rewritten", "head": new }));
    }
    let commits = git(&["rev-list", "--count", &format!("{old}..{new}")])
        .await
        .ok()
        .and_then(|count| count.parse::<u64>().ok());
    Some(json!({ "kind": "forward", "commits": commits, "head": new }))
}

/// What is said of a PR GitHub blocks without a review or a check in the way.
const UNTOLD: &str = "a rule of the repository is not met";

/// Why GitHub blocks a PR nothing is seen to block, when it is the login of
/// `gh`: GitHub lets a token merge changes to workflow files only with the
/// `workflow` scope, and tells one without it that the PR is blocked, which
/// its own page, that needs no such scope, does not show. An admin's merge
/// fails the same way. None when the PR changes no workflow, the login has
/// the scope, or either could not be read.
async fn workflow_scope(root: &Path, repo: Option<&str>, number: &str) -> Option<String> {
    let files = [
        "pr",
        "view",
        number,
        "--json",
        "files",
        "--jq",
        ".files[].path",
    ];
    let (files, user) = tokio::join!(
        Gh::new(root, repo).text(&files),
        Gh::new(root, repo).text(&["api", "-i", "user"])
    );
    let workflows = files
        .ok()?
        .lines()
        .any(|path| path.starts_with(".github/workflows/"));
    let user = user.ok()?;
    let scopes = user.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("x-oauth-scopes").then_some(value)
    })?;
    let scoped = scopes.split(',').any(|scope| scope.trim() == "workflow");
    (workflows && !scoped).then(|| {
        "it changes workflow files and the login of gh lacks the workflow scope: \
         run `gh auth refresh -h github.com -s workflow`"
            .to_owned()
    })
}

/// Whether GitHub would merge the PR now, as its merge button tells it, and
/// in a few words what stands in the way, or what to know when nothing does.
fn readiness(pr: &Value, checks: &[Value], awaiting: usize) -> Value {
    let count = |state: &str| {
        checks
            .iter()
            .filter(|check| check["state"] == state)
            .count()
    };
    let mut said: Vec<String> = ["failed", "cancelled", "running"]
        .into_iter()
        .filter_map(|state| {
            Some(format!(
                "{} {state}",
                Some(count(state)).filter(|n| *n > 0)?
            ))
        })
        .collect();
    if awaiting > 0 {
        said.push(format!("{awaiting} awaiting approval"));
    }
    let waiting = (!said.is_empty()).then(|| said.join(", "));
    let review = match pr["reviewDecision"].as_str() {
        Some("REVIEW_REQUIRED") => Some("a review is required"),
        Some("CHANGES_REQUESTED") => Some("changes are requested"),
        _ => None,
    };
    let (ready, why) = match (pr["state"].as_str(), pr["mergeStateStatus"].as_str()) {
        (Some("MERGED"), _) => (false, "merged".to_owned()),
        (Some("CLOSED"), _) => (false, "closed".to_owned()),
        _ if pr["isDraft"] == true => (false, "a draft".to_owned()),
        (_, Some("CLEAN" | "HAS_HOOKS")) => (true, String::new()),
        // GitHub merges it: the checks that fail are not required.
        (_, Some("UNSTABLE")) => (
            true,
            waiting.map_or_else(String::new, |checks| {
                format!("checks not required: {checks}")
            }),
        ),
        (_, Some("DIRTY")) => (false, "conflicts with its base".to_owned()),
        (_, Some("BEHIND")) => (false, "behind its base".to_owned()),
        (_, Some("BLOCKED")) => {
            let mut why: Vec<String> = Vec::new();
            why.extend(review.map(str::to_owned));
            why.extend(waiting.map(|checks| format!("checks: {checks}")));
            if why.is_empty() {
                why.push(UNTOLD.to_owned());
            }
            (false, why.join(", "))
        }
        _ => (false, "GitHub has not said yet".to_owned()),
    };
    json!({ "ready": ready, "why": why })
}

#[derive(Deserialize)]
pub struct Merge {
    number: Option<u64>,
    repo: Option<String>,
    #[serde(default)]
    confirm: bool,
    /// Merges though a rule of the repository is not met, as an admin of it can.
    #[serde(default)]
    admin: bool,
}

/// How long a merge GitHub makes in the background is waited for, and how
/// often it is asked about.
const MERGING: Duration = Duration::from_secs(60);
const ASKED: Duration = Duration::from_secs(2);

/// Merges a PR of a stack, which GitHub only does in the background: asked,
/// then waited for. Still pending after [`MERGING`], it is told as such.
async fn merge_stacked(
    gh: Gh<'_>,
    number: &str,
    method: &str,
    admin: bool,
) -> Result<Value, RpcError> {
    let endpoint = format!("repos/{{owner}}/{{repo}}/pulls/{number}/merge-async");
    let method_field = format!("merge_method={method}");
    let mut args = vec!["api", "--method", "PUT", &endpoint, "-f", &method_field];
    if admin {
        args.extend(["-F", "bypass_rules=true"]);
    }
    let mut asked: Value = gh.json(&args).await?;
    let started = Instant::now();
    while asked["status"] == "pending" && started.elapsed() < MERGING {
        let Some(uuid) = asked["details"]["uuid"].as_str() else {
            break;
        };
        tokio::time::sleep(ASKED).await;
        asked = gh.json(&["api", &format!("{endpoint}/{uuid}")]).await?;
    }
    let message = asked["details"]["message"].as_str().unwrap_or_default();
    match asked["status"].as_str() {
        Some("merged") => Ok(json!({ "merged": true, "method": method })),
        Some("enqueued") => Ok(json!({ "merged": false, "method": method, "status": "queued" })),
        Some("pending") => Ok(json!({ "merged": false, "method": method, "status": "pending" })),
        _ => Err(RpcError::new(format!("GitHub did not merge it: {message}"))),
    }
}

/// `dev/pr/merge`: merges the PR the way its repository allows: squashed
/// where it may be, else rebased, else with a merge commit; a PR of a stack
/// with those under it, as GitHub does. Without `confirm`, nothing.
pub async fn merge(root: &Path, merge: Merge) -> Result<Value, RpcError> {
    if !merge.confirm {
        return Err(RpcError::new(
            "merging a PR changes its repository on GitHub: ask the user, then send confirm: true",
        ));
    }
    let number = match merge.number {
        Some(number) => number,
        None => super::comments::pr_number(root).await?,
    };
    let repo = merge.repo.or_else(|| super::comments::repo_of(root));
    let gh = Gh::new(root, repo.as_deref());
    let allowed: Value = gh.json(&["api", "repos/{owner}/{repo}"]).await?;
    let (method, flag) = if allowed["allow_squash_merge"] == true {
        ("squash", "--squash")
    } else if allowed["allow_rebase_merge"] == true {
        ("rebase", "--rebase")
    } else {
        ("merge", "--merge")
    };
    let number = number.to_string();
    let mut args = vec!["pr", "merge", number.as_str(), flag];
    if merge.admin {
        args.push("--admin");
    }
    match gh.text(&args).await {
        Ok(_) => Ok(json!({ "merged": true, "method": method })),
        Err(error) if error.message.contains("asynchronous merge") => {
            merge_stacked(gh, &number, method, merge.admin).await
        }
        Err(error) => Err(error),
    }
}

/// `dev/pr/stack`: the stack of GitHub's the PR is in: its `number` and its
/// `prs` from the bottom, each `{number, title, branch, state, draft}`, the
/// state `open`, `merged` or `closed`, and the branch it is made to, `base`.
/// `{}` for a PR of no stack.
pub async fn stack(root: &Path, of: Of) -> Result<Value, RpcError> {
    let number = named(root, &of).await?;
    let repo = of.repo.or_else(|| super::comments::repo_of(root));
    let gh = Gh::new(root, repo.as_deref());
    let pr = format!("repos/{{owner}}/{{repo}}/pulls/{number}");
    let within: Value = gh.json(&["api", &pr, "--jq", ".stack"]).await?;
    let Some(stack) = within["number"].as_u64() else {
        return Ok(json!({}));
    };
    let whole: Value = gh
        .json(&["api", &format!("repos/{{owner}}/{{repo}}/stacks/{stack}")])
        .await?;
    let prs: Vec<Value> = whole["pull_requests"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|pr| {
            let state = match pr["state"].as_str() {
                Some("open") => "open",
                _ if pr["merged_at"].is_string() => "merged",
                _ => "closed",
            };
            json!({
                "number": pr["number"],
                "title": pr["title"],
                "branch": pr["head"]["ref"],
                "state": state,
                "draft": pr["draft"],
            })
        })
        .collect();
    Ok(json!({ "number": stack, "base": whole["base"]["ref"], "prs": prs }))
}

/// The PR `of` names, else that of the root's context or branch, as `gh` takes it.
async fn named(root: &Path, of: &Of) -> Result<String, RpcError> {
    Ok(match of.number {
        Some(number) => number,
        None => super::comments::pr_number(root).await?,
    }
    .to_string())
}

const CONVERSATION: &str = "query($owner: String!, $name: String!, $number: Int!) { \
    repository(owner: $owner, name: $name) { pullRequest(number: $number) { \
    number title body url state isDraft baseRefName headRefName createdAt author { login } \
    additions deletions changedFiles \
    comments(first: 100) { pageInfo { hasNextPage } \
    nodes { author { login } body createdAt } } \
    reviews(first: 100) { pageInfo { hasNextPage } \
    nodes { id author { login } state body submittedAt } } \
    reviewThreads(first: 100) { pageInfo { hasNextPage } \
    nodes { id path line startLine originalLine isResolved isOutdated \
    comments(first: 50) { nodes { author { login } body createdAt diffHunk \
    pullRequestReview { id } } } } } } } }";

/// The lines of a thread's diff hunk shown above it: its last ones.
const HUNK: usize = 4;

/// `dev/pr/describe`: what the PR says of itself (its title, its description,
/// who opened it, where it is on GitHub, the lines it adds and deletes and in
/// how many files) and what was said of it, as
/// `entries` in the order of time: a `comment`, a `review` with the threads it
/// opened, or a `thread` of a review that is not listed. `truncated` when
/// GitHub has more than the first hundred of a sort.
pub async fn describe(root: &Path, of: Of) -> Result<Value, RpcError> {
    let number = named(root, &of).await?;
    let repo = of.repo.or_else(|| super::comments::repo_of(root));
    let answer: Value = Gh::new(root, repo.as_deref())
        .json(&[
            "api",
            "graphql",
            "-F",
            "owner={owner}",
            "-F",
            "name={repo}",
            "-F",
            &format!("number={number}"),
            "-f",
            &format!("query={CONVERSATION}"),
        ])
        .await?;
    let pr = &answer["data"]["repository"]["pullRequest"];
    if pr.is_null() {
        return Err(RpcError::new(format!(
            "GitHub has no PR #{number} in this repository"
        )));
    }
    let login = |author: &Value| author["login"].as_str().unwrap_or("ghost").to_owned();
    let nodes = |field: &str| pr[field]["nodes"].as_array().cloned().unwrap_or_default();
    let truncated = ["comments", "reviews", "reviewThreads"]
        .iter()
        .any(|field| pr[*field]["pageInfo"]["hasNextPage"] == true);

    let mut entries: Vec<Value> = nodes("comments")
        .iter()
        .map(|comment| {
            json!({
                "kind": "comment",
                "author": login(&comment["author"]),
                "at": comment["createdAt"],
                "body": comment["body"],
            })
        })
        .collect();
    let mut reviews: Vec<(String, Value, Vec<Value>)> = nodes("reviews")
        .iter()
        .filter(|review| review["state"] != "PENDING")
        .map(|review| {
            let entry = json!({
                "kind": "review",
                "author": login(&review["author"]),
                "at": review["submittedAt"],
                "state": review["state"],
                "body": review["body"],
            });
            let id = review["id"].as_str().unwrap_or_default().to_owned();
            (id, entry, Vec::new())
        })
        .collect();
    for thread in nodes("reviewThreads") {
        let comments = thread["comments"]["nodes"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let Some(first) = comments.first() else {
            continue;
        };
        let hunk: Vec<&str> = first["diffHunk"]
            .as_str()
            .unwrap_or_default()
            .lines()
            .collect();
        let mut entry = json!({
            "kind": "thread",
            "id": thread["id"],
            "path": thread["path"],
            "line": if thread["line"].is_null() { &thread["originalLine"] } else { &thread["line"] },
            "resolved": thread["isResolved"],
            "outdated": thread["isOutdated"],
            "author": login(&first["author"]),
            "at": first["createdAt"],
            "hunk": hunk[hunk.len().saturating_sub(HUNK)..],
            "comments": comments
                .iter()
                .map(|comment| {
                    json!({
                        "author": login(&comment["author"]),
                        "at": comment["createdAt"],
                        "body": comment["body"],
                    })
                })
                .collect::<Vec<_>>(),
        });
        if let (Some(start), Some(line)) = (thread["startLine"].as_u64(), thread["line"].as_u64())
            && start < line
        {
            entry["start_line"] = start.into();
        }
        let of = first["pullRequestReview"]["id"].as_str();
        match reviews.iter_mut().find(|(id, ..)| Some(id.as_str()) == of) {
            Some((.., threads)) => threads.push(entry),
            None => entries.push(entry),
        }
    }
    // A review that says nothing, opens no thread and is a mere comment adds nothing.
    entries.extend(reviews.into_iter().filter_map(|(_, mut entry, threads)| {
        let said = entry["body"].as_str().is_some_and(|body| !body.is_empty());
        if !said && threads.is_empty() && entry["state"] == "COMMENTED" {
            return None;
        }
        entry["threads"] = threads.into();
        Some(entry)
    }));
    entries.sort_by(|a, b| a["at"].as_str().cmp(&b["at"].as_str()));
    Ok(json!({
        "number": pr["number"],
        "title": pr["title"],
        "body": pr["body"],
        "author": login(&pr["author"]),
        "created": pr["createdAt"],
        "url": pr["url"],
        "base": pr["baseRefName"],
        "branch": pr["headRefName"],
        "state": pr["state"],
        "draft": pr["isDraft"],
        "additions": pr["additions"],
        "deletions": pr["deletions"],
        "files": pr["changedFiles"],
        "entries": entries,
        "truncated": truncated,
    }))
}

#[derive(Deserialize)]
pub struct Close {
    #[serde(flatten)]
    of: Of,
    #[serde(default)]
    confirm: bool,
}

/// `dev/pr/close`: closes the PR without merging it. Without `confirm`, nothing.
pub async fn close(root: &Path, close: Close) -> Result<Value, RpcError> {
    if !close.confirm {
        return Err(RpcError::new(
            "closing a PR changes it on GitHub: ask the user, then send confirm: true",
        ));
    }
    let number = named(root, &close.of).await?;
    let repo = close.of.repo.or_else(|| super::comments::repo_of(root));
    Gh::new(root, repo.as_deref())
        .text(&["pr", "close", &number])
        .await?;
    Ok(json!({ "closed": true }))
}

#[derive(Deserialize)]
pub struct Say {
    #[serde(flatten)]
    of: Of,
    body: String,
    #[serde(default)]
    confirm: bool,
}

/// `dev/pr/say`: adds a comment to the PR's conversation, the one of its page
/// and not of a line of its diff: `{url}`. Without `confirm`, nothing.
pub async fn say(root: &Path, say: Say) -> Result<Value, RpcError> {
    if !say.confirm {
        return Err(RpcError::new(
            "a comment is posted on GitHub: ask the user, then send confirm: true",
        ));
    }
    if say.body.trim().is_empty() {
        return Err(RpcError::invalid_params("the comment is empty"));
    }
    let number = named(root, &say.of).await?;
    let repo = say.of.repo.or_else(|| super::comments::repo_of(root));
    let endpoint = format!("repos/{{owner}}/{{repo}}/issues/{number}/comments");
    let posted: Value = Gh::new(root, repo.as_deref())
        .send(
            &["api", "--method", "POST", &endpoint, "--input", "-"],
            &json!({ "body": say.body.trim() }),
        )
        .await?;
    Ok(json!({ "url": posted["html_url"] }))
}

#[derive(Deserialize)]
pub struct Sync {
    #[serde(flatten)]
    pub(super) of: Of,
    /// Takes the PR's head though commits of this tree are not in it.
    #[serde(default)]
    pub(super) force: bool,
    /// Only takes commits that add to the tree's: a head rewritten on GitHub
    /// is told (`rewritten`) and left for the user to take.
    #[serde(default)]
    pub(super) forward: bool,
}

/// `dev/pr/sync`: brings the tree at `root`, on the PR's branch or detached at
/// its head, to the head GitHub has, fetched as `refs/pull/N/head` whatever
/// the branch tracks. `state` tells what was done: `current`, `forwarded`,
/// `ahead` (nothing to take), `reset` after a rebase or a forced push there
/// (`rewritten`, nothing done, with `forward`),
/// or `diverged` when `mine` commits of this tree are not in the PR's, by
/// their patches, and were never pushed: those are only left behind with
/// `force`. What a reset
/// leaves is kept under `backup`. A tree with uncommitted changes is refused.
pub async fn sync(daemon: &Daemon, root: &Path, sync: Sync) -> Result<Value, RpcError> {
    let number = named(root, &sync.of).await?;
    let slug = sync.of.repo.or_else(|| super::comments::repo_of(root));
    let pr: Value = Gh::new(root, slug.as_deref())
        .json(&["pr", "view", &number, "--json", "headRefName"])
        .await?;
    let repo = Repo::open(root).await?;
    let git = async |args: &[&str]| repo.git(args, &[]).await.map(|out| out.trim().to_owned());
    let branch = git(&["branch", "--show-current"]).await?;
    let theirs = pr["headRefName"].as_str().unwrap_or_default();
    if !branch.is_empty() && branch != theirs {
        return Err(RpcError::new(format!(
            "this tree is on {branch}, not on {theirs}, the branch of PR #{number}"
        )));
    }
    if !git(&["status", "--porcelain", "--untracked-files=no"])
        .await?
        .is_empty()
    {
        return Err(RpcError::new(
            "this tree has uncommitted changes: commit or stash them, then sync again",
        ));
    }
    let remote = super::base_remote(&repo).await?.name;
    let fetched = format!("refs/dev/pr-head/{number}");
    let spec = format!("+refs/pull/{number}/head:{fetched}");
    let ancestor =
        async |a: &str, b: &str| git(&["merge-base", "--is-ancestor", a, b]).await.is_ok();
    let old = git(&["rev-parse", "HEAD"]).await?;
    // What the tree has was pushed already when a head the PR had, or one its
    // branch tracked, holds it: it is then no work of the tree's own, though a
    // head amended since no longer has its patch.
    let mut heads = git(&["rev-parse", "-q", "--verify", &fetched])
        .await
        .map(|head| vec![head])
        .unwrap_or_default();
    if let Ok(tracked) = git(&["rev-list", "-g", "-n", "50", "@{upstream}"]).await {
        heads.extend(tracked.lines().map(str::to_owned));
    }
    let mut pushed = false;
    for head in &heads {
        if ancestor(&old, head).await {
            pushed = true;
            break;
        }
    }
    git(&["fetch", "--no-tags", &remote, &spec]).await?;
    let new = git(&["rev-parse", &fetched]).await?;
    let count = async |range: String| {
        let counted = git(&["rev-list", "--count", &range]).await;
        counted
            .ok()
            .and_then(|n| n.parse::<u64>().ok())
            .unwrap_or(0)
    };
    let take = async || {
        let before = repo.snapshot().await?;
        if branch.is_empty() {
            git(&["checkout", "-q", "--detach", &new]).await?;
        } else {
            git(&["reset", "-q", "--hard", &new]).await?;
            // What the branch tracks follows, for the tools that compare with it.
            if let Ok(upstream) = git(&["rev-parse", "--symbolic-full-name", "@{upstream}"]).await
                && upstream.starts_with("refs/remotes/")
            {
                git(&["update-ref", &upstream, &new]).await?;
            }
        }
        // What the PR brought is its review's, not a change made here to review.
        let moved = Rebased {
            before: &before,
            base: &old,
            onto: &new,
            into: theirs,
        };
        if let Err(error) = changes::rebased(&daemon.tree(root), &repo, moved).await {
            tracing::warn!(
                "cannot keep the review of {} as it was: {error:#}",
                root.display()
            );
        }
        anyhow::Ok(())
    };
    if old == new {
        return Ok(json!({ "state": "current", "head": new }));
    }
    if ancestor(&new, &old).await {
        let commits = count(format!("{new}..{old}")).await;
        return Ok(json!({ "state": "ahead", "commits": commits, "head": new }));
    }
    if ancestor(&old, &new).await {
        take().await?;
        let commits = count(format!("{old}..{new}")).await;
        return Ok(json!({ "state": "forwarded", "commits": commits, "head": new }));
    }
    if sync.forward {
        return Ok(json!({ "state": "rewritten", "head": new }));
    }
    let mine = match pushed {
        true => 0,
        false => git(&["cherry", &new, &old])
            .await?
            .lines()
            .filter(|line| line.starts_with('+'))
            .count(),
    };
    if mine > 0 && !sync.force {
        return Ok(json!({ "state": "diverged", "mine": mine, "head": new }));
    }
    let backup = format!("refs/dev/backup/pr-{number}");
    git(&["update-ref", &backup, &old]).await?;
    take().await?;
    Ok(json!({ "state": "reset", "mine": mine, "backup": backup, "head": new }))
}

/// `dev/pr/rerequest`: asks again for the review of those who reviewed the PR
/// already, its author aside: `{reviewers}`, their logins.
pub async fn rerequest(root: &Path, of: Of) -> Result<Value, RpcError> {
    let number = named(root, &of).await?;
    let repo = of.repo.or_else(|| super::comments::repo_of(root));
    let gh = Gh::new(root, repo.as_deref());
    let pr: Value = gh
        .json(&["pr", "view", &number, "--json", "latestReviews,author"])
        .await?;
    let author = pr["author"]["login"].as_str().unwrap_or_default();
    let mut reviewers: Vec<&str> = pr["latestReviews"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|review| review["author"]["login"].as_str())
        .filter(|login| *login != author && !login.is_empty())
        .collect();
    reviewers.sort_unstable();
    reviewers.dedup();
    if reviewers.is_empty() {
        return Err(RpcError::new("nobody reviewed this PR yet"));
    }
    let endpoint = format!("repos/{{owner}}/{{repo}}/pulls/{number}/requested_reviewers");
    let fields: Vec<String> = reviewers
        .iter()
        .map(|login| format!("reviewers[]={login}"))
        .collect();
    let mut args = vec!["api", "--method", "POST", endpoint.as_str()];
    for field in &fields {
        args.extend(["-f", field.as_str()]);
    }
    gh.text(&args).await?;
    Ok(json!({ "reviewers": reviewers }))
}

/// The run of GitHub Actions a check's link leads to.
fn run(url: &str) -> Option<u64> {
    let (_, rest) = url.split_once("/actions/runs/")?;
    rest.split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

/// `dev/pr/rerun`: runs again the jobs of the PR's head that failed or were
/// cancelled, in each run of GitHub Actions that has some.
pub async fn rerun(root: &Path, of: Of) -> Result<Value, RpcError> {
    let number = match of.number {
        Some(number) => number,
        None => super::comments::pr_number(root).await?,
    };
    let repo = of.repo.or_else(|| super::comments::repo_of(root));
    let gh = Gh::new(root, repo.as_deref());
    let number = number.to_string();
    let pr: Value = gh
        .json(&["pr", "view", &number, "--json", "statusCheckRollup"])
        .await?;
    let mut runs: Vec<u64> = pr["statusCheckRollup"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|check| matches!(state(check), "failed" | "cancelled"))
        .filter_map(|check| run(check["detailsUrl"].as_str()?))
        .collect();
    runs.sort_unstable();
    runs.dedup();
    if runs.is_empty() {
        return Err(RpcError::new(
            "no job of GitHub Actions failed or was cancelled on this PR",
        ));
    }
    for run in &runs {
        gh.text(&["run", "rerun", &run.to_string(), "--failed"])
            .await?;
    }
    Ok(json!({ "runs": runs.len() }))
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
        assert_eq!(state(&run("COMPLETED", "CANCELLED")), "cancelled");
        assert_eq!(state(&run("COMPLETED", "TIMED_OUT")), "failed");
        assert_eq!(state(&run("COMPLETED", "SKIPPED")), "skipped");
        assert_eq!(state(&run("IN_PROGRESS", "")), "running");
        assert_eq!(state(&run("QUEUED", "")), "running");
        assert_eq!(state(&json!({ "state": "SUCCESS" })), "passed");
        assert_eq!(state(&json!({ "state": "PENDING" })), "running");
        assert_eq!(state(&json!({ "state": "ERROR" })), "failed");
    }

    #[test]
    fn a_pr_is_ready_to_merge_as_github_s_button_says() {
        let check = |state: &str| json!({ "state": state });
        let pr =
            |status: &str| json!({ "state": "OPEN", "isDraft": false, "mergeStateStatus": status });
        let said = |pr: &Value, checks: &[Value]| {
            let told = readiness(pr, checks, 0);
            (
                told["ready"] == true,
                told["why"].as_str().unwrap().to_owned(),
            )
        };
        assert_eq!(
            said(&pr("CLEAN"), &[check("passed")]),
            (true, String::new())
        );
        assert_eq!(
            said(&pr("UNSTABLE"), &[check("failed"), check("passed")]),
            (true, "checks not required: 1 failed".to_owned())
        );
        let mut blocked = pr("BLOCKED");
        blocked["reviewDecision"] = "REVIEW_REQUIRED".into();
        assert_eq!(
            said(
                &blocked,
                &[
                    check("failed"),
                    check("cancelled"),
                    check("running"),
                    check("running")
                ]
            ),
            (
                false,
                "a review is required, checks: 1 failed, 1 cancelled, 2 running".to_owned()
            )
        );
        assert_eq!(
            said(&pr("DIRTY"), &[]),
            (false, "conflicts with its base".to_owned())
        );
        assert_eq!(
            said(&pr("BEHIND"), &[]),
            (false, "behind its base".to_owned())
        );
        let mut draft = pr("CLEAN");
        draft["isDraft"] = true.into();
        assert_eq!(said(&draft, &[]), (false, "a draft".to_owned()));
        assert_eq!(
            said(&json!({ "state": "MERGED" }), &[]),
            (false, "merged".to_owned())
        );
    }

    #[test]
    fn a_job_is_read_from_its_link() {
        let url = "https://github.com/acme/widget/actions/runs/123/job/4567?pr=1";
        assert_eq!(job(url), Some(4567));
        assert_eq!(job("https://ci.example.com/build/9"), None);
        assert_eq!(run(url), Some(123));
        assert_eq!(run("https://ci.example.com/build/9"), None);
    }
}

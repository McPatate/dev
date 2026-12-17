//! A PR's review conversations on GitHub, and the review the user writes in his
//! editor. What he writes stays in [`PENDING`], in the root's stored conversation
//! directory, until he submits it as one review: `dev/pr/submit` makes it a draft
//! on GitHub with its line comments, adds the replies to that draft, then submits
//! it, deleting the draft if a step fails so that nothing is half posted.
//!
//! Paths are from the top of the repository, as GitHub has them.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::review::merge_base;
use super::{Gh, of};
use crate::changes::relative;
use crate::snapshot::Repo;
use crate::store;
use crate::wire::RpcError;

const PENDING: &str = "pr-review.json";

const THREADS: &str = "query($owner: String!, $name: String!, $number: Int!, \
    $threads: String, $reviews: String, $withThreads: Boolean!, $withReviews: Boolean!) { \
    viewer { login } \
    repository(owner: $owner, name: $name) { pullRequest(number: $number) { url \
    reviewThreads(first: 100, after: $threads) @include(if: $withThreads) { \
    pageInfo { hasNextPage endCursor } \
    nodes { id path line startLine diffSide isResolved isOutdated \
    comments(first: 100) { pageInfo { hasNextPage endCursor } nodes { ...comment } } } } \
    reviews(first: 100, after: $reviews) @include(if: $withReviews) { \
    pageInfo { hasNextPage endCursor } nodes { author { login } state body submittedAt } } } } } \
    fragment comment on PullRequestReviewComment { id author { login } body createdAt url }";

const MORE_COMMENTS: &str = "query($id: ID!, $after: String) { node(id: $id) { \
    ... on PullRequestReviewThread { comments(first: 100, after: $after) { \
    pageInfo { hasNextPage endCursor } nodes { ...comment } } } } } \
    fragment comment on PullRequestReviewComment { id author { login } body createdAt url }";

/// The last `dev/pr/threads` result of each root, with its PR's number.
static FETCHED: LazyLock<Mutex<HashMap<PathBuf, (u64, Value)>>> = LazyLock::new(Mutex::default);

fn fetched() -> MutexGuard<'static, HashMap<PathBuf, (u64, Value)>> {
    FETCHED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Serializes the changes of the pending reviews.
fn writing() -> MutexGuard<'static, ()> {
    static WRITING: Mutex<()> = Mutex::new(());
    WRITING.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Side {
    Left,
    #[default]
    Right,
}

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Event {
    Comment,
    Approve,
    RequestChanges,
}

/// A comment of the pending review, as `dev/pr/pending` lists it.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Comment {
    id: String,
    path: String,
    /// `None` for a reply to an outdated thread.
    line: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    start_line: Option<u64>,
    side: Side,
    body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    in_reply_to: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
struct Pending {
    /// The PR it is written for, once a comment says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    number: Option<u64>,
    /// The last local id given out.
    #[serde(default)]
    next: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    body: String,
    #[serde(default)]
    comments: Vec<Comment>,
}

impl Pending {
    fn is_empty(&self) -> bool {
        self.comments.is_empty() && self.body.is_empty()
    }

    /// Ties it to PR `number`, unless it holds what was written for another.
    fn claim(&mut self, number: u64) -> Result<(), RpcError> {
        match self.number {
            Some(other) if other != number && !self.comments.is_empty() => {
                Err(RpcError::new(format!(
                    "the pending review is for PR #{other}, not #{number}: submit or discard it first"
                )))
            }
            _ => {
                self.number = Some(number);
                Ok(())
            }
        }
    }

    fn add(&mut self, mut comment: Comment) -> String {
        self.next += 1;
        comment.id = format!("p{}", self.next);
        let id = comment.id.clone();
        self.comments.push(comment);
        id
    }

    fn get(&self, id: &str) -> Result<usize, RpcError> {
        self.comments
            .iter()
            .position(|comment| comment.id == id)
            .ok_or_else(|| RpcError::new(format!("there is no pending comment {id}")))
    }
}

fn load(dir: &Path) -> Result<Pending, RpcError> {
    let path = dir.join(PENDING);
    match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| {
            RpcError::new(format!(
                "the pending review in {} cannot be read, and is left as it is: {error}",
                path.display()
            ))
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Pending::default()),
        Err(error) => Err(RpcError::new(format!(
            "cannot read the pending review in {}: {error}",
            path.display()
        ))),
    }
}

/// Makes `change` to the pending review stored in `dir`, and stores it.
fn update<T>(
    dir: &Path,
    change: impl FnOnce(&mut Pending) -> Result<T, RpcError>,
) -> Result<T, RpcError> {
    let _writing = writing();
    let mut pending = load(dir)?;
    let result = change(&mut pending)?;
    let bytes = serde_json::to_vec_pretty(&pending).map_err(|e| RpcError::new(e.to_string()))?;
    store::write_private(&dir.join(PENDING), &bytes)
        .map_err(|error| RpcError::new(format!("cannot store the pending review: {error}")))?;
    Ok(result)
}

/// Why what is stored in `dir` holds a review the user has not submitted, if it does.
pub fn unsent(dir: &Path) -> Option<String> {
    match load(dir) {
        Ok(pending) if pending.is_empty() => None,
        Ok(pending) => {
            let count = pending.comments.len();
            let comments = if count == 1 { "comment" } else { "comments" };
            Some(format!(
                "it has a pending review not submitted ({count} {comments})"
            ))
        }
        Err(error) => Some(error.message),
    }
}

/// Forgets the threads fetched for the roots at or under `dir`.
pub fn forget(dir: &Path) {
    fetched().retain(|root, _| !root.starts_with(dir));
}

fn non_empty(body: String) -> Result<String, RpcError> {
    if body.trim().is_empty() {
        return Err(RpcError::invalid_params("the comment is empty"));
    }
    Ok(body)
}

#[derive(Deserialize)]
struct Number {
    number: u64,
}

/// The PR of `root`: its context's, else that of its branch, which `gh` looks up.
pub(super) async fn pr_number(root: &Path) -> Result<u64, RpcError> {
    if let Some(context) = of(root) {
        return context.number.ok_or_else(|| {
            RpcError::new("this context has no PR yet: create it with dev/context/createPr")
        });
    }
    let found: Number = Gh::new(root, None)
        .json(&["pr", "view", "--json", "number"])
        .await?;
    Ok(found.number)
}

/// The repository `gh` is to use for `root`: its context's, else the one `gh`
/// finds from `root`'s remotes.
pub(super) fn repo_of(root: &Path) -> Option<String> {
    of(root).map(|context| context.repo)
}

async fn repo(root: &Path) -> Result<Repo, RpcError> {
    Repo::open(root)
        .await
        .map_err(|error| RpcError::new(format!("the PR review is unavailable: {error:#}")))
}

/// A page of a connection: its nodes, and the cursor of the next page if any.
fn page(connection: &Value) -> (Vec<Value>, Option<String>) {
    let nodes = connection["nodes"].as_array().cloned().unwrap_or_default();
    let info = &connection["pageInfo"];
    let next = info["endCursor"]
        .as_str()
        .filter(|_| info["hasNextPage"] == true)
        .map(str::to_owned);
    (nodes, next)
}

fn login(author: &Value) -> &str {
    author["login"].as_str().unwrap_or("ghost")
}

fn comment_entry(node: &Value) -> Value {
    json!({
        "id": node["id"],
        "author": login(&node["author"]),
        "body": node["body"],
        "created": node["createdAt"],
        "url": node["url"],
    })
}

/// The `dev/pr/threads` result of PR `number`, all pages of it.
async fn fetch(root: &Path, number: u64) -> Result<Value, RpcError> {
    let repo = repo_of(root);
    let gh = Gh::new(root, repo.as_deref());
    let number_arg = format!("number={number}");
    let query = format!("query={THREADS}");
    let mut cursors: [Option<String>; 2] = [None, None];
    let mut more = [true, true];
    let mut nodes: [Vec<Value>; 2] = [Vec::new(), Vec::new()];
    let (mut url, mut viewer) = (Value::Null, Value::Null);
    while more.contains(&true) {
        let with = more.map(|more| more.to_string());
        let with = [
            format!("withThreads={}", with[0]),
            format!("withReviews={}", with[1]),
        ];
        let after = [
            cursors[0]
                .as_ref()
                .map(|cursor| format!("threads={cursor}")),
            cursors[1]
                .as_ref()
                .map(|cursor| format!("reviews={cursor}")),
        ];
        let mut args = vec![
            "api",
            "graphql",
            "-F",
            "owner={owner}",
            "-F",
            "name={repo}",
            "-F",
            &number_arg,
            "-F",
            &with[0],
            "-F",
            &with[1],
        ];
        for after in after.iter().flatten() {
            args.extend(["-f", after.as_str()]);
        }
        args.extend(["-f", &query]);
        let answer: Value = gh.json(&args).await?;
        let pr = &answer["data"]["repository"]["pullRequest"];
        if pr.is_null() {
            return Err(RpcError::new(format!(
                "GitHub has no PR #{number} in this repository"
            )));
        }
        (url, viewer) = (pr["url"].clone(), answer["data"]["viewer"]["login"].clone());
        for (index, field) in ["reviewThreads", "reviews"].into_iter().enumerate() {
            if !more[index] {
                continue;
            }
            let (found, next) = page(&pr[field]);
            nodes[index].extend(found);
            more[index] = next.is_some();
            cursors[index] = next;
        }
    }
    let [threads, reviews] = nodes;
    let mut listed = Vec::with_capacity(threads.len());
    for thread in threads {
        let (mut comments, mut next) = page(&thread["comments"]);
        while let Some(after) = next {
            let args = [
                "api",
                "graphql",
                "-f",
                &format!("id={}", thread["id"].as_str().unwrap_or_default()),
                "-f",
                &format!("after={after}"),
                "-f",
                &format!("query={MORE_COMMENTS}"),
            ];
            let answer: Value = gh.json(&args).await?;
            let found;
            (found, next) = page(&answer["data"]["node"]["comments"]);
            comments.extend(found);
        }
        let mut entry = json!({
            "id": thread["id"],
            "path": thread["path"],
            "line": thread["line"],
            "side": thread["diffSide"],
            "resolved": thread["isResolved"],
            "outdated": thread["isOutdated"],
            "comments": comments.iter().map(comment_entry).collect::<Vec<_>>(),
        });
        // GitHub gives a one-line thread its line as start line too.
        if let (Some(start), Some(line)) = (thread["startLine"].as_u64(), thread["line"].as_u64())
            && start < line
        {
            entry["start_line"] = start.into();
        }
        listed.push(entry);
    }
    let reviews: Vec<Value> = reviews
        .iter()
        .filter(|review| review["state"] != "PENDING")
        .filter(|review| review["body"].as_str().is_some_and(|body| !body.is_empty()))
        .map(|review| {
            json!({
                "author": login(&review["author"]),
                "state": review["state"],
                "body": review["body"],
                "submitted": review["submittedAt"],
            })
        })
        .collect();
    Ok(json!({
        "number": number,
        "url": url,
        "viewer": viewer,
        "threads": listed,
        "reviews": reviews,
    }))
}

/// The threads last fetched for `root`, if they were.
pub(super) fn cached(root: &Path) -> Option<Value> {
    fetched().get(root).map(|(_, result)| result.clone())
}

pub(super) async fn refetch(root: &Path, number: u64) -> Result<Value, RpcError> {
    let result = fetch(root, number).await?;
    fetched().insert(root.to_path_buf(), (number, result.clone()));
    Ok(result)
}

/// `dev/pr/threads`: the PR's review threads and reviews with a body, as last
/// fetched unless `refresh`.
pub async fn threads(root: &Path, refresh: bool) -> Result<Value, RpcError> {
    if !refresh && let Some((_, result)) = fetched().get(root) {
        return Ok(result.clone());
    }
    refetch(root, pr_number(root).await?).await
}

/// Thread `id` of PR `number`, fetching the threads unless they were.
async fn thread(root: &Path, number: u64, id: &str) -> Result<Value, RpcError> {
    let find = |result: &Value| {
        result["threads"]
            .as_array()
            .and_then(|threads| threads.iter().find(|thread| thread["id"] == id))
            .cloned()
    };
    let known = match fetched().get(root) {
        Some((fetched, result)) if *fetched == number => find(result),
        _ => None,
    };
    if let Some(thread) = known {
        return Ok(thread);
    }
    find(&refetch(root, number).await?)
        .ok_or_else(|| RpcError::new(format!("PR #{number} has no thread {id}")))
}

/// `dev/pr/pending`: the review the user is writing.
pub fn pending(dir: &Path) -> Result<Value, RpcError> {
    let pending = load(dir)?;
    let mut result = json!({ "comments": pending.comments });
    if !pending.body.is_empty() {
        result["body"] = pending.body.into();
    }
    if let Some(number) = pending.number {
        result["number"] = number.into();
    }
    Ok(result)
}

#[derive(Deserialize)]
pub struct NewComment {
    path: String,
    line: u64,
    start_line: Option<u64>,
    #[serde(default)]
    side: Side,
    body: String,
}

/// `dev/pr/comment`: adds a comment on lines of the PR's diff to the pending review.
pub async fn comment(root: &Path, dir: &Path, new: NewComment) -> Result<Value, RpcError> {
    let body = non_empty(new.body)?;
    let path = relative(&new.path)?.to_owned();
    if new.line == 0
        || new
            .start_line
            .is_some_and(|start| start == 0 || start >= new.line)
    {
        return Err(RpcError::invalid_params(
            "lines count from 1, and start_line comes before line",
        ));
    }
    let repo = repo(root).await?;
    let (number, checked) = tokio::join!(
        pr_number(root),
        in_diff(&repo, &path, new.side, new.start_line, new.line)
    );
    let number = number?;
    checked?;
    update(dir, |pending| {
        pending.claim(number)?;
        let id = pending.add(Comment {
            id: String::new(),
            path,
            line: Some(new.line),
            start_line: new.start_line,
            side: new.side,
            body,
            in_reply_to: None,
        });
        Ok(json!({ "id": id }))
    })
}

/// Fails unless lines `start..=line` of `path` on `side` are in one hunk of the
/// PR's diff as GitHub shows it: from the merge base to HEAD, with 3 lines of context.
async fn in_diff(
    repo: &Repo,
    path: &str,
    side: Side,
    start: Option<u64>,
    line: u64,
) -> Result<(), RpcError> {
    let base = merge_base(repo).await?;
    let spec = format!(":(top,literal){path}");
    let diff = repo
        .git(
            &[
                "diff",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "-U3",
                &base,
                "HEAD",
                "--",
                &spec,
            ],
            &[],
        )
        .await?;
    let inside = |(first, count): (u64, u64), n: u64| n >= first && n < first + count;
    let shown = diff
        .lines()
        .filter_map(|line| line.strip_prefix("@@ "))
        .filter_map(|header| {
            let mut ranges = header.split(' ');
            let old = ranges.next()?.strip_prefix('-')?;
            let new = ranges.next()?.strip_prefix('+')?;
            let range = if side == Side::Left { old } else { new };
            let (first, count) = range.split_once(',').unwrap_or((range, "1"));
            Some((first.parse().ok()?, count.parse().ok()?))
        })
        .any(|hunk| inside(hunk, line) && inside(hunk, start.unwrap_or(line)));
    if shown {
        return Ok(());
    }
    let lines = match start {
        Some(start) => format!("{start}-{line}"),
        None => line.to_string(),
    };
    let side = if side == Side::Left { "base" } else { "head" };
    Err(RpcError::new(format!(
        "{path}:{lines} ({side} side) is not in the PR's diff: GitHub takes comments on the lines its diff shows, a range within one hunk"
    )))
}

/// `dev/pr/reply`: adds a reply to thread `thread` to the pending review.
pub async fn reply(
    root: &Path,
    dir: &Path,
    thread: String,
    body: String,
) -> Result<Value, RpcError> {
    let body = non_empty(body)?;
    let number = pr_number(root).await?;
    let found = self::thread(root, number, &thread).await?;
    let side = if found["side"] == "LEFT" {
        Side::Left
    } else {
        Side::Right
    };
    update(dir, |pending| {
        pending.claim(number)?;
        let id = pending.add(Comment {
            id: String::new(),
            path: found["path"].as_str().unwrap_or_default().to_owned(),
            line: found["line"].as_u64(),
            start_line: found["start_line"].as_u64(),
            side,
            body,
            in_reply_to: Some(thread),
        });
        Ok(json!({ "id": id }))
    })
}

/// `dev/pr/edit`
pub fn edit(dir: &Path, id: &str, body: String) -> Result<Value, RpcError> {
    let body = non_empty(body)?;
    update(dir, |pending| {
        let index = pending.get(id)?;
        pending.comments[index].body = body;
        Ok(json!({}))
    })
}

/// `dev/pr/discard`
pub fn discard(dir: &Path, id: &str) -> Result<Value, RpcError> {
    update(dir, |pending| {
        let index = pending.get(id)?;
        pending.comments.remove(index);
        Ok(json!({}))
    })
}

/// `dev/pr/body`: the review's summary; an empty one removes it.
pub fn body(dir: &Path, body: String) -> Result<Value, RpcError> {
    update(dir, |pending| {
        pending.body = body;
        Ok(json!({}))
    })
}

/// Marks a root's review as being submitted, until dropped.
struct Submitting(PathBuf);

static SUBMITTING: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Mutex::default);

impl Submitting {
    fn start(root: &Path) -> Result<Self, RpcError> {
        let mut submitting = SUBMITTING.lock().unwrap_or_else(PoisonError::into_inner);
        if !submitting.insert(root.to_path_buf()) {
            return Err(RpcError::new("this review is being submitted already"));
        }
        Ok(Self(root.to_path_buf()))
    }
}

impl Drop for Submitting {
    fn drop(&mut self) {
        SUBMITTING
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.0);
    }
}

/// A review as GitHub's REST API returns it.
#[derive(Deserialize)]
struct Review {
    id: u64,
    node_id: String,
    html_url: String,
}

/// `dev/pr/submit`: posts the pending review as one review of HEAD, then forgets
/// what it posted and fetches the threads again. Without `confirm`, nothing.
pub async fn submit(
    root: &Path,
    dir: &Path,
    event: Event,
    confirm: bool,
) -> Result<Value, RpcError> {
    if !confirm {
        return Err(RpcError::new(
            "submitting posts the review on GitHub: ask the user, then send confirm: true",
        ));
    }
    let _submitting = Submitting::start(root)?;
    let pending = load(dir)?;
    if event != Event::Approve && pending.is_empty() {
        return Err(RpcError::new(
            "nothing to submit: write a comment, a reply or a summary first, or approve",
        ));
    }
    let repo = repo(root).await?;
    let (number, head) = tokio::join!(
        pr_number(root),
        repo.git(&["rev-parse", "--verify", "HEAD^{commit}"], &[])
    );
    let number = number?;
    let head = head?.trim().to_owned();
    if let Some(other) = pending.number
        && other != number
        && !pending.comments.is_empty()
    {
        return Err(RpcError::new(format!(
            "the pending review is for PR #{other}, not #{number}: nothing was posted"
        )));
    }
    let url = post(root, number, &head, event, &pending).await?;
    let cleared = update(dir, |kept| {
        kept.comments
            .retain(|comment| !pending.comments.contains(comment));
        if kept.body == pending.body {
            kept.body.clear();
        }
        if kept.comments.is_empty() {
            kept.number = None;
        }
        Ok(())
    });
    if let Err(error) = cleared {
        return Err(RpcError::new(format!(
            "the review was posted ({url}), but it stays pending here: {}",
            error.message
        )));
    }
    if let Err(error) = refetch(root, number).await {
        tracing::warn!(
            "cannot fetch the threads of PR #{number} again: {}",
            error.message
        );
    }
    Ok(json!({ "url": url }))
}

/// `dev/pr/send`: posts the pending comment or reply `id` now, on its own and
/// not as part of a review, then forgets it and fetches the threads again. The
/// rest of the pending review stays. Without `confirm`, nothing.
pub async fn send(root: &Path, dir: &Path, id: &str, confirm: bool) -> Result<Value, RpcError> {
    if !confirm {
        return Err(RpcError::new(
            "sending posts the comment on GitHub: ask the user, then send confirm: true",
        ));
    }
    let _submitting = Submitting::start(root)?;
    let pending = load(dir)?;
    let comment = pending.comments[pending.get(id)?].clone();
    let repo = repo(root).await?;
    let (number, head) = tokio::join!(
        pr_number(root),
        repo.git(&["rev-parse", "--verify", "HEAD^{commit}"], &[])
    );
    let number = number?;
    let head = head?.trim().to_owned();
    if let Some(other) = pending.number
        && other != number
    {
        return Err(RpcError::new(format!(
            "the pending review is for PR #{other}, not #{number}: nothing was posted"
        )));
    }
    let name = repo_of(root);
    let gh = Gh::new(root, name.as_deref());
    let nothing = |error: RpcError| RpcError::new(format!("nothing was posted: {}", error.message));
    let url = match &comment.in_reply_to {
        Some(thread) => {
            let mutation = json!({
                "query": "mutation($thread: ID!, $body: String!) { addPullRequestReviewThreadReply(input: {pullRequestReviewThreadId: $thread, body: $body}) { comment { url } } }",
                "variables": { "thread": thread, "body": comment.body },
            });
            let answer: Value = gh
                .send(&["api", "graphql", "--input", "-"], &mutation)
                .await
                .map_err(nothing)?;
            answer["data"]["addPullRequestReviewThreadReply"]["comment"]["url"].clone()
        }
        None => {
            let mut posted = json!({
                "commit_id": head,
                "path": comment.path,
                "body": comment.body,
                "line": comment.line,
                "side": comment.side,
            });
            if let Some(start) = comment.start_line {
                posted["start_line"] = start.into();
                posted["start_side"] = json!(comment.side);
            }
            let comments = format!("repos/{{owner}}/{{repo}}/pulls/{number}/comments");
            let answer: Value = gh
                .send(
                    &["api", "--method", "POST", &comments, "--input", "-"],
                    &posted,
                )
                .await
                .map_err(nothing)?;
            answer["html_url"].clone()
        }
    };
    let cleared = update(dir, |kept| {
        kept.comments.retain(|other| *other != comment);
        if kept.comments.is_empty() {
            kept.number = None;
        }
        Ok(())
    });
    if let Err(error) = cleared {
        return Err(RpcError::new(format!(
            "the comment was posted, but it stays pending here: {}",
            error.message
        )));
    }
    if let Err(error) = refetch(root, number).await {
        tracing::warn!(
            "cannot fetch the threads of PR #{number} again: {}",
            error.message
        );
    }
    Ok(json!({ "url": url }))
}

/// Posts `pending` as one review of commit `head` of PR `number`; returns its URL.
async fn post(
    root: &Path,
    number: u64,
    head: &str,
    event: Event,
    pending: &Pending,
) -> Result<String, RpcError> {
    let repo = repo_of(root);
    let gh = Gh::new(root, repo.as_deref());
    let reviews = format!("repos/{{owner}}/{{repo}}/pulls/{number}/reviews");
    let (replies, comments): (Vec<&Comment>, Vec<&Comment>) = pending
        .comments
        .iter()
        .partition(|comment| comment.in_reply_to.is_some());
    let comments: Vec<Value> = comments
        .into_iter()
        .map(|comment| {
            let mut posted = json!({
                "path": comment.path,
                "body": comment.body,
                "line": comment.line,
                "side": comment.side,
            });
            if let Some(start) = comment.start_line {
                posted["start_line"] = start.into();
                posted["start_side"] = json!(comment.side);
            }
            posted
        })
        .collect();
    let mut review = json!({ "commit_id": head });
    if !pending.body.is_empty() {
        review["body"] = pending.body.as_str().into();
    }
    let post = ["api", "--method", "POST", &reviews, "--input", "-"];
    if comments.is_empty() && replies.is_empty() {
        review["event"] = json!(event);
        let posted: Review = gh
            .send(&post, &review)
            .await
            .map_err(|error| RpcError::new(format!("nothing was posted: {}", error.message)))?;
        return Ok(posted.html_url);
    }
    // A draft review first, which nobody else sees, so that its comments and
    // replies are published at once.
    if !comments.is_empty() {
        review["comments"] = comments.into();
    }
    let draft: Review = gh
        .send(&post, &review)
        .await
        .map_err(|error| RpcError::new(format!("nothing was posted: {}", error.message)))?;
    let published = async {
        if !replies.is_empty() {
            let mutation = replying(&draft.node_id, &replies);
            gh.send::<Value>(&["api", "graphql", "--input", "-"], &mutation)
                .await?;
        }
        let events = format!("{reviews}/{}/events", draft.id);
        let args = ["api", "--method", "POST", &events, "--input", "-"];
        gh.send::<Review>(&args, &json!({ "event": event })).await
    }
    .await;
    let error = match published {
        Ok(published) => return Ok(published.html_url),
        Err(error) => error.message,
    };
    let draft_path = format!("{reviews}/{}", draft.id);
    let deleted = gh
        .json::<Value>(&["api", "--method", "DELETE", &draft_path])
        .await;
    Err(RpcError::new(match deleted {
        Ok(_) => format!("nothing was posted: {error}"),
        Err(left) => format!(
            "nothing was published, but a draft of the review is left on GitHub, visible to you alone: delete it at {} before submitting again ({}); {error}",
            draft.html_url, left.message
        ),
    }))
}

/// The GraphQL mutation adding `replies` to the draft review `review`.
fn replying(review: &str, replies: &[&Comment]) -> Value {
    let mut params = vec!["$review: ID!".to_owned()];
    let mut fields = Vec::new();
    let mut variables = json!({ "review": review });
    for (index, reply) in replies.iter().enumerate() {
        params.push(format!("$thread{index}: ID!, $body{index}: String!"));
        fields.push(format!(
            "r{index}: addPullRequestReviewThreadReply(input: {{pullRequestReviewId: $review, \
             pullRequestReviewThreadId: $thread{index}, body: $body{index}}}) {{ comment {{ id }} }}"
        ));
        variables[format!("thread{index}")] = reply.in_reply_to.clone().into();
        variables[format!("body{index}")] = reply.body.as_str().into();
    }
    json!({
        "query": format!("mutation({}) {{ {} }}", params.join(", "), fields.join(" ")),
        "variables": variables,
    })
}

/// `dev/pr/resolve`: resolves or unresolves a thread on GitHub. Without `confirm`, nothing.
pub async fn resolve(
    root: &Path,
    thread: &str,
    resolved: bool,
    confirm: bool,
) -> Result<Value, RpcError> {
    if !confirm {
        return Err(RpcError::new(
            "resolving a thread changes it on GitHub: ask the user, then send confirm: true",
        ));
    }
    let mutation = if resolved {
        "resolveReviewThread"
    } else {
        "unresolveReviewThread"
    };
    let query = format!(
        "query=mutation($id: ID!) {{ {mutation}(input: {{threadId: $id}}) {{ thread {{ id isResolved }} }} }}"
    );
    let id = format!("id={thread}");
    let repo = repo_of(root);
    let answer: Value = Gh::new(root, repo.as_deref())
        .json(&["api", "graphql", "-f", &id, "-f", &query])
        .await?;
    let now = answer["data"][mutation]["thread"]["isResolved"]
        .as_bool()
        .unwrap_or(resolved);
    if let Some((_, result)) = fetched().get_mut(root)
        && let Some(threads) = result["threads"].as_array_mut()
        && let Some(found) = threads.iter_mut().find(|found| found["id"] == thread)
    {
        found["resolved"] = now.into();
    }
    Ok(json!({}))
}

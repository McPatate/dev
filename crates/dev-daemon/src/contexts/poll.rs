//! What changes on GitHub, polled only while an editor wants it, so that editors
//! need not poll: the user's open PRs (`dev/prs`) while a connection that asked
//! for them is open, and the PR of each context an editor is subscribed to.
//! Nothing runs, `gh` least of all, while nobody wants either. What a context's
//! PR was last seen as (state, draft) is kept in its marker, and every change
//! of the contexts is told to the watchers of `dev/roots` as `dev/contexts/changed`.
//!
//! The PR list is one GraphQL search, which has no conditional form. A context's
//! PR is `GET`s of the PR and of its review comments with `If-None-Match`, whose
//! `304` costs no rate limit; its threads (whose resolution only GraphQL tells)
//! are fetched again when those changed, or at the list's pace, and only if an
//! editor fetched them.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tokio::sync::Notify;

use super::gh::Fetched;
use super::{Context, Gh, comments, listed, of, same_repo, scan};
use crate::state::{Daemon, Outbox, Outgoing, Root};
use crate::wire::{self, RpcError};

const SEARCH: &str = "query { \
    authored: search(query: \"is:pr is:open archived:false author:@me sort:updated-desc\", type: ISSUE, first: 100) { ...prs } \
    review_requested: search(query: \"is:pr is:open archived:false review-requested:@me sort:updated-desc\", type: ISSUE, first: 100) { ...prs } \
    assigned: search(query: \"is:pr is:open archived:false assignee:@me sort:updated-desc\", type: ISSUE, first: 100) { ...prs } } \
    fragment prs on SearchResultItemConnection { issueCount nodes { ... on PullRequest { \
    number title isDraft headRefName baseRefName updatedAt url author { login } repository { nameWithOwner } } } }";

const ROLES: [&str; 3] = ["authored", "review_requested", "assigned"];

/// What is known of GitHub, and who wants to hear of it.
pub struct GitHub {
    /// The connections that asked for the PR list, which `dev/prs/changed` goes to.
    watchers: Mutex<HashMap<u64, Outbox>>,
    list: Mutex<List>,
    /// What `dev/contexts/changed` last told, so that what did not change is not told.
    told: Mutex<Option<Value>>,
    /// What `dev/workspaces/changed` last told.
    told_workspaces: Mutex<Option<Value>>,
    /// By context path.
    watched: Mutex<HashMap<PathBuf, Watched>>,
    list_wake: Notify,
    context_wake: Notify,
    /// Asked to check the contexts' PRs before they are due.
    context_now: AtomicBool,
    /// One fetch of the list at a time.
    fetching: tokio::sync::Mutex<()>,
    list_every: Duration,
    context_every: Duration,
}

#[derive(Default)]
struct List {
    /// The entries as GitHub has them, without their contexts.
    prs: Option<Vec<Value>>,
    truncated: bool,
    /// When `prs` was fetched, in seconds since the epoch.
    fetched: u64,
    /// When a fetch last started, which paces the next.
    tried: Option<Instant>,
    /// The PRs (repository in lower case, number) GitHub said are merged
    /// while its search, which lags by some seconds, still lists them as
    /// open: left out of `prs` until it no longer does.
    merged: Vec<(String, u64)>,
}

/// What the last checks of a context's PR saw.
#[derive(Clone, Default)]
struct Watched {
    pr_etag: Option<String>,
    comments_etag: Option<String>,
    head: Option<String>,
    state: Option<String>,
    draft: Option<bool>,
    threads_at: Option<Instant>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `$name` in seconds, if a positive number, else `default`.
fn every(name: &str, default: u64) -> Duration {
    let seconds = match std::env::var(name) {
        Ok(value) => match value.trim().parse::<f64>() {
            Ok(seconds) if seconds > 0.0 => seconds,
            _ => {
                tracing::warn!("ignoring {name}={value}: not a positive number of seconds");
                default as f64
            }
        },
        Err(_) => default as f64,
    };
    Duration::from_secs_f64(seconds)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

impl GitHub {
    /// Polls the list every `$DEV_PRS_POLL_SECS` (5 minutes) and the contexts'
    /// PRs every `$DEV_PR_POLL_SECS` (a minute).
    pub fn from_env() -> Self {
        Self {
            watchers: Mutex::default(),
            list: Mutex::default(),
            told: Mutex::default(),
            told_workspaces: Mutex::default(),
            watched: Mutex::default(),
            list_wake: Notify::new(),
            context_wake: Notify::new(),
            context_now: AtomicBool::new(false),
            fetching: tokio::sync::Mutex::const_new(()),
            list_every: every("DEV_PRS_POLL_SECS", 300),
            context_every: every("DEV_PR_POLL_SECS", 60),
        }
    }

    fn watch(&self, conn: u64, outbox: &Outbox) {
        lock(&self.watchers).insert(conn, outbox.clone());
        self.list_wake.notify_one();
    }

    pub fn disconnect(&self, conn: u64) {
        lock(&self.watchers).remove(&conn);
    }

    /// An editor subscribed to a root, which may be a context.
    pub fn subscribed(&self) {
        self.context_wake.notify_one();
    }

    /// Forgets what was seen of the context at `path`, which is gone.
    pub fn forget(&self, path: &Path) {
        lock(&self.watched).remove(path);
    }

    fn listening(&self) -> bool {
        !lock(&self.watchers).is_empty()
    }

    fn broadcast(&self, params: Value) {
        let frame = wire::frame(&wire::notification("dev/prs/changed", params));
        lock(&self.watchers)
            .retain(|_, outbox| outbox.send(Outgoing::Frame(frame.clone())).is_ok());
    }
}

/// `dev/prs`: the user's open PRs across GitHub, as last fetched unless
/// `refresh` or never fetched; `conn` hears of changes from then on. With
/// `refresh`, the PRs of the contexts are checked now too, not when due.
pub async fn prs(
    daemon: &Daemon,
    conn: u64,
    outbox: &Outbox,
    refresh: bool,
) -> Result<Value, RpcError> {
    daemon.github.watch(conn, outbox);
    if refresh {
        daemon.github.context_now.store(true, Ordering::Relaxed);
        daemon.github.context_wake.notify_one();
    }
    if !refresh && let Some(result) = decorated(daemon) {
        return Ok(result);
    }
    fetch(daemon).await
}

/// Fetches the PR list for what it says of a branch just checked out: its PR
/// is attached to it. A failure is the next fetch's to tell.
pub async fn learn(daemon: &Daemon) {
    if let Err(error) = fetch(daemon).await {
        tracing::debug!("the PR list was not fetched: {}", error.message);
    }
}

/// A PR of `repo` (the one of `root` when not given) was merged a moment ago,
/// maybe with those under it in its stack: asks GitHub, by number, for the
/// state of the PRs of that repository the workspaces hold, and what is
/// merged is so here at once, whatever the search of open PRs still says.
/// One query.
pub async fn merged(daemon: &Daemon, root: &Path, repo: Option<&str>) {
    let Some(repo) = repo
        .map(str::to_owned)
        .or_else(|| super::comments::repo_of(root))
    else {
        return;
    };
    let repo = repo.as_str();
    let mut numbers: Vec<u64> = daemon
        .workspaces
        .all()
        .iter()
        .flat_map(|workspace| workspace.trees.iter())
        .filter(|tree| tree.repo.as_deref().is_some_and(|r| same_repo(r, repo)))
        .flat_map(|tree| tree.stack.iter())
        .filter(|link| link.state.as_deref() != Some("MERGED"))
        .filter_map(|link| link.pr)
        .collect();
    numbers.sort_unstable();
    numbers.dedup();
    if numbers.is_empty() {
        return;
    }
    let seen = match super::seen(daemon, repo, &numbers).await {
        Ok(seen) => seen,
        Err(error) => {
            tracing::debug!("the PRs of {repo} were not asked for: {}", error.message);
            return;
        }
    };
    let mut list = lock(&daemon.github.list);
    for number in numbers {
        let key = (repo.to_lowercase(), number);
        if seen[format!("pr{number}")]["state"] == "MERGED" && !list.merged.contains(&key) {
            list.merged.push(key);
        }
    }
}

/// The PR list as last fetched, if it was.
pub fn cached(daemon: &Daemon) -> Option<Vec<Value>> {
    lock(&daemon.github.list).prs.clone()
}

/// The cached list with each PR's tree and workspace, if the list was fetched.
fn decorated(daemon: &Daemon) -> Option<Value> {
    let list = lock(&daemon.github.list);
    let prs = list.prs.as_ref()?;
    let contexts = scan(&daemon.data);
    let workspaces = daemon.workspaces.all();
    let prs: Vec<Value> = prs
        .iter()
        .map(|pr| {
            let mut pr = pr.clone();
            let repo = pr["repo"].as_str().unwrap_or_default().to_owned();
            let number = pr["number"].as_u64();
            let in_stack = workspaces.iter().find_map(|workspace| {
                let tree = workspace.trees.iter().find(|tree| {
                    tree.repo.as_deref().is_some_and(|r| same_repo(r, &repo))
                        && tree
                            .stack
                            .iter()
                            .any(|link| link.pr.is_some() && link.pr == number)
                })?;
                Some((tree.path.clone(), workspace))
            });
            let found = in_stack
                .map(|(path, workspace)| {
                    (path, workspace.home.clone(), Some(workspace.name.clone()))
                })
                .or_else(|| {
                    let context = contexts.iter().find(|context| {
                        same_repo(&context.repo, &repo)
                            && context.number.is_some()
                            && context.number == number
                    })?;
                    let home = daemon.home(&context.path);
                    let name = workspaces
                        .iter()
                        .find(|w| w.home == home)
                        .map(|w| w.name.clone());
                    Some((context.path.clone(), home, name))
                });
            if let Some((tree, home, name)) = found {
                pr["context"] = json!(tree);
                pr["tree"] = json!(tree);
                pr["workspace"] = json!(home);
                if let Some(name) = name {
                    pr["workspace_name"] = name.into();
                }
            }
            pr
        })
        .collect();
    let mut result = json!({ "prs": prs, "fetched": list.fetched });
    if list.truncated {
        result["truncated"] = true.into();
    }
    Some(result)
}

/// Fetches the list, telling the watchers if it changed since the last fetch.
async fn fetch(daemon: &Daemon) -> Result<Value, RpcError> {
    let github = &daemon.github;
    let _one = github.fetching.lock().await;
    lock(&github.list).tried = Some(Instant::now());
    let query = format!("query={SEARCH}");
    let answer: Value = Gh::new(&daemon.data, None)
        .json(&["api", "graphql", "-f", &query])
        .await?;
    let mut prs: Vec<Value> = Vec::new();
    let mut truncated = false;
    for role in ROLES {
        let found = &answer["data"][role];
        let nodes = found["nodes"].as_array().cloned().unwrap_or_default();
        truncated |= found["issueCount"].as_u64().unwrap_or(0) > nodes.len() as u64;
        for node in nodes {
            let (Some(repo), Some(number)) = (
                node["repository"]["nameWithOwner"].as_str(),
                node["number"].as_u64(),
            ) else {
                continue;
            };
            let known = prs
                .iter_mut()
                .find(|pr| pr["repo"] == repo && pr["number"] == number);
            if let Some(pr) = known {
                if let Some(roles) = pr["roles"].as_array_mut() {
                    roles.push(role.into());
                }
                continue;
            }
            prs.push(json!({
                "repo": repo,
                "number": number,
                "title": node["title"],
                "author": node["author"]["login"].as_str().unwrap_or("ghost"),
                "draft": node["isDraft"],
                "branch": node["headRefName"],
                "base": node["baseRefName"],
                "updated": node["updatedAt"],
                "url": node["url"],
                "roles": [role],
            }));
        }
    }
    // GitHub's order of PRs updated at once varies: it is no change.
    prs.sort_by_cached_key(|pr| {
        let text = |key: &str| pr[key].as_str().unwrap_or_default().to_owned();
        (
            std::cmp::Reverse(text("updated")),
            text("repo"),
            pr["number"].as_u64(),
        )
    });
    {
        let mut list = lock(&github.list);
        let is = |pr: &Value, (repo, number): &(String, u64)| {
            pr["number"].as_u64() == Some(*number)
                && pr["repo"]
                    .as_str()
                    .is_some_and(|r| r.eq_ignore_ascii_case(repo))
        };
        list.merged
            .retain(|merged| prs.iter().any(|pr| is(pr, merged)));
        prs.retain(|pr| !list.merged.iter().any(|merged| is(pr, merged)));
    }
    let marked = saw_listed(daemon, &prs);
    let changed = {
        let mut list = lock(&github.list);
        let changed = list.prs.as_ref().is_some_and(|old| *old != prs);
        list.prs = Some(prs);
        list.truncated = truncated;
        list.fetched = now();
        changed
    };
    let linked = crate::workspaces::link::prs(daemon);
    crate::workspaces::link::record_bases(daemon).await;
    let settled = crate::workspaces::link::settle(daemon).await;
    let told = (marked || linked || settled) && contexts_changed(daemon);
    let result = decorated(daemon).unwrap_or_default();
    if changed && !told {
        github.broadcast(result.clone());
    }
    Ok(result)
}

/// Keeps in the markers of the contexts of the PRs listed that they are open,
/// whether they are drafts and what their base is; whether that changed any.
/// The state of the contexts whose PR is polled is left to that poll, fresher
/// than GitHub's search.
fn saw_listed(daemon: &Daemon, prs: &[Value]) -> bool {
    let polled: Vec<PathBuf> = subscribed(daemon)
        .into_iter()
        .map(|(_, context)| context.path)
        .collect();
    let mut marked = false;
    for context in scan(&daemon.data) {
        let listed = prs.iter().find(|pr| {
            pr["repo"]
                .as_str()
                .is_some_and(|repo| same_repo(&context.repo, repo))
                && context.number.is_some()
                && context.number == pr["number"].as_u64()
        });
        let Some(pr) = listed else {
            continue;
        };
        // Its base is taken for a polled one too: that poll says it only
        // when the PR changed since it last asked.
        if let Some(base) = pr["base"].as_str() {
            marked |= context.based(base);
        }
        if !polled.contains(&context.path) {
            marked |= context.saw(Some("OPEN"), pr["draft"].as_bool());
        }
    }
    marked
}

/// Tells the editors the contexts changed, unless they are as last told:
/// `dev/contexts/changed` to the watchers of `dev/roots`, and the PR list, whose
/// entries name their contexts, to its watchers if it was fetched. Whether it told.
pub fn contexts_changed(daemon: &Daemon) -> bool {
    let contexts = {
        let mut told = lock(&daemon.github.told);
        let now = listed(daemon);
        let changed = told.as_ref() != Some(&now);
        if changed {
            // Under the lock: what is told goes out in the order it was seen.
            daemon.tell_watchers("dev/contexts/changed", now.clone());
            *told = Some(now);
        }
        changed
    };
    let workspaces = crate::workspaces::tell(daemon, &mut lock(&daemon.github.told_workspaces));
    if !contexts && !workspaces {
        return false;
    }
    if let Some(result) = decorated(daemon) {
        daemon.github.broadcast(result);
    }
    true
}

/// Has the list fetched at the poller's next turn, for a PR just created.
pub fn refetch_soon(daemon: &Daemon) {
    lock(&daemon.github.list).tried = None;
    daemon.github.list_wake.notify_one();
}

/// Polls while someone wants it; never returns.
pub async fn run(daemon: Arc<Daemon>) {
    tokio::join!(poll_list(&daemon), poll_contexts(&daemon));
}

async fn poll_list(daemon: &Daemon) {
    let github = &daemon.github;
    loop {
        if !github.listening() {
            github.list_wake.notified().await;
            continue;
        }
        let tried = lock(&github.list).tried;
        let due = tried.map_or_else(Instant::now, |tried| tried + github.list_every);
        tokio::select! {
            () = tokio::time::sleep_until(due.into()) => {
                if github.listening() && let Err(error) = fetch(daemon).await {
                    tracing::info!("cannot poll the PR list: {}", error.message);
                }
            }
            () = github.list_wake.notified() => {}
        }
    }
}

/// The contexts and trees with a marker of the workspaces an editor is
/// subscribed to, with their roots.
fn subscribed(daemon: &Daemon) -> Vec<(Arc<Root>, Context)> {
    let mut found = Vec::new();
    for root in daemon.roots().into_iter().filter(|root| root.watched()) {
        for tree in root.layout().trees {
            if let Some(context) = of(&tree).filter(|context| context.path == tree) {
                found.push((root.clone(), context));
            }
        }
    }
    found
}

/// The least time between two checks of the contexts' PRs that were asked for.
const ASKED_EVERY: Duration = Duration::from_secs(5);

async fn poll_contexts(daemon: &Daemon) {
    let github = &daemon.github;
    let mut due: Option<Instant> = None;
    let mut checked: Option<Instant> = None;
    loop {
        if subscribed(daemon).is_empty() {
            due = None;
            github.context_wake.notified().await;
            continue;
        }
        let at = *due.get_or_insert_with(|| Instant::now() + github.context_every);
        tokio::select! {
            () = tokio::time::sleep_until(at.into()) => {}
            () = github.context_wake.notified() => {
                // Asked again and again, GitHub is not: once in a while.
                let asked = github.context_now.swap(false, Ordering::Relaxed);
                if !asked || checked.is_some_and(|at| at.elapsed() < ASKED_EVERY) {
                    continue;
                }
            }
        }
        due = None;
        checked = Some(Instant::now());
        for (root, context) in subscribed(daemon) {
            check(daemon, &root, &context).await;
        }
    }
}

/// Checks the PR of `context` and tells `root`'s subscribers what changed with
/// `dev/context/changed`.
async fn check(daemon: &Daemon, root: &Root, context: &Context) {
    let github = &daemon.github;
    let known = lock(&github.watched)
        .get(&context.path)
        .cloned()
        .unwrap_or_default();
    let gh = Gh::new(&context.path, Some(&context.repo));
    let seen = match context.number {
        Some(number) => check_pr(github, gh, context, number, &known).await,
        None => check_branch(gh, context, &known).await,
    };
    let (seen, changes) = match seen {
        Ok(seen) => seen,
        Err(error) => {
            tracing::info!(
                "cannot check the PR of {}: {}",
                context.path.display(),
                error.message
            );
            return;
        }
    };
    lock(&github.watched).insert(context.path.clone(), seen.clone());
    let marked = context.number.is_some() && context.saw(seen.state.as_deref(), seen.draft);
    if marked || changes.contains(&"pr") {
        contexts_changed(daemon);
    }
    if changes.is_empty() {
        return;
    }
    let context = of(&context.path).unwrap_or_else(|| context.clone());
    let mut params = json!({
        "root": context.path,
        "repo": context.repo,
        "changes": changes,
    });
    if root.path != context.path {
        params["workspace"] = json!(root.path);
    }
    if let Some(number) = context.number {
        params["number"] = number.into();
    }
    if let Some(head) = seen.head {
        params["head"] = head.into();
    }
    if let Some(state) = seen.state {
        params["state"] = state.into();
    }
    if let Some(draft) = seen.draft {
        params["draft"] = draft.into();
    }
    root.notify(&wire::notification("dev/context/changed", params));
    if changes.contains(&"pr") {
        refetch_soon(daemon);
    }
}

async fn check_pr(
    github: &GitHub,
    gh: Gh<'_>,
    context: &Context,
    number: u64,
    known: &Watched,
) -> Result<(Watched, Vec<&'static str>), RpcError> {
    let pull = format!("repos/{}/pulls/{number}", context.repo);
    let review_comments = format!("{pull}/comments?per_page=100");
    let (pr, review_comments) = tokio::join!(
        gh.conditional(&pull, known.pr_etag.as_deref()),
        gh.conditional(&review_comments, known.comments_etag.as_deref())
    );
    let mut seen = known.clone();
    let mut changes = Vec::new();
    if let Fetched::Changed { etag, body } = pr? {
        let head = body["head"]["sha"].as_str().map(str::to_owned);
        let state = if body["merged"] == true {
            Some("MERGED".to_owned())
        } else {
            body["state"].as_str().map(str::to_uppercase)
        };
        let draft = body["draft"].as_bool();
        if known.pr_etag.is_some() && head != known.head {
            changes.push("head");
        }
        // Against what the editors were told, from the first check on.
        let told = &context.marker;
        if told.state.is_some() && state.is_some() && state != told.state {
            changes.push("state");
        }
        if told.draft.is_some() && draft.is_some() && draft != told.draft {
            changes.push("draft");
        }
        (seen.pr_etag, seen.head, seen.state, seen.draft) = (etag, head, state, draft);
    }
    if let Fetched::Changed { etag, .. } = review_comments? {
        if known.comments_etag.is_some() {
            changes.push("threads");
        }
        seen.comments_etag = etag;
    }
    let due = match known.threads_at {
        None => {
            seen.threads_at = Some(Instant::now());
            false
        }
        Some(at) => at.elapsed() >= github.list_every,
    };
    if (due || changes.contains(&"threads"))
        && let Some(before) = comments::cached(&context.path)
    {
        let after = comments::refetch(&context.path, number).await?;
        seen.threads_at = Some(Instant::now());
        if after != before && !changes.contains(&"threads") {
            changes.push("threads");
        }
    }
    Ok((seen, changes))
}

/// Whether the PR of a branch context's branch was opened, elsewhere than
/// through `dev/context/createPr`: the context then becomes the PR's.
async fn check_branch(
    gh: Gh<'_>,
    context: &Context,
    known: &Watched,
) -> Result<(Watched, Vec<&'static str>), RpcError> {
    let (Some(branch), Some((owner, _))) = (&context.branch, context.repo.split_once('/')) else {
        return Ok((known.clone(), Vec::new()));
    };
    let endpoint = format!(
        "repos/{}/pulls?head={}&state=open&per_page=1",
        context.repo,
        encode(&format!("{owner}:{branch}"))
    );
    let mut seen = known.clone();
    let Fetched::Changed { etag, body } =
        gh.conditional(&endpoint, known.pr_etag.as_deref()).await?
    else {
        return Ok((seen, Vec::new()));
    };
    seen.pr_etag = etag;
    let Some(number) = body[0]["number"].as_u64() else {
        return Ok((seen, Vec::new()));
    };
    let mut marker = context.marker.clone();
    marker.number = Some(number);
    if let Some(base) = body[0]["base"]["ref"].as_str() {
        marker.base = Some(base.to_owned());
    }
    marker.saw(
        body[0]["state"].as_str().map(str::to_uppercase).as_deref(),
        body[0]["draft"].as_bool(),
    );
    marker
        .write(&context.admin)
        .map_err(|error| RpcError::new(format!("{error:#}")))?;
    tracing::info!(
        "the context at {} is {}#{number} now",
        context.path.display(),
        context.repo
    );
    Ok((Watched::default(), vec!["pr"]))
}

/// `text` as a query string value.
fn encode(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' | b':' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

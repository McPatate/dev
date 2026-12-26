//! Change sets and their review. `refs/dev/changes` is a chain of commits, each
//! holding a snapshot of the work tree, so that a commit's diff to its parent is one
//! segment of work by the agent or by the user; they tell who last changed each
//! line. The chain's first commit is its starting point, not a segment.
//! `refs/dev/reviewed` is a commit whose tree is what the user approved: the review
//! is the difference from that tree to the work tree as it is now.
//!
//! The agent's segments are of two sorts: one per tool call that edited files,
//! holding those files alone, and one per turn for what no such call accounts for
//! (shell commands, tools that name no file).
//!
//! A segment's message is a subject followed by the trailers `Dev-Author:
//! agent|user` and, for the agent's, `Dev-Agent: <id>`, `Dev-Session: <name>`
//! unless the context's main session made it, `Dev-Turn: <n>` (the session's
//! turn) when it is known, and for a tool call's `Dev-Tool: <call id>`, with
//! `Dev-Subagent: <call id>`, `Dev-Subagent-Name: <name>` and `Dev-Task: <task>`
//! when a subagent made it.
//!
//! Each git tree of a workspace has its own chain and review. The sessions of
//! a workspace share its trees: a tool call's edit is known to be its
//! session's, and goes to the chain of the tree the file is in; what no tool
//! call accounts for is recorded when a turn starts or ends, or the user saves,
//! and goes to the turns running since the last record: the ending one, or the
//! first, is named, and with several each is also told by a `Dev-One-Of:
//! <session> <turn> <agent>` trailer (`main` for the main session), as no
//! file watch tells which of them made it.
//!
//! What a landing brings into a tree from an isolated session's worktree is
//! recorded as that worktree's chain tells it: its segments that made the
//! landed files' contents are recorded again, with their message and a
//! `Dev-Landed: <branch>` trailer, and what they do not explain (a file the
//! origin changed too, replayed on its version) as one segment by the
//! session; the approvals of the worktree's review carry over by the files'
//! contents, whatever commits brought them (see [`landed`]). The worktree,
//! whose branch then follows what landed, keeps its own review (see
//! [`rebased`]).

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::SystemTime;

use anyhow::{Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::OwnedMutexGuard;

use crate::conversation::Conversation;
use crate::root::Layout;
use crate::snapshot::Repo;
use crate::state::Daemon;
use crate::tree::Tree;
use crate::wire::RpcError;

const CHAIN: &str = "changes";
const REVIEWED: &str = "reviewed";
/// The head of the branch of another host the tree was last rebased onto, see
/// [`crate::workspaces::bases`].
pub const BASE: &str = "base";
/// Files above this size are not shown.
pub(crate) const LARGE: u64 = 2 << 20;

/// Commits are made as this, whatever the user's git config says.
pub(crate) const IDENTITY: [(&str, &str); 4] = [
    ("GIT_AUTHOR_NAME", "dev"),
    ("GIT_AUTHOR_EMAIL", "dev@localhost"),
    ("GIT_COMMITTER_NAME", "dev"),
    ("GIT_COMMITTER_EMAIL", "dev@localhost"),
];

/// What waits for review on a root: the hunks and files of the net diff.
#[derive(Clone, Copy, Default, PartialEq)]
pub struct Review {
    pub hunks: u64,
    /// Binary and large files included, as `dev/review` lists them.
    pub files: u64,
    pub additions: u64,
    pub deletions: u64,
}

impl Review {
    pub(crate) fn of(changes: &[Change]) -> Self {
        Self {
            hunks: total(changes),
            files: changes.len() as u64,
            additions: changes.iter().map(|c| c.additions).sum(),
            deletions: changes.iter().map(|c| c.deletions).sum(),
        }
    }
}

/// The agent turn running in a session, which the work tree's changes are attributed to.
#[derive(Clone)]
pub struct Running {
    pub agent: String,
    pub turn: u64,
    /// The session's name; `None` for the main session.
    pub session: Option<String>,
}

impl Running {
    /// How `dev/reviewFile` tells it as the origin of lines, with the agent's
    /// name given by `name`.
    fn origin(&self, name: impl Fn(&str) -> String) -> Value {
        let mut origin =
            json!({ "author": "agent", "agent": name(&self.agent), "turn": self.turn });
        if let Some(session) = &self.session {
            origin["session"] = session.as_str().into();
        }
        origin
    }
}

/// The trailers of a segment by the turns `running`, which are not empty:
/// see the module's doc.
fn trailers(running: &[Running]) -> String {
    let named = &running[0];
    let mut trailers = format!("Dev-Author: agent\nDev-Agent: {}", line(&named.agent));
    if let Some(session) = &named.session {
        trailers.push_str(&format!("\nDev-Session: {}", line(session)));
    }
    trailers.push_str(&format!("\nDev-Turn: {}", named.turn));
    if running.len() > 1 {
        for one in running {
            let session = one.session.as_deref().unwrap_or(dev_socket::MAIN_SESSION);
            trailers.push_str(&format!(
                "\nDev-One-Of: {} {} {}",
                line(session),
                one.turn,
                line(&one.agent)
            ));
        }
    }
    trailers
}

/// How `dev/reviewFile` tells the turns `running` as the origin of lines not
/// recorded yet, `one_of` listing each when there are several.
fn origin(running: &[Running], name: impl Fn(&str) -> String) -> Option<Value> {
    let mut origin = running.first()?.origin(&name);
    if running.len() > 1 {
        let each: Vec<Value> = running.iter().map(|one| one.origin(&name)).collect();
        origin["one_of"] = each.into();
    }
    Some(origin)
}

/// `value` on one line, as a trailer's value.
fn line(value: &str) -> String {
    value
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// The tool calls of a session that name files, followed until they complete to
/// tell which files each changed.
#[derive(Default)]
pub struct Calls {
    calls: HashMap<String, Call>,
}

struct Call {
    /// Its kind edits files (`edit`, `delete`, `move`): the files it names are taken
    /// as changed. Another kind's are when their size or time of change moved.
    edits: bool,
    /// Its kind may change files it does not name: a shell command, a tool of
    /// no known kind.
    may_change: bool,
    parent: Option<String>,
    /// The files it names, absolute, with their state when first named (for a
    /// call that does not edit).
    files: Vec<(PathBuf, Option<Stamp>)>,
}

type Stamp = Option<(SystemTime, u64)>;

fn stamp(path: &Path) -> Stamp {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    Some((metadata.modified().ok()?, metadata.len()))
}

/// A tool call that ended having changed files, or that may have.
pub struct Completed {
    tool: String,
    parent: Option<String>,
    /// Absolute, as the agent named them; empty for a call that may have
    /// changed files it does not name.
    paths: Vec<PathBuf>,
}

impl Completed {
    /// It names no file it changed.
    pub fn unnamed(&self) -> bool {
        self.paths.is_empty()
    }
}

impl Calls {
    /// Follows the tool calls through a `dev/update` payload of the agent, whose
    /// relative paths are relative to `cwd`: returns the call it ends if it
    /// changed files, or if its kind may change files it does not name.
    pub fn follow(&mut self, update: &Value, cwd: &Path) -> Option<Completed> {
        let text = |key: &str| update[key].as_str();
        let (Some(kind @ ("tool_call" | "tool_call_update")), Some(id)) =
            (text("kind"), text("id"))
        else {
            return None;
        };
        if kind == "tool_call" {
            let edits = matches!(text("tool_kind"), Some("edit" | "delete" | "move"));
            let may_change = !matches!(
                text("tool_kind"),
                Some("read" | "search" | "think" | "fetch" | "switch_mode")
            );
            let parent = text("parent").map(str::to_owned);
            let call = Call {
                edits,
                may_change,
                parent,
                files: Vec::new(),
            };
            self.calls.insert(id.to_owned(), call);
        }
        let call = self.calls.get_mut(id)?;
        if call.parent.is_none() {
            call.parent = text("parent").map(str::to_owned);
        }
        for location in update["locations"].as_array().into_iter().flatten() {
            let Some(path) = location["path"].as_str() else {
                continue;
            };
            let path: PathBuf = cwd.join(path).components().collect();
            if !call.files.iter().any(|(known, _)| *known == path) {
                let stamp = (!call.edits).then(|| stamp(&path));
                call.files.push((path, stamp));
            }
        }
        match text("status") {
            Some("completed") => {
                let call = self.calls.remove(id)?;
                let paths: Vec<PathBuf> = call
                    .files
                    .into_iter()
                    .filter(|(path, before)| {
                        before.as_ref().is_none_or(|before| *before != stamp(path))
                    })
                    .map(|(path, _)| path)
                    .collect();
                (!paths.is_empty() || call.may_change).then(|| Completed {
                    tool: id.to_owned(),
                    parent: call.parent,
                    paths,
                })
            }
            Some("failed") => {
                let call = self.calls.remove(id)?;
                call.may_change.then(|| Completed {
                    tool: id.to_owned(),
                    parent: call.parent,
                    paths: Vec::new(),
                })
            }
            _ => None,
        }
    }
}

/// `path`, absolute, relative to `root` if it is under it and outside `.git`.
fn under(root: &Path, path: &Path) -> Option<String> {
    let relative = path.strip_prefix(root).ok()?;
    let plain = relative
        .components()
        .all(|c| matches!(c, Component::Normal(name) if name != ".git"));
    let relative = relative.to_str()?;
    (plain && !relative.is_empty()).then(|| relative.to_owned())
}

/// The tree of `layout` the absolute `path` is in, with the path relative to
/// it: as spelled, else with its directory resolved (`/tmp` for `/private/tmp`,
/// a symlink), the file itself being possibly gone.
fn locate(layout: &Layout, path: &Path) -> Option<(PathBuf, String)> {
    let found = |path: &Path| {
        let tree = layout.tree_of(path)?;
        Some((tree.to_path_buf(), under(tree, path)?))
    };
    found(path).or_else(|| {
        let directory = path.parent()?.canonicalize().ok()?;
        found(&directory.join(path.file_name()?))
    })
}

/// The edits waiting to be recorded, per root.
#[derive(Default)]
struct Queue {
    edits: Vec<Edited>,
    /// A task records them.
    recording: bool,
}

static QUEUES: LazyLock<Mutex<HashMap<PathBuf, Queue>>> = LazyLock::new(Mutex::default);

/// A tool call's edit to record as a segment of its own.
struct Edited {
    paths: Vec<String>,
    trailers: String,
}

/// The trees whose review a change may have moved since they were last
/// counted, and what wakes their recount.
static STALE: LazyLock<(Mutex<HashSet<PathBuf>>, tokio::sync::Notify)> =
    LazyLock::new(Default::default);

/// Has the review of the tree at `tree` counted again soon, with the other
/// trees marked meanwhile; see [`Daemon::recount_stale`].
pub fn stale(tree: &Path) {
    let (trees, wake) = &*STALE;
    let fresh = trees
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(tree.to_path_buf());
    if fresh {
        wake.notify_one();
    }
}

/// Waits until a tree is marked [`stale`].
pub async fn staled() {
    STALE.1.notified().await;
}

/// Takes the trees marked [`stale`].
pub fn take_stale() -> HashSet<PathBuf> {
    std::mem::take(&mut *STALE.0.lock().unwrap_or_else(PoisonError::into_inner))
}

/// Records in the background the files `completed` changed as a segment of its
/// own, by `agent` of `conversation` in its running turn and by the subagent the
/// call belongs to. Segments follow the order their calls completed in; the
/// calls that complete while a batch is recorded make the next one. A call
/// naming no file has the trees `conversation` records in counted again,
/// for what a command changed: its turn's end records it.
pub fn edited(conversation: &Conversation, agent: &str, completed: Completed) {
    let layout = conversation.layout();
    if completed.unnamed() {
        let id = conversation.id();
        for tree in layout.trees.iter().filter(|tree| layout.records(tree, &id)) {
            stale(tree);
        }
        return;
    }
    let mut by_tree: Vec<(PathBuf, Vec<String>)> = Vec::new();
    for path in &completed.paths {
        let Some((tree, relative)) = locate(&layout, path) else {
            continue;
        };
        match by_tree.iter_mut().find(|(known, _)| *known == tree) {
            Some((_, paths)) => paths.push(relative),
            None => by_tree.push((tree, vec![relative])),
        }
    }
    if by_tree.is_empty() {
        return;
    }
    let mut trailers = format!("Dev-Author: agent\nDev-Agent: {}", line(agent));
    {
        let state = conversation.state();
        if state.name != dev_socket::MAIN_SESSION {
            trailers.push_str(&format!("\nDev-Session: {}", line(&state.name)));
        }
        if let Some(running) = &state.running {
            trailers.push_str(&format!("\nDev-Turn: {}", running.turn));
        }
        trailers.push_str(&format!("\nDev-Tool: {}", line(&completed.tool)));
        if let Some(parent) = &completed.parent {
            let (name, task) = state
                .subagent(parent)
                .unwrap_or_else(|| (dev_socket::subagent_name(parent), String::new()));
            trailers.push_str(&format!(
                "\nDev-Subagent: {}\nDev-Subagent-Name: {}\nDev-Task: {}",
                line(parent),
                line(&name),
                line(&task)
            ));
        }
    }
    let mut queues = QUEUES.lock().unwrap_or_else(PoisonError::into_inner);
    for (tree, paths) in by_tree {
        let queue = queues.entry(tree.clone()).or_default();
        queue.edits.push(Edited {
            paths,
            trailers: trailers.clone(),
        });
        if !queue.recording {
            queue.recording = true;
            tokio::spawn(record_queued(tree));
        }
    }
}

/// Records the edits queued for `root` until there are none left.
async fn record_queued(root: PathBuf) {
    let repo = match Repo::open(&root).await {
        Ok(repo) => Some(repo),
        Err(error) => {
            tracing::warn!("cannot record the agent's edits: {error:#}");
            None
        }
    };
    let _lock = match &repo {
        Some(repo) => Some(lock(repo).await),
        None => None,
    };
    loop {
        let edits = {
            let mut queues = QUEUES.lock().unwrap_or_else(PoisonError::into_inner);
            match queues.get_mut(&root) {
                Some(queue) if !queue.edits.is_empty() => std::mem::take(&mut queue.edits),
                _ => {
                    queues.remove(&root);
                    return;
                }
            }
        };
        if let Some(repo) = &repo {
            record_edits(repo, &root, edits).await;
        }
        stale(&root);
    }
}

/// Records the edits queued for `root` now; the caller holds the lock.
async fn flush(root: &Path, repo: &Repo) {
    let edits = QUEUES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_mut(root)
        .map(|queue| std::mem::take(&mut queue.edits))
        .unwrap_or_default();
    if !edits.is_empty() {
        record_edits(repo, root, edits).await;
    }
}

/// Commits a segment onto the chain for each of `edits` in order: the tip's tree
/// with its files as they are in the work tree, unless that changes nothing. A
/// file of several edits is attributed to the last one, as the work tree only
/// holds its last content. Without a chain, the next turn's start records them.
async fn record_edits(repo: &Repo, root: &Path, mut edits: Vec<Edited>) {
    let mut later = HashSet::new();
    for edit in edits.iter_mut().rev() {
        edit.paths.retain(|path| later.insert(path.clone()));
    }
    edits.retain(|edit| !edit.paths.is_empty());
    let index = repo.temp_index();
    if let Err(error) = commit_edits(repo, root, &edits, &index).await {
        tracing::warn!("cannot record the agent's edits: {error:#}");
    }
    let _ = std::fs::remove_file(&index);
}

async fn commit_edits(repo: &Repo, root: &Path, edits: &[Edited], index: &Path) -> Result<()> {
    if edits.is_empty() {
        return Ok(());
    }
    let chain = repo.dev_ref(CHAIN);
    let tip = repo
        .git(
            &["for-each-ref", "--format=%(objectname) %(tree)", &chain],
            &[],
        )
        .await?;
    let [tip, tree] = tip.split_whitespace().collect::<Vec<_>>()[..] else {
        return Ok(());
    };
    let env = [("GIT_INDEX_FILE", index.as_os_str())];
    repo.git(&["read-tree", tree], &env).await?;
    // Ignored files the tip lacks stay out, as they do of snapshots.
    let mut args = vec![
        "--literal-pathspecs",
        "ls-files",
        "-z",
        "--others",
        "--ignored",
        "--exclude-standard",
        "--",
    ];
    args.extend(edits.iter().flat_map(|e| &e.paths).map(String::as_str));
    let ignored = repo.git(&args, &env).await?;
    let ignored: HashSet<&str> = ignored.split_terminator('\0').collect();
    let (mut parent, mut last) = (tip.to_owned(), tree.to_owned());
    let identity = IDENTITY.map(|(key, value)| (key, OsStr::new(value)));
    for edit in edits {
        let mut paths = Vec::new();
        for path in &edit.paths {
            if !ignored.contains(path.as_str()) && !root.join(path).is_dir() {
                paths.extend_from_slice(path.as_bytes());
                paths.push(0);
            }
        }
        let args = ["update-index", "--add", "--remove", "-z", "--stdin"];
        if let Err(error) = repo.git_stdin_bytes(&args, &paths, &env).await {
            tracing::warn!("cannot record an edit of the agent: {error:#}");
            continue;
        }
        let tree = repo.git(&["write-tree"], &env).await?.trim().to_owned();
        if tree == last {
            continue;
        }
        let args = [
            "commit-tree",
            "--no-gpg-sign",
            &tree,
            "-p",
            &parent,
            "-m",
            "agent edit",
            "-m",
            &edit.trailers,
        ];
        parent = repo.git(&args, &identity).await?.trim().to_owned();
        last = tree;
    }
    if parent != tip {
        repo.git(&["update-ref", &chain, &parent, tip], &[]).await?;
    }
    Ok(())
}

/// Serializes the snapshots and chain updates of a git dir, which roots may share.
async fn lock(repo: &Repo) -> OwnedMutexGuard<()> {
    static LOCKS: LazyLock<Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>> =
        LazyLock::new(Mutex::default);
    let lock = LOCKS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entry(repo.git_dir().to_path_buf())
        .or_default()
        .clone();
    lock.lock_owned().await
}

/// Records the edits to the tree at `tree` since the chain's tip, up to
/// `snapshot` when the turn already took one, as the user's, or as those of
/// the turns `running` in other sessions: a turn starts, which its changes are
/// attributed to from then on, until [`turn_ended`]. Returns the snapshot
/// recorded.
pub async fn turn_started(
    tree: &Path,
    repo: &Repo,
    snapshot: Option<String>,
    running: &[Running],
) -> Option<String> {
    let _lock = lock(repo).await;
    flush(tree, repo).await;
    let recorded = async {
        let tree = match snapshot {
            Some(tree) => tree,
            None => repo.snapshot().await?,
        };
        record(repo, &tree, running).await?;
        anyhow::Ok(tree)
    }
    .await;
    stale(tree);
    recorded
        .inspect_err(|error| tracing::warn!("cannot record the changes before a turn: {error:#}"))
        .ok()
}

/// Records the edits to the tree at `tree` since the chain's tip as
/// [`turn_started`] does, if it has a chain: none is started.
pub async fn catch_up(tree: &Path, repo: &Repo, running: &[Running]) {
    let _lock = lock(repo).await;
    if !resolves(repo, &repo.dev_ref(CHAIN)).await {
        return;
    }
    flush(tree, repo).await;
    let recorded = async { record(repo, &repo.snapshot().await?, running).await }.await;
    if let Err(error) = recorded {
        tracing::warn!("cannot record the changes of {}: {error:#}", tree.display());
    }
    stale(tree);
}

/// Records the changes to `tree` of the turn ending, `running[0]`, that its
/// tool calls' segments do not hold, as one of the turns `running` when other
/// sessions' run too; counts what waits for review there and returns the
/// snapshot it took.
pub async fn turn_ended(tree: &Tree, repo: &Repo, running: &[Running]) -> Option<String> {
    let _lock = lock(repo).await;
    flush(&tree.path, repo).await;
    let snapshot = match repo.snapshot().await {
        Ok(tree) => tree,
        Err(error) => {
            tracing::warn!("cannot snapshot after turn: {error:#}");
            return None;
        }
    };
    if let Err(error) = record(repo, &snapshot, running).await {
        tracing::warn!("cannot record the turn's changes: {error:#}");
    }
    recount(tree, repo, &snapshot).await;
    Some(snapshot)
}

/// A file of a tree: its mode and blob, if it has one there.
type Version = Option<(String, String)>;

/// The versions of `paths` (relative to the top of the work tree) in `treeish`.
async fn versions(
    repo: &Repo,
    treeish: &str,
    paths: &[String],
) -> Result<HashMap<String, Version>> {
    let mut args = vec![
        "--literal-pathspecs",
        "ls-tree",
        "-z",
        "--full-name",
        treeish,
        "--",
    ];
    args.extend(paths.iter().map(String::as_str));
    let listed = repo.git(&args, &[]).await?;
    let mut found: HashMap<String, Version> = paths.iter().map(|p| (p.clone(), None)).collect();
    for entry in listed.split_terminator('\0') {
        let Some((meta, path)) = entry.split_once('\t') else {
            continue;
        };
        if let [mode, _, id] = meta.split(' ').collect::<Vec<_>>()[..]
            && let Some(version) = found.get_mut(path)
        {
            *version = Some((mode.to_owned(), id.to_owned()));
        }
    }
    Ok(found)
}

/// Who a landing's changes are by, when the worktree's chain does not tell.
pub struct Landing<'a> {
    /// The isolated session's worktree, if it is still there.
    pub from: Option<&'a Repo>,
    /// The session's branch, which the segments recorded name.
    pub branch: &'a str,
    /// The trailers of the segment by the session that holds the rest.
    pub trailers: String,
}

/// Records in the chain of `tree` what a landing changed there since
/// `before`, the snapshot recorded just ahead of it, and carries the review of
/// the session's worktree over; see the module's doc. Each landed file whose
/// changes were all approved in the worktree arrives approved, one partly
/// approved there arrives with the same hunks approved, unless the tree had
/// changes of its own to review in it, which keep the whole file to review.
/// Answers the files `{approved, partly, to_review}`.
pub async fn landed(tree: &Tree, repo: &Repo, before: &str, landing: Landing<'_>) -> Result<Value> {
    let _lock = lock(repo).await;
    flush(&tree.path, repo).await;
    let after = repo.snapshot().await?;
    let paths: Vec<String> = net(repo, before, &after)
        .await?
        .into_iter()
        .map(|change| format!("{}{}", repo.prefix(), change.path))
        .collect();
    let chain = repo.dev_ref(CHAIN);
    let tip = repo
        .git(
            &["for-each-ref", "--format=%(objectname) %(tree)", &chain],
            &[],
        )
        .await?;
    let [tip, tip_tree] = tip.split_whitespace().collect::<Vec<_>>()[..] else {
        bail!("{chain} does not exist");
    };
    let (tip, tip_tree) = (tip.to_owned(), tip_tree.to_owned());
    let result = json!({ "approved": [], "partly": [], "to_review": [] });
    if paths.is_empty() {
        recount(tree, repo, &after).await;
        return Ok(result);
    }
    let old = versions(repo, before, &paths).await?;
    let new = versions(repo, &after, &paths).await?;

    // The landed files' versions along the worktree's chain: at its start, then
    // at each segment that changed one of them.
    let mut states: Vec<(Option<String>, HashMap<String, Version>)> = Vec::new();
    let mut theirs_reviewed = None;
    if let Some(from) = landing.from
        && resolves(repo, &from.dev_ref(CHAIN)).await
    {
        let theirs = from.dev_ref(CHAIN);
        let start = repo
            .git(
                &["rev-list", "--max-parents=0", "--first-parent", &theirs],
                &[],
            )
            .await?;
        let start = start
            .split_whitespace()
            .last()
            .unwrap_or_default()
            .to_owned();
        states.push((None, versions(repo, &start, &paths).await?));
        let range = format!("{start}..{theirs}");
        let mut args = vec![
            "--literal-pathspecs",
            "log",
            "--reverse",
            "--first-parent",
            "--no-show-signature",
            "--format=%H%x1f%B%x1e",
            &range,
            "--",
        ];
        args.extend(paths.iter().map(String::as_str));
        let log = repo.git(&args, &[]).await?;
        for entry in log.split('\x1e') {
            let Some((id, message)) = entry.trim_start().split_once('\x1f') else {
                continue;
            };
            let message = format!(
                "{}\nDev-Landed: {}",
                message.trim_end(),
                line(landing.branch)
            );
            states.push((Some(message), versions(repo, id, &paths).await?));
        }
        theirs_reviewed = match reviewed(from).await? {
            Some((_, reviewed)) => Some(versions(repo, &reviewed, &paths).await?),
            None => None,
        };
    }
    // A file's segments count from the last one that left it as it was here.
    let since: HashMap<&str, usize> = paths
        .iter()
        .filter_map(|path| {
            let at = states
                .iter()
                .rposition(|(_, state)| state[path] == old[path])?;
            Some((path.as_str(), at))
        })
        .collect();

    let env = IDENTITY.map(|(key, value)| (key, OsStr::new(value)));
    let (mut parent, mut current) = (tip.clone(), tip_tree);
    let mut held = old.clone();
    for (at, (message, state)) in states.iter().enumerate().skip(1) {
        let edits: Vec<Edit> = paths
            .iter()
            .filter(|path| since.get(path.as_str()).is_some_and(|&from| from < at))
            .filter(|path| state[*path] != held[*path])
            .map(|path| Edit {
                path: path.clone(),
                blob: state[path].clone(),
            })
            .collect();
        let edited = edit_tree(repo, &current, &edits).await?;
        if edited == current {
            continue;
        }
        for edit in edits {
            held.insert(edit.path, edit.blob);
        }
        let message = message.as_deref().unwrap_or_default();
        let args = [
            "commit-tree",
            "--no-gpg-sign",
            &edited,
            "-p",
            &parent,
            "-m",
            message,
        ];
        parent = repo.git(&args, &env).await?.trim().to_owned();
        current = edited;
    }
    if current != after {
        let trailers = format!("{}\nDev-Landed: {}", landing.trailers, line(landing.branch));
        let args = [
            "commit-tree",
            "--no-gpg-sign",
            &after,
            "-p",
            &parent,
            "-m",
            "landed",
            "-m",
            &trailers,
        ];
        parent = repo.git(&args, &env).await?.trim().to_owned();
    }
    if parent != tip {
        repo.git(&["update-ref", &chain, &parent, &tip], &[])
            .await?;
    }

    let Some((approval, ours)) = reviewed(repo).await? else {
        bail!("{chain} has no review");
    };
    let ours_versions = versions(repo, &ours, &paths).await?;
    let last = states.last().map(|(_, state)| state);
    let (mut approved, mut partly, mut pending, mut edits) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for path in &paths {
        let relative = path[repo.prefix().len()..].to_owned();
        let carried = theirs_reviewed.as_ref().map(|theirs| &theirs[path]);
        let own_review = ours_versions[path] != old[path];
        match carried {
            Some(theirs) if !own_review && *theirs == new[path] => {
                approved.push(relative);
                edits.push(Edit {
                    path: path.clone(),
                    blob: new[path].clone(),
                });
            }
            Some(theirs)
                if !own_review
                    && *theirs != old[path]
                    && since.contains_key(path.as_str())
                    && last.is_some_and(|last| last[path] == new[path]) =>
            {
                partly.push(relative);
                edits.push(Edit {
                    path: path.clone(),
                    blob: theirs.clone(),
                });
            }
            _ => pending.push(relative),
        }
    }
    let carried = edit_tree(repo, &ours, &edits).await?;
    if carried != ours {
        let args = [
            "commit-tree",
            "--no-gpg-sign",
            &carried,
            "-p",
            &approval,
            "-m",
            "approved",
        ];
        let commit = repo.git(&args, &env).await?;
        let args = [
            "update-ref",
            &repo.dev_ref(REVIEWED),
            commit.trim(),
            &approval,
        ];
        repo.git(&args, &[]).await?;
    }
    recount(tree, repo, &after).await;
    Ok(json!({ "approved": approved, "partly": partly, "to_review": pending }))
}

/// A landing moving the branch of an isolated session's worktree onto the
/// origin's branch: rebased or squashed `onto` its commit, the tip of `into`,
/// from `base`, where the branch had started; `before` is the snapshot
/// recorded just ahead of the move.
pub struct Rebased<'a> {
    pub before: &'a str,
    pub base: &'a str,
    pub onto: &'a str,
    pub into: &'a str,
}

/// Records in the chain of `tree` what the move changed, as one segment by
/// the user, and keeps its review as it was: a file approved there stays
/// approved with its new content (what the origin brought in included), and
/// one whose changes all awaited review awaits them on `onto`'s version of
/// it; one partly approved is left so.
pub async fn rebased(tree: &Tree, repo: &Repo, moved: Rebased<'_>) -> Result<()> {
    let _lock = lock(repo).await;
    flush(&tree.path, repo).await;
    let after = repo.snapshot().await?;
    let paths: Vec<String> = net(repo, moved.before, &after)
        .await?
        .into_iter()
        .map(|change| format!("{}{}", repo.prefix(), change.path))
        .collect();
    if paths.is_empty() {
        recount(tree, repo, &after).await;
        return Ok(());
    }
    let env = IDENTITY.map(|(key, value)| (key, OsStr::new(value)));
    let chain = repo.dev_ref(CHAIN);
    let tip = repo
        .git(
            &["for-each-ref", "--format=%(objectname) %(tree)", &chain],
            &[],
        )
        .await?;
    if let [tip, tip_tree] = tip.split_whitespace().collect::<Vec<_>>()[..]
        && tip_tree != after
    {
        let subject = format!("rebased onto {}", line(moved.into));
        let args = [
            "commit-tree",
            "--no-gpg-sign",
            &after,
            "-p",
            tip,
            "-m",
            &subject,
            "-m",
            "Dev-Author: user",
        ];
        let commit = repo.git(&args, &env).await?;
        repo.git(&["update-ref", &chain, commit.trim(), tip], &[])
            .await?;
    }
    let Some((approval, ours)) = reviewed(repo).await? else {
        recount(tree, repo, &after).await;
        return Ok(());
    };
    let (approved, was, now, base, onto) = tokio::try_join!(
        versions(repo, &ours, &paths),
        versions(repo, moved.before, &paths),
        versions(repo, &after, &paths),
        versions(repo, moved.base, &paths),
        versions(repo, moved.onto, &paths),
    )?;
    let edits: Vec<Edit> = paths
        .iter()
        .filter_map(|path| {
            let blob = if approved[path] == was[path] {
                now[path].clone()
            } else if approved[path] == base[path] {
                onto[path].clone()
            } else {
                return None;
            };
            Some(Edit {
                path: path.clone(),
                blob,
            })
        })
        .collect();
    let carried = edit_tree(repo, &ours, &edits).await?;
    if carried != ours {
        let args = [
            "commit-tree",
            "--no-gpg-sign",
            &carried,
            "-p",
            &approval,
            "-m",
            "approved",
        ];
        let commit = repo.git(&args, &env).await?;
        let args = [
            "update-ref",
            &repo.dev_ref(REVIEWED),
            commit.trim(),
            &approval,
        ];
        repo.git(&args, &[]).await?;
    }
    recount(tree, repo, &after).await;
    Ok(())
}

/// `dev/saved`: during a turn, splits the user's write of `path` off the agent's work,
/// `before` being the file's content before that write. Recounts the review.
pub async fn saved(
    tree: &Tree,
    repo: &Repo,
    running: Vec<Running>,
    path: &Path,
    before: Option<&str>,
) -> Result<(), RpcError> {
    let path: PathBuf = path.components().collect();
    let relative = path
        .strip_prefix(&tree.path)
        .ok()
        .and_then(Path::to_str)
        .filter(|relative| !relative.is_empty())
        .ok_or_else(|| RpcError::invalid_params("path must be a file under the root"))?;
    let _lock = lock(repo).await;
    flush(&tree.path, repo).await;
    let current = repo.snapshot().await?;
    if !running.is_empty() {
        let agent = with_content(repo, &current, relative, before).await?;
        record(repo, &agent, &running).await?;
        record(repo, &current, &[]).await?;
    }
    recount(tree, repo, &current).await;
    Ok(())
}

/// Counts what waits for review on a tree not counted yet, if it has a chain.
pub async fn count(tree: &Tree) {
    if tree.review().is_none() {
        recount_now(tree).await;
    }
}

/// Counts what waits for review on a tree again, if it has a chain: the
/// edits queued are recorded first, a snapshot taken and diffed once.
pub async fn recount_now(tree: &Tree) {
    let Ok(repo) = Repo::open(&tree.path).await else {
        return;
    };
    let _lock = lock(&repo).await;
    if !resolves(&repo, &repo.dev_ref(CHAIN)).await {
        // Not reviewed here, its head still tells the other hosts it moved.
        let head = repo
            .git(&["rev-parse", "-q", "--verify", "HEAD"], &[])
            .await;
        tree.set_head(head.ok().map(|head| head.trim().to_owned()));
        return;
    }
    flush(&tree.path, &repo).await;
    match repo.snapshot().await {
        Ok(snapshot) => recount(tree, &repo, &snapshot).await,
        Err(error) => tracing::warn!("cannot snapshot to count the review: {error:#}"),
    }
}

/// `dev/review`: the files that differ from the reviewed tree to a snapshot of the
/// work tree, which `dev/reviewFile` then reads.
pub async fn review(tree: &Tree, repo: &Repo, idle: bool) -> Result<Value, RpcError> {
    let _lock = lock(repo).await;
    let (snapshot, reviewed) = review_snapshot(tree, repo, idle).await?;
    let Some(reviewed) = reviewed else {
        return Ok(json!({ "files": [], "hunks": 0 }));
    };
    let changes = settle(repo, net(repo, &reviewed, &snapshot).await?).await?;
    let ids: Vec<&str> = changes
        .iter()
        .flat_map(|c| c.blobs.iter().flatten())
        .map(String::as_str)
        .collect();
    let sizes = sizes(repo, &ids).await?;
    let review = Review::of(&changes);
    tree.set_review(Some(review));
    let files: Vec<Value> = changes
        .iter()
        .map(|change| {
            let mut file =
                json!({ "path": change.path, "status": change.status, "hunks": change.hunks });
            let large = change
                .blobs
                .iter()
                .flatten()
                .any(|id| sizes.get(id.as_str()).is_some_and(|&size| size > LARGE));
            if large {
                file["skipped"] = "large".into();
            } else if change.binary {
                file["skipped"] = "binary".into();
            }
            file
        })
        .collect();
    Ok(json!({ "files": files, "hunks": review.hunks }))
}

/// `dev/reviewFile`: `path` in the reviewed tree and in the snapshot of the last
/// `dev/review` (taking one if there was none, or a new one if `fresh`, which
/// later ones then read), with the change sets that last touched the lines that differ.
pub async fn review_file(
    daemon: &Daemon,
    tree: &Tree,
    repo: &Repo,
    running: Vec<Running>,
    path: &str,
    fresh: bool,
) -> Result<Value, RpcError> {
    let path = relative(path)?;
    let (snapshot, reviewed) = {
        let _lock = lock(repo).await;
        let snapshot = tree.reviewing().filter(|_| !fresh);
        match snapshot {
            Some(snapshot) => (snapshot, reviewed(repo).await?.map(|(_, tree)| tree)),
            None => review_snapshot(tree, repo, running.is_empty()).await?,
        }
    };
    let full = format!("{}{path}", repo.prefix());
    let sides = [
        reviewed.map(|tree| format!("{tree}:{full}")),
        Some(format!("{snapshot}:{full}")),
    ];
    let names: Vec<&str> = sides
        .iter()
        .map(|side| side.as_deref().unwrap_or("-"))
        .collect();
    let checked = repo
        .git_stdin(
            &["cat-file", "--batch-check"],
            format!("{}\n{}\n", names[0], names[1]).as_bytes(),
        )
        .await?;
    let mut blobs = [None, None];
    for (blob, line) in blobs.iter_mut().zip(checked.lines()) {
        if let [id, "blob", size] = line.split(' ').collect::<Vec<_>>()[..]
            && let Ok(size) = size.parse::<u64>()
        {
            *blob = Some((id.to_owned(), size));
        }
    }
    let skipped =
        |why| json!({ "before": null, "after": null, "origins": [], "lines": [], "skipped": why });
    if blobs.iter().flatten().any(|&(_, size)| size > LARGE) {
        return Ok(skipped("large"));
    }
    let mut contents = [None, None];
    for (content, blob) in contents.iter_mut().zip(&blobs) {
        if let Some((id, _)) = blob {
            let bytes = repo.git_bytes(&["cat-file", "blob", id]).await?;
            match String::from_utf8(bytes) {
                Ok(text) => *content = Some(text),
                Err(_) => return Ok(skipped("binary")),
            }
        }
    }
    let ids = blobs.map(|blob| blob.map(|(id, _)| id));
    let [before, after] = contents;
    let (origins, lines) = match &after {
        Some(after) => attribute(daemon, &running, repo, path, &ids, after).await?,
        None => (Vec::new(), Vec::new()),
    };
    Ok(json!({ "before": before, "after": after, "origins": origins, "lines": lines }))
}

/// A file's approved content in `dev/approve`; `None` removes it.
#[derive(Deserialize)]
pub struct Approved {
    path: String,
    content: Option<String>,
}

impl Approved {
    pub(crate) fn path(&self) -> &str {
        &self.path
    }
}

/// `dev/approve`: gives the reviewed tree `files`' contents, or the work tree's
/// under the root with `all`; returns the hunks and files left to review.
pub async fn approve(
    at: &Tree,
    repo: &Repo,
    files: Option<Vec<Approved>>,
    all: bool,
) -> Result<Value, RpcError> {
    let files = match (files, all) {
        (Some(_), true) | (None, false) => {
            return Err(RpcError::invalid_params("give either files or all"));
        }
        (files, _) => files.unwrap_or_default(),
    };
    for file in &files {
        relative(&file.path)?;
    }
    let _lock = lock(repo).await;
    let Some((commit, tree)) = reviewed(repo).await? else {
        return Err(RpcError::new(
            "nothing to approve: no change was recorded yet",
        ));
    };
    let snapshot = repo.snapshot().await?;
    let approved = if !all {
        approve_files(repo, &tree, &snapshot, &files).await?
    } else if repo.prefix().is_empty() {
        snapshot.clone()
    } else {
        let edits: Vec<Edit> = net(repo, &tree, &snapshot)
            .await?
            .into_iter()
            .map(|change| Edit {
                path: format!("{}{}", repo.prefix(), change.path),
                blob: change.blobs[1].clone().map(|id| (change.mode, id)),
            })
            .collect();
        edit_tree(repo, &tree, &edits).await?
    };
    if approved != tree {
        let env = IDENTITY.map(|(key, value)| (key, OsStr::new(value)));
        let args = [
            "commit-tree",
            "--no-gpg-sign",
            &approved,
            "-p",
            &commit,
            "-m",
            "approved",
        ];
        let approval = repo.git(&args, &env).await?;
        let args = [
            "update-ref",
            &repo.dev_ref(REVIEWED),
            approval.trim(),
            &commit,
        ];
        repo.git(&args, &[]).await?;
    }
    let review = Review::of(&net(repo, &approved, &snapshot).await?);
    at.set_review(Some(review));
    Ok(json!({ "hunks": review.hunks, "files": review.files }))
}

/// The files of `dev/unapprove` and `dev/pr/unapprove`, relative to the root.
#[derive(Deserialize)]
pub struct Unapprove {
    files: Vec<String>,
}

impl Unapprove {
    /// Its files, each once, checked.
    pub(crate) fn files(&self) -> Result<Vec<&str>, RpcError> {
        let mut files: Vec<&str> = Vec::new();
        for file in &self.files {
            let file = relative(file)?;
            if !files.contains(&file) {
                files.push(file);
            }
        }
        Ok(files)
    }
}

/// The mode and blob of the file at `path` (relative to the root) in
/// `treeish`; `None` when it has none there.
pub(crate) async fn file_at(
    repo: &Repo,
    treeish: &str,
    path: &str,
) -> Result<Option<(String, String)>, RpcError> {
    let listed = repo
        .git(&["ls-tree", "-z", "--full-name", treeish, "--", path], &[])
        .await?;
    let full = format!("{}{path}", repo.prefix());
    for entry in listed.split_terminator('\0') {
        let Some((meta, at)) = entry.split_once('\t') else {
            continue;
        };
        if at != full {
            continue;
        }
        return match meta.split(' ').collect::<Vec<_>>()[..] {
            [mode, "blob", id] => Ok(Some((mode.to_owned(), id.to_owned()))),
            _ => Err(RpcError::invalid_params(format!("{path} is not a file"))),
        };
    }
    Ok(None)
}

/// `dev/unapprove`: gives each of `files` back, in the reviewed tree, what it
/// held before the last approval that changed it, so that its changes wait
/// for review again. A file no approval changed, or that holds that already,
/// is left as it is. Returns the hunks and files left to review, the files
/// given back, and those left with why.
///
/// `refs/dev/reviewed` moves by commits of the approved trees, each the parent
/// of the next, from a commit of the chain: the history searched, in the
/// repository, so it survives a restart.
pub async fn unapprove(at: &Tree, repo: &Repo, unapprove: Unapprove) -> Result<Value, RpcError> {
    let files = unapprove.files()?;
    let _lock = lock(repo).await;
    let mut unapproved = Vec::new();
    let mut unchanged = Vec::new();
    let Some((commit, tree)) = reviewed(repo).await? else {
        for path in files {
            unchanged.push(json!({ "path": path, "why": "not_approved" }));
        }
        let result = json!({ "hunks": 0, "files": 0, "unapproved": [], "unchanged": unchanged });
        return Ok(result);
    };
    let name = repo.dev_ref(REVIEWED);
    let mut edits = Vec::new();
    for path in files {
        let args = [
            "--literal-pathspecs",
            "log",
            "--first-parent",
            "-n1",
            "--format=%H",
            "--grep=^approved$",
            &name,
            "--",
            path,
        ];
        let last = repo.git(&args, &[]).await?;
        let last = last.trim();
        if last.is_empty() {
            unchanged.push(json!({ "path": path, "why": "not_approved" }));
            continue;
        }
        let before = file_at(repo, &format!("{last}^"), path).await?;
        if before == file_at(repo, &tree, path).await? {
            unchanged.push(json!({ "path": path, "why": "already_back" }));
            continue;
        }
        edits.push(Edit {
            path: format!("{}{path}", repo.prefix()),
            blob: before,
        });
        unapproved.push(path);
    }
    let reviewed = if edits.is_empty() {
        tree
    } else {
        let reviewed = edit_tree(repo, &tree, &edits).await?;
        let env = IDENTITY.map(|(key, value)| (key, OsStr::new(value)));
        let args = [
            "commit-tree",
            "--no-gpg-sign",
            &reviewed,
            "-p",
            &commit,
            "-m",
            "unapproved",
        ];
        let unapproval = repo.git(&args, &env).await?;
        repo.git(&["update-ref", &name, unapproval.trim(), &commit], &[])
            .await?;
        reviewed
    };
    let snapshot = repo.snapshot().await?;
    let review = Review::of(&net(repo, &reviewed, &snapshot).await?);
    at.set_review(Some(review));
    Ok(json!({
        "hunks": review.hunks,
        "files": review.files,
        "unapproved": unapproved,
        "unchanged": unchanged,
    }))
}

/// `tree` with `files` set to their content, hashed as the work tree's files at
/// their path are. A file keeps its mode in the work tree, else in `tree`.
pub(crate) async fn approve_files(
    repo: &Repo,
    tree: &str,
    snapshot: &str,
    files: &[Approved],
) -> Result<String, RpcError> {
    if files.is_empty() {
        return Ok(tree.to_owned());
    }
    let mut modes = HashMap::new();
    for source in [tree, snapshot] {
        let mut args = vec!["ls-tree", "-z", "--full-name", source, "--"];
        args.extend(files.iter().map(|file| file.path.as_str()));
        let listed = repo.git(&args, &[]).await?;
        for entry in listed.split_terminator('\0') {
            if let Some((meta, path)) = entry.split_once('\t') {
                modes.insert(
                    path.to_owned(),
                    meta.split(' ').next().unwrap_or_default().to_owned(),
                );
            }
        }
    }
    let mut edits = Vec::new();
    for file in files {
        let path = format!("{}{}", repo.prefix(), file.path);
        let mode = modes.get(&path).map_or("100644", String::as_str);
        if !matches!(mode, "100644" | "100755" | "120000") {
            return Err(RpcError::invalid_params(format!(
                "{} is not a file",
                file.path
            )));
        }
        let blob = match &file.content {
            Some(content) => {
                let at = format!("--path={}", file.path);
                let id = repo
                    .git_stdin(&["hash-object", "-w", "--stdin", &at], content.as_bytes())
                    .await?;
                Some((mode.to_owned(), id.trim().to_owned()))
            }
            None => None,
        };
        edits.push(Edit { path, blob });
    }
    Ok(edit_tree(repo, tree, &edits).await?)
}

/// Takes the snapshot `dev/review` and `dev/reviewFile` work on and records the
/// user's edits up to it while no turn runs; returns it with the reviewed tree,
/// `None` without a chain.
async fn review_snapshot(tree: &Tree, repo: &Repo, idle: bool) -> Result<(String, Option<String>)> {
    flush(&tree.path, repo).await;
    let before = reviewed(repo).await?;
    let snapshot = repo.snapshot().await?;
    if idle {
        record(repo, &snapshot, &[]).await?;
    }
    let reviewed = match before {
        Some((_, tree)) => Some(tree),
        None => reviewed(repo).await?.map(|(_, tree)| tree),
    };
    tree.set_reviewing(snapshot.clone());
    Ok((snapshot, reviewed))
}

/// Sets what waits for review on the root to the diff from the reviewed tree to
/// `snapshot`, which is one `git diff` of two trees.
async fn recount(tree: &Tree, repo: &Repo, snapshot: &str) {
    let head = repo
        .git(&["rev-parse", "-q", "--verify", "HEAD"], &[])
        .await;
    tree.set_head(head.ok().map(|head| head.trim().to_owned()));
    let counted = async {
        match reviewed(repo).await? {
            Some((_, tree)) => {
                let changes = settle(repo, net(repo, &tree, snapshot).await?).await?;
                Ok(Some(Review::of(&changes)))
            }
            None => anyhow::Ok(None),
        }
    }
    .await;
    match counted {
        Ok(review) => tree.set_review(review),
        // A tree removed meanwhile has no review left to count.
        Err(_) if !tree.path.exists() => {}
        Err(error) => tracing::warn!("cannot count the review: {error:#}"),
    }
}

/// `changes`, those from the reviewed tree to a snapshot, without the files the
/// snapshot has as the remote has them, on its default branch or on the branch
/// this one tracks, which the reviewed tree takes: what is there already is
/// not left to review in a tree that a pull, a rebase or a checkout brought it
/// to, whatever tool did.
async fn settle(repo: &Repo, changes: Vec<Change>) -> Result<Vec<Change>> {
    if changes.is_empty() {
        return Ok(changes);
    }
    let upstreams = upstreams(repo).await?;
    if upstreams.is_empty() {
        return Ok(changes);
    }
    let full = |change: &Change| format!("{}{}", repo.prefix(), change.path);
    let paths: Vec<String> = changes.iter().map(full).collect();
    let mut there = Vec::with_capacity(upstreams.len());
    for upstream in &upstreams {
        there.push(versions(repo, upstream, &paths).await?);
    }
    let (merged, left): (Vec<Change>, Vec<Change>) = changes.into_iter().partition(|change| {
        let now = change.blobs[1].clone().map(|id| (change.mode.clone(), id));
        there.iter().any(|versions| versions[&full(change)] == now)
    });
    if merged.is_empty() {
        return Ok(left);
    }
    let Some((approval, ours)) = reviewed(repo).await? else {
        return Ok(left);
    };
    let edits: Vec<Edit> = merged
        .iter()
        .map(|change| Edit {
            path: full(change),
            blob: change.blobs[1].clone().map(|id| (change.mode.clone(), id)),
        })
        .collect();
    let settled = edit_tree(repo, &ours, &edits).await?;
    let env = IDENTITY.map(|(key, value)| (key, OsStr::new(value)));
    let args = [
        "commit-tree",
        "--no-gpg-sign",
        &settled,
        "-p",
        &approval,
        "-m",
        "merged upstream",
    ];
    let commit = repo.git(&args, &env).await?;
    let args = [
        "update-ref",
        &repo.dev_ref(REVIEWED),
        commit.trim(),
        &approval,
    ];
    repo.git(&args, &[]).await?;
    Ok(left)
}

/// The refs whose content is not this tree's to review: the default branch as
/// the remote has it (what `upstream/HEAD` or `origin/HEAD` points to, else
/// `origin/main` or `origin/master`), what the branch checked out tracks, and
/// the branch of another host it was rebased onto ([`BASE`]), reviewed there.
async fn upstreams(repo: &Repo) -> Result<Vec<String>> {
    const CANDIDATES: [&str; 4] = [
        "refs/remotes/upstream/HEAD",
        "refs/remotes/origin/HEAD",
        "refs/remotes/origin/main",
        "refs/remotes/origin/master",
    ];
    let mut args = vec!["for-each-ref", "--format=%(refname)"];
    args.extend(CANDIDATES);
    let found = repo.git(&args, &[]).await?;
    let mut refs: Vec<String> = CANDIDATES
        .into_iter()
        .find(|name| found.lines().any(|line| line == *name))
        .map(str::to_owned)
        .into_iter()
        .collect();
    let tracked = repo
        .git(
            &["rev-parse", "--symbolic-full-name", "-q", "@{upstream}"],
            &[],
        )
        .await;
    if let Ok(tracked) = tracked
        && tracked.trim().starts_with("refs/remotes/")
        && !refs.iter().any(|name| name == tracked.trim())
    {
        refs.push(tracked.trim().to_owned());
    }
    let base = repo.dev_ref(BASE);
    if resolves(repo, &base).await {
        refs.push(base);
    }
    Ok(refs)
}

/// `path` if it names a path under the root: relative, without `.`, `..` or newlines.
pub(crate) fn relative(path: &str) -> Result<&str, RpcError> {
    let plain = !path.is_empty()
        && !path.contains('\n')
        && Path::new(path)
            .components()
            .all(|c| matches!(c, Component::Normal(_)));
    if plain {
        Ok(path)
    } else {
        Err(RpcError::invalid_params(
            "path must be relative to the root",
        ))
    }
}

async fn resolves(repo: &Repo, name: &str) -> bool {
    repo.git(&["rev-parse", "--verify", "-q", name], &[])
        .await
        .is_ok()
}

/// The commit and tree of `refs/dev/reviewed`, which starts at the chain's tip
/// when only the chain exists; `None` without a chain.
async fn reviewed(repo: &Repo) -> Result<Option<(String, String)>> {
    let (chain, reviewed) = (repo.dev_ref(CHAIN), repo.dev_ref(REVIEWED));
    let format = "--format=%(refname) %(objectname) %(tree)";
    let refs = repo
        .git(&["for-each-ref", format, &chain, &reviewed], &[])
        .await?;
    let mut tip = None;
    for line in refs.lines() {
        if let [name, commit, tree] = line.split(' ').collect::<Vec<_>>()[..] {
            let found = Some((commit.to_owned(), tree.to_owned()));
            if name == reviewed {
                return Ok(found);
            }
            if name == chain {
                tip = found;
            }
        }
    }
    if let Some((commit, _)) = &tip {
        repo.git(&["update-ref", &reviewed, commit, ""], &[])
            .await?;
    }
    Ok(tip)
}

/// Commits `tree` onto the chain as a segment by one of the turns `agent`, or
/// by the user when there is none, unless it is the tip's tree. Without a
/// chain, `tree` becomes its starting point and the reviewed state.
async fn record(repo: &Repo, tree: &str, agent: &[Running]) -> Result<()> {
    let chain = repo.dev_ref(CHAIN);
    let tip = repo
        .git(
            &["for-each-ref", "--format=%(objectname) %(tree)", &chain],
            &[],
        )
        .await?;
    let tip: Vec<&str> = tip.split_whitespace().collect();
    let (parent, subject, trailers) = match (tip.as_slice(), agent) {
        ([], _) => (None, "starting point".to_owned(), String::new()),
        ([_, tip_tree], _) if tip_tree == &tree => return Ok(()),
        ([tip, _], [_, ..]) => (Some(*tip), "agent edits".to_owned(), trailers(agent)),
        ([tip, _], []) => (
            Some(*tip),
            "user edits".to_owned(),
            "Dev-Author: user".to_owned(),
        ),
        _ => bail!("unexpected {chain}: {tip:?}"),
    };
    let mut args = vec!["commit-tree", "--no-gpg-sign", tree, "-m", &subject];
    if let Some(parent) = parent {
        args.extend(["-p", parent, "-m", &trailers]);
    }
    let env = IDENTITY.map(|(key, value)| (key, OsStr::new(value)));
    let commit = repo.git(&args, &env).await?;
    let commit = commit.trim();
    repo.git(
        &["update-ref", &chain, commit, parent.unwrap_or_default()],
        &[],
    )
    .await?;
    if parent.is_none() {
        repo.git(&["update-ref", &repo.dev_ref(REVIEWED), commit], &[])
            .await?;
    }
    Ok(())
}

/// `tree` with the file at `path` (relative to the root) set to `content`, or
/// removed when `None`. Files the tree does not track are left alone.
async fn with_content(
    repo: &Repo,
    tree: &str,
    path: &str,
    content: Option<&str>,
) -> Result<String> {
    let entry = repo
        .git(&["ls-tree", "-z", "--full-name", tree, "--", path], &[])
        .await?;
    let Some((meta, full_path)) = entry.trim_end_matches('\0').split_once('\t') else {
        return Ok(tree.to_owned());
    };
    let [mode, "blob", _] = meta.split(' ').collect::<Vec<_>>()[..] else {
        return Ok(tree.to_owned());
    };
    let blob = match content {
        Some(content) => {
            let path = format!("--path={path}");
            let blob = repo
                .git_stdin(&["hash-object", "-w", "--stdin", &path], content.as_bytes())
                .await?;
            Some((mode.to_owned(), blob.trim().to_owned()))
        }
        None => None,
    };
    let edit = Edit {
        path: full_path.to_owned(),
        blob,
    };
    edit_tree(repo, tree, &[edit]).await
}

/// A file of a tree to set to a blob, `(mode, id)`, or to remove.
pub(crate) struct Edit {
    /// From the top of the work tree.
    pub(crate) path: String,
    pub(crate) blob: Option<(String, String)>,
}

/// `tree` with `edits` made, through a private index.
pub(crate) async fn edit_tree(repo: &Repo, tree: &str, edits: &[Edit]) -> Result<String> {
    if edits.is_empty() {
        return Ok(tree.to_owned());
    }
    let none = "0".repeat(tree.len());
    let mut info = Vec::new();
    for edit in edits {
        let (mode, id) = match &edit.blob {
            Some((mode, id)) => (mode.as_str(), id.as_str()),
            None => ("0", none.as_str()),
        };
        info.extend_from_slice(format!("{mode} {id}\t{}\0", edit.path).as_bytes());
    }
    let index = repo.temp_index();
    let env = [("GIT_INDEX_FILE", index.as_os_str())];
    let result = async {
        repo.git(&["read-tree", tree], &env).await?;
        repo.git_stdin_bytes(&["update-index", "-z", "--index-info"], &info, &env)
            .await?;
        Ok(repo.git(&["write-tree"], &env).await?.trim().to_owned())
    }
    .await;
    let _ = std::fs::remove_file(&index);
    result
}

/// A file that differs under the root between two trees.
pub(crate) struct Change {
    /// Relative to the root.
    pub(crate) path: String,
    pub(crate) status: &'static str,
    /// The hunks of its diff, one at least: a binary file, an empty one or a mere
    /// change of mode counts as one.
    pub(crate) hunks: u64,
    additions: u64,
    deletions: u64,
    pub(crate) binary: bool,
    /// Its blob on each side, if any.
    pub(crate) blobs: [Option<String>; 2],
    /// Its mode in the second tree.
    pub(crate) mode: String,
}

/// The files that differ under the root from tree `from` to tree `to`, from one
/// `git diff` with both its raw and its `-U0` patch output.
pub(crate) async fn net(repo: &Repo, from: &str, to: &str) -> Result<Vec<Change>> {
    let out = repo
        .git_bytes(&[
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--submodule=short",
            "--no-renames",
            "--relative",
            "--raw",
            "--no-abbrev",
            "--patch",
            "-U0",
            "-z",
            from,
            to,
        ])
        .await?;
    let mut changes = Vec::new();
    let mut typechanges = Vec::new();
    let mut rest = &out[..];
    while let Some(entry) = rest.strip_prefix(b":") {
        let mut fields = entry.splitn(3, |&b| b == 0);
        let (Some(meta), Some(path), Some(after)) = (fields.next(), fields.next(), fields.next())
        else {
            bail!("unexpected git diff output");
        };
        let meta = String::from_utf8_lossy(meta);
        let [_, mode, old, new, status] = meta.split(' ').collect::<Vec<_>>()[..] else {
            bail!("unexpected git diff entry: {meta}");
        };
        let blob = |id: &str| (!id.bytes().all(|b| b == b'0')).then(|| id.to_owned());
        typechanges.push(status.starts_with('T'));
        changes.push(Change {
            path: String::from_utf8_lossy(path).into_owned(),
            status: match status {
                "A" => "A",
                "D" => "D",
                _ => "M",
            },
            hunks: 0,
            additions: 0,
            deletions: 0,
            binary: false,
            blobs: [blob(old), blob(new)],
            mode: mode.to_owned(),
        });
        rest = after;
    }
    // The patch has one section per file in the same order, two for a change of type.
    let patch = rest.strip_prefix(b"\0").unwrap_or(rest);
    let mut sections = Vec::new();
    for line in patch.split(|&b| b == b'\n') {
        if line.starts_with(b"diff --git ") {
            sections.push((0, false, 0, 0));
        } else if let Some((hunks, binary, added, deleted)) = sections.last_mut() {
            *hunks += u64::from(line.starts_with(b"@@ "));
            *binary |= line.starts_with(b"Binary files ");
            if *hunks > 0 {
                *added += u64::from(line.first() == Some(&b'+'));
                *deleted += u64::from(line.first() == Some(&b'-'));
            }
        }
    }
    let mut sections = sections.into_iter();
    for (change, typechange) in changes.iter_mut().zip(typechanges) {
        for (hunks, binary, added, deleted) in
            sections.by_ref().take(if typechange { 2 } else { 1 })
        {
            change.hunks += hunks;
            change.additions += added;
            change.deletions += deleted;
            change.binary |= binary;
        }
        change.hunks = change.hunks.max(1);
    }
    Ok(changes)
}

pub(crate) fn total(changes: &[Change]) -> u64 {
    changes.iter().map(|change| change.hunks).sum()
}

/// The sizes of the blobs `ids`.
pub(crate) async fn sizes<'a>(repo: &Repo, ids: &[&'a str]) -> Result<HashMap<&'a str, u64>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let input: String = ids.iter().map(|id| format!("{id}\n")).collect();
    let checked = repo
        .git_stdin(&["cat-file", "--batch-check"], input.as_bytes())
        .await?;
    Ok(ids
        .iter()
        .zip(checked.lines())
        .filter_map(|(id, line)| Some((*id, line.rsplit(' ').next()?.parse().ok()?)))
        .collect())
}

/// Who last changed the lines of `after` that differ from the blob `ids[0]`:
/// the origins, oldest to newest on the chain, and `{ start, count, origin }`
/// ranges of `dev/reviewFile`. Lines
/// the chain's segments do not explain get no range, but those of the turns
/// `running`, which no segment holds yet.
async fn attribute(
    daemon: &Daemon,
    running: &[Running],
    repo: &Repo,
    path: &str,
    ids: &[Option<String>; 2],
    after: &str,
) -> Result<(Vec<Value>, Vec<Value>)> {
    let changed = changed_lines(repo, ids, after).await?;
    if changed.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let blamed = blamed(repo, path, ids, after).await?;
    let mut known = blamed.origins.clone();
    let name = |id: &str| {
        daemon
            .registry
            .get(id)
            .map_or(id, |spec| spec.name.as_str())
            .to_owned()
    };
    for origin in known.values_mut() {
        let each = origin.get_mut("one_of").and_then(Value::as_array_mut);
        for one in each.into_iter().flatten() {
            if let Some(agent) = one["agent"].as_str() {
                one["agent"] = name(agent).into();
            }
        }
        if let Some(agent) = origin["agent"].as_str() {
            origin["agent"] = name(agent).into();
        }
    }
    let uncommitted = origin(running, name);
    let mut origins: Vec<(Option<&str>, Value)> = Vec::new();
    let mut indices: HashMap<Option<&str>, usize> = HashMap::new();
    let mut lines: Vec<(u64, u64, usize)> = Vec::new();
    for (start, count, commit) in &blamed.ranges {
        let origin = match commit {
            Some(commit) => known.get(commit.as_str()),
            None => uncommitted.as_ref(),
        };
        let Some(origin) = origin else { continue };
        let end = start + count;
        for &(first, length) in &changed {
            let (from, to) = ((*start).max(first), end.min(first + length));
            if from >= to {
                continue;
            }
            let index = *indices.entry(commit.as_deref()).or_insert_with(|| {
                origins.push((commit.as_deref(), origin.clone()));
                origins.len() - 1
            });
            match lines.last_mut() {
                Some((last, length, at)) if *at == index && *last + *length == from => {
                    *length += to - from
                }
                _ => lines.push((from, to - from, index)),
            }
        }
    }
    // The running turn's lines are the newest.
    let position = |commit: Option<&str>| {
        commit.map_or(usize::MAX, |commit| {
            blamed.positions.get(commit).copied().unwrap_or_default()
        })
    };
    let mut order: Vec<usize> = (0..origins.len()).collect();
    order.sort_by_key(|&index| position(origins[index].0));
    let mut moved = vec![0; order.len()];
    for (to, &from) in order.iter().enumerate() {
        moved[from] = to;
    }
    let lines = lines
        .into_iter()
        .map(|(start, count, origin)| {
            json!({ "start": start, "count": count, "origin": moved[origin] })
        })
        .collect();
    let origins = order
        .into_iter()
        .map(|index| std::mem::take(&mut origins[index].1))
        .collect();
    Ok((origins, lines))
}

/// The ranges `(start, count)` of the lines of `after` that differ from the blob
/// `ids[0]`: all of them when there is none.
pub(crate) async fn changed_lines(
    repo: &Repo,
    ids: &[Option<String>; 2],
    after: &str,
) -> Result<Vec<(u64, u64)>> {
    let [Some(before), Some(id)] = ids else {
        let count = after.lines().count() as u64;
        return Ok(if count > 0 {
            vec![(1, count)]
        } else {
            Vec::new()
        });
    };
    let diff = repo
        .git(
            &[
                "diff",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "--text",
                "-U0",
                before,
                id,
            ],
            &[],
        )
        .await?;
    let mut changed = Vec::new();
    for header in diff.lines().filter_map(|line| line.strip_prefix("@@ ")) {
        let Some(added) = header.split(' ').find_map(|part| part.strip_prefix('+')) else {
            continue;
        };
        let (start, count) = added.split_once(',').unwrap_or((added, "1"));
        if let (Ok(start), Ok(count)) = (start.parse::<u64>(), count.parse::<u64>())
            && count > 0
        {
            changed.push((start, count));
        }
    }
    Ok(changed)
}

/// What the chain's segments tell of a file's content.
struct Blamed {
    /// `(start, count, commit)` sorted by start, the commit `None` for lines no
    /// segment holds. Lines from the chain's starting point or before are left out.
    ranges: Vec<(u64, u64, Option<String>)>,
    /// The origins of `dev/reviewFile` of the segments by commit, with the
    /// agent's id where its name goes.
    origins: HashMap<String, Value>,
    /// The position on the chain of each commit of `ranges`, from its start.
    positions: HashMap<String, usize>,
}

/// How many [`Blamed`] are kept.
const BLAMES: usize = 64;

/// The [`Blamed`] of `after`, the content of the blob `ids[1]` at `path`, kept
/// by chain tip, path and blob: all it depends on.
async fn blamed(
    repo: &Repo,
    path: &str,
    ids: &[Option<String>; 2],
    after: &str,
) -> Result<Arc<Blamed>> {
    static KEPT: LazyLock<Mutex<HashMap<[String; 3], Arc<Blamed>>>> = LazyLock::new(Mutex::default);
    let tip = repo
        .git(&["rev-parse", "--verify", "-q", &repo.dev_ref(CHAIN)], &[])
        .await
        .unwrap_or_default();
    let key = [
        tip.trim().to_owned(),
        path.to_owned(),
        ids[1].clone().unwrap_or_default(),
    ];
    let kept = KEPT
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&key)
        .cloned();
    if let Some(blamed) = kept {
        return Ok(blamed);
    }
    let (ranges, positions) = blame(repo, &key[0], path, after).await?;
    let commits: HashSet<&str> = ranges
        .iter()
        .filter_map(|(_, _, commit)| commit.as_deref())
        .collect();
    let origins = segments(repo, &commits).await?;
    let blamed = Arc::new(Blamed {
        ranges,
        origins,
        positions,
    });
    let mut kept = KEPT.lock().unwrap_or_else(PoisonError::into_inner);
    if kept.len() >= BLAMES {
        kept.clear();
    }
    kept.insert(key, blamed.clone());
    Ok(blamed)
}

type Ranges = Vec<(u64, u64, Option<String>)>;

/// `git blame` of `after` as `path`'s content over the chain's segments up to
/// `tip`: the [`Blamed`] ranges and positions.
async fn blame(
    repo: &Repo,
    tip: &str,
    path: &str,
    after: &str,
) -> Result<(Ranges, HashMap<String, usize>)> {
    let all = || {
        (
            vec![(1, after.lines().count() as u64, None)],
            HashMap::new(),
        )
    };
    if tip.is_empty() {
        return Ok(all());
    }
    let chain = repo.git(&["rev-list", tip], &[]).await?;
    let chain: Vec<&str> = chain.split_whitespace().rev().collect();
    let Some(start) = chain.first() else {
        return Ok(all());
    };
    let range = format!("{start}..{tip}");
    let args = [
        "-c",
        "blame.ignoreRevsFile=",
        "blame",
        "--incremental",
        "--contents",
        "-",
        &range,
        "--",
        path,
    ];
    // A path the chain's tip lacks is new since it.
    let Ok(out) = repo.git_stdin_bytes(&args, after.as_bytes(), &[]).await else {
        return Ok(all());
    };
    let out = String::from_utf8_lossy(&out);
    let mut ranges = Vec::new();
    let mut boundaries = HashSet::new();
    let mut header = true;
    let mut commit = "";
    for line in out.lines() {
        if header {
            header = false;
            if let [id, _, start, count] = line.split(' ').collect::<Vec<_>>()[..]
                && let (Ok(start), Ok(count)) = (start.parse::<u64>(), count.parse::<u64>())
            {
                commit = id;
                ranges.push((start, count, id));
            }
        } else if line == "boundary" {
            boundaries.insert(commit);
        } else if line.starts_with("filename ") {
            header = true;
        }
    }
    ranges.retain(|(_, _, id)| !boundaries.contains(id));
    ranges.sort_unstable();
    let ranges: Ranges = ranges
        .into_iter()
        .map(|(start, count, id)| {
            let committed = !id.bytes().all(|b| b == b'0');
            (start, count, committed.then(|| id.to_owned()))
        })
        .collect();
    let blamed: HashSet<&str> = ranges.iter().filter_map(|r| r.2.as_deref()).collect();
    let positions = chain
        .iter()
        .enumerate()
        .filter(|(_, id)| blamed.contains(*id))
        .map(|(position, id)| ((*id).to_owned(), position))
        .collect();
    Ok((ranges, positions))
}

/// The origin a `Dev-One-Of` trailer's value tells.
fn one_of(value: &str) -> Option<Value> {
    let mut parts = value.splitn(3, ' ');
    let (session, turn, agent) = (parts.next()?, parts.next()?, parts.next()?);
    let turn: u64 = turn.parse().ok()?;
    let mut origin = json!({ "author": "agent", "agent": agent, "turn": turn });
    if session != dev_socket::MAIN_SESSION {
        origin["session"] = session.into();
    }
    Some(origin)
}

/// The [`Blamed`] origins of the chain's segments `commits`.
async fn segments(repo: &Repo, commits: &HashSet<&str>) -> Result<HashMap<String, Value>> {
    if commits.is_empty() {
        return Ok(HashMap::new());
    }
    let input: String = commits.iter().map(|commit| format!("{commit}\n")).collect();
    let log = repo
        .git_stdin(
            &[
                "log",
                "--no-walk=unsorted",
                "--no-show-signature",
                "--format=%H%x1f%B%x1e",
                "--stdin",
            ],
            input.as_bytes(),
        )
        .await?;
    let mut origins = HashMap::new();
    for entry in log.split('\x1e') {
        let Some((id, message)) = entry.trim_start().split_once('\x1f') else {
            continue;
        };
        if !commits.contains(id) {
            continue;
        }
        let trailer = |key: &str| {
            message
                .lines()
                .skip(1)
                .find_map(|line| line.strip_prefix(key)?.strip_prefix(": "))
        };
        let origin = match trailer("Dev-Author") {
            Some("user") => match trailer("Dev-Landed") {
                Some(branch) => json!({ "author": "user", "landed": branch }),
                None => json!({ "author": "user" }),
            },
            Some("agent") => {
                let Some(agent) = trailer("Dev-Agent") else {
                    continue;
                };
                let mut origin = json!({ "author": "agent", "agent": agent });
                if let Some(session) = trailer("Dev-Session") {
                    origin["session"] = session.into();
                }
                if let Some(id) = trailer("Dev-Subagent") {
                    origin["subagent"] = json!({
                        "id": id,
                        "name": trailer("Dev-Subagent-Name").unwrap_or_default(),
                        "task": trailer("Dev-Task").unwrap_or_default(),
                    });
                }
                if let Some(tool) = trailer("Dev-Tool") {
                    origin["tool"] = tool.into();
                }
                if let Some(branch) = trailer("Dev-Landed") {
                    origin["landed"] = branch.into();
                }
                if let Some(turn) = trailer("Dev-Turn").and_then(|t| t.parse::<u64>().ok()) {
                    origin["turn"] = turn.into();
                }
                let one_of: Vec<Value> = message
                    .lines()
                    .skip(1)
                    .filter_map(|line| one_of(line.strip_prefix("Dev-One-Of: ")?))
                    .collect();
                if !one_of.is_empty() {
                    origin["one_of"] = one_of.into();
                }
                origin
            }
            _ => continue,
        };
        origins.insert(id.to_owned(), origin);
    }
    Ok(origins)
}

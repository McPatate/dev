//! Change sets and their review. `refs/dev/changes` is a chain of commits, each
//! holding a snapshot of the work tree, so that a commit's diff to its parent is one
//! segment of work by the agent or by the user; they tell who last changed each
//! line. The chain's first commit is its starting point, not a segment.
//! `refs/dev/reviewed` is a commit whose tree is what the user approved: the review
//! is the difference from that tree to the work tree as it is now.
//!
//! A segment's message is its title (`user edits` for the user's) followed by the
//! trailers `Dev-Author: agent|user` and, for the agent's, `Dev-Agent: <id>` and
//! `Dev-Turn: <n>`.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use anyhow::{Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::OwnedMutexGuard;

use crate::snapshot::Repo;
use crate::state::{Daemon, Root};
use crate::wire::RpcError;

const CHAIN: &str = "changes";
const REVIEWED: &str = "reviewed";
const LARGE: u64 = 2 << 20;
const TITLE: usize = 80;

/// Commits are made as this, whatever the user's git config says.
const IDENTITY: [(&str, &str); 4] = [
    ("GIT_AUTHOR_NAME", "dev"),
    ("GIT_AUTHOR_EMAIL", "dev@localhost"),
    ("GIT_COMMITTER_NAME", "dev"),
    ("GIT_COMMITTER_EMAIL", "dev@localhost"),
];

/// The agent turn running on a root, which the work tree's changes are attributed to.
#[derive(Clone)]
pub struct Running {
    pub agent: String,
    pub turn: u64,
    pub title: String,
}

/// A segment title from a send's note: the first line of its own prose, cut to
/// [`TITLE`] chars. Fenced blocks, blockquotes and `path:12-30` references are what
/// the editor adds around a selection; the first line is taken when there is nothing else.
pub fn title(note: Option<&str>) -> String {
    let note = note.unwrap_or_default();
    let line = prose(note)
        .or_else(|| note.lines().map(str::trim).find(|line| !line.is_empty()))
        .unwrap_or("sketch");
    let line: String = line
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if line.chars().count() <= TITLE {
        return line;
    }
    let mut cut: String = line.chars().take(TITLE - 1).collect();
    cut.push('…');
    cut
}

/// The first non-blank line of `note` outside fenced blocks, blockquotes and
/// reference lines.
fn prose(note: &str) -> Option<&str> {
    let mut fence: Option<(char, usize)> = None;
    for line in note.lines().map(str::trim) {
        let marker = line.chars().next().filter(|c| *c == '`' || *c == '~');
        let run = marker.map_or(0, |c| line.chars().take_while(|&x| x == c).count());
        match (fence, marker) {
            (Some((c, open)), Some(m)) if m == c && run >= open && run == line.len() => {
                fence = None;
            }
            (Some(_), _) => {}
            (None, Some(m)) if run >= 3 => fence = Some((m, run)),
            _ if line.is_empty() || line.starts_with('>') || is_reference(line) => {}
            _ => return Some(line),
        }
    }
    None
}

/// Whether `line` is a `path:line` or `path:first-last` reference.
fn is_reference(line: &str) -> bool {
    let Some((path, lines)) = line.rsplit_once(':') else {
        return false;
    };
    let mut bounds = lines.splitn(2, '-');
    !path.is_empty()
        && !path.contains(char::is_whitespace)
        && bounds.all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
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

/// Records the user's edits since the chain's tip, up to `snapshot` when the turn
/// already took one, then attributes the work tree's changes to `running` until
/// [`turn_ended`].
pub async fn turn_started(root: &Root, repo: &Repo, running: Running, snapshot: Option<String>) {
    let _lock = lock(repo).await;
    let recorded = async {
        let tree = match snapshot {
            Some(tree) => tree,
            None => repo.snapshot().await?,
        };
        record(repo, &tree, None).await
    }
    .await;
    if let Err(error) = recorded {
        tracing::warn!("cannot record the user's changes: {error:#}");
    }
    root.state().running = Some(running);
}

/// Records the turn's changes, counts what waits for review and returns the
/// snapshot it took.
pub async fn turn_ended(root: &Root, repo: &Repo) -> Option<String> {
    let _lock = lock(repo).await;
    let running = root.state().running.take();
    let tree = match repo.snapshot().await {
        Ok(tree) => tree,
        Err(error) => {
            tracing::warn!("cannot snapshot after turn: {error:#}");
            return None;
        }
    };
    if let Err(error) = record(repo, &tree, running.as_ref()).await {
        tracing::warn!("cannot record the turn's changes: {error:#}");
    }
    recount(root, repo, &tree).await;
    Some(tree)
}

/// `dev/saved`: during a turn, splits the user's write of `path` off the agent's work,
/// `before` being the file's content before that write. Recounts the review.
pub async fn saved(
    root: &Root,
    repo: &Repo,
    path: &Path,
    before: Option<&str>,
) -> Result<(), RpcError> {
    let path: PathBuf = path.components().collect();
    let relative = path
        .strip_prefix(&root.path)
        .ok()
        .and_then(Path::to_str)
        .filter(|relative| !relative.is_empty())
        .ok_or_else(|| RpcError::invalid_params("path must be a file under the root"))?;
    let _lock = lock(repo).await;
    let running = root.state().running.clone();
    let current = repo.snapshot().await?;
    if let Some(running) = running {
        let agent = with_content(repo, &current, relative, before).await?;
        record(repo, &agent, Some(&running)).await?;
        record(repo, &current, None).await?;
    }
    recount(root, repo, &current).await;
    Ok(())
}

/// Counts what waits for review on a root not counted yet, if it has a chain.
pub async fn count(root: &Root) {
    if root.state().review.is_some() {
        return;
    }
    let Ok(repo) = Repo::open(&root.path).await else {
        return;
    };
    let _lock = lock(&repo).await;
    if !resolves(&repo, &repo.dev_ref(CHAIN)).await {
        return;
    }
    match repo.snapshot().await {
        Ok(snapshot) => recount(root, &repo, &snapshot).await,
        Err(error) => tracing::warn!("cannot snapshot to count the review: {error:#}"),
    }
}

/// `dev/review`: the files that differ from the reviewed tree to a snapshot of the
/// work tree, which `dev/reviewFile` then reads.
pub async fn review(root: &Root, repo: &Repo) -> Result<Value, RpcError> {
    let _lock = lock(repo).await;
    let (snapshot, reviewed) = review_snapshot(root, repo).await?;
    let Some(reviewed) = reviewed else {
        return Ok(json!({ "files": [], "hunks": 0 }));
    };
    let changes = net(repo, &reviewed, &snapshot).await?;
    let ids: Vec<&str> = changes
        .iter()
        .flat_map(|c| c.blobs.iter().flatten())
        .map(String::as_str)
        .collect();
    let sizes = sizes(repo, &ids).await?;
    let hunks = total(&changes);
    root.set_review(Some(hunks));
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
    Ok(json!({ "files": files, "hunks": hunks }))
}

/// `dev/reviewFile`: `path` in the reviewed tree and in the snapshot of the last
/// `dev/review` (taking one if there was none), with the change sets that last
/// touched the lines that differ.
pub async fn review_file(
    daemon: &Daemon,
    root: &Root,
    repo: &Repo,
    path: &str,
) -> Result<Value, RpcError> {
    let path = relative(path)?;
    let (snapshot, reviewed) = {
        let _lock = lock(repo).await;
        let snapshot = root.state().reviewing.clone();
        match snapshot {
            Some(snapshot) => (snapshot, reviewed(repo).await?.map(|(_, tree)| tree)),
            None => review_snapshot(root, repo).await?,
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
        Some(after) => attribute(daemon, root, repo, path, &ids, after).await?,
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

/// `dev/approve`: gives the reviewed tree `files`' contents, or the work tree's
/// under the root with `all`; returns the hunks left to review.
pub async fn approve(
    root: &Root,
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
    let hunks = total(&net(repo, &approved, &snapshot).await?);
    root.set_review(Some(hunks));
    Ok(json!({ "hunks": hunks }))
}

/// The reviewed tree with `files` set to their content, hashed as the work tree's
/// files at their path are. A file keeps its mode in the work tree, else in the
/// reviewed tree.
async fn approve_files(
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
async fn review_snapshot(root: &Root, repo: &Repo) -> Result<(String, Option<String>)> {
    let before = reviewed(repo).await?;
    let snapshot = repo.snapshot().await?;
    if root.state().running.is_none() {
        record(repo, &snapshot, None).await?;
    }
    let reviewed = match before {
        Some((_, tree)) => Some(tree),
        None => reviewed(repo).await?.map(|(_, tree)| tree),
    };
    root.state().reviewing = Some(snapshot.clone());
    Ok((snapshot, reviewed))
}

/// Sets the root's count of hunks waiting for review to the diff from the
/// reviewed tree to `snapshot`, which is one `git diff` of two trees.
async fn recount(root: &Root, repo: &Repo, snapshot: &str) {
    let counted = async {
        match reviewed(repo).await? {
            Some((_, tree)) => Ok(Some(total(&net(repo, &tree, snapshot).await?))),
            None => anyhow::Ok(None),
        }
    }
    .await;
    match counted {
        Ok(review) => root.set_review(review),
        Err(error) => tracing::warn!("cannot count the review: {error:#}"),
    }
}

/// `path` if it names a path under the root: relative, without `.`, `..` or newlines.
fn relative(path: &str) -> Result<&str, RpcError> {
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

/// Commits `tree` onto the chain as a segment by `agent`, or by the user when `None`,
/// unless it is the tip's tree. Without a chain, `tree` becomes its starting point
/// and the reviewed state.
async fn record(repo: &Repo, tree: &str, agent: Option<&Running>) -> Result<()> {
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
        ([tip, _], Some(agent)) => (
            Some(*tip),
            agent.title.clone(),
            format!(
                "Dev-Author: agent\nDev-Agent: {}\nDev-Turn: {}",
                agent.agent, agent.turn
            ),
        ),
        ([tip, _], None) => (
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
struct Edit {
    /// From the top of the work tree.
    path: String,
    blob: Option<(String, String)>,
}

/// `tree` with `edits` made, through a private index.
async fn edit_tree(repo: &Repo, tree: &str, edits: &[Edit]) -> Result<String> {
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
struct Change {
    /// Relative to the root.
    path: String,
    status: &'static str,
    /// The hunks of its diff, one at least: a binary file, an empty one or a mere
    /// change of mode counts as one.
    hunks: u64,
    binary: bool,
    /// Its blob on each side, if any.
    blobs: [Option<String>; 2],
    /// Its mode in the second tree.
    mode: String,
}

/// The files that differ under the root from tree `from` to tree `to`, from one
/// `git diff` with both its raw and its `-U0` patch output.
async fn net(repo: &Repo, from: &str, to: &str) -> Result<Vec<Change>> {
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
            sections.push((0, false));
        } else if let Some((hunks, binary)) = sections.last_mut() {
            *hunks += u64::from(line.starts_with(b"@@ "));
            *binary |= line.starts_with(b"Binary files ");
        }
    }
    let mut sections = sections.into_iter();
    for (change, typechange) in changes.iter_mut().zip(typechanges) {
        for (hunks, binary) in sections.by_ref().take(if typechange { 2 } else { 1 }) {
            change.hunks += hunks;
            change.binary |= binary;
        }
        change.hunks = change.hunks.max(1);
    }
    Ok(changes)
}

fn total(changes: &[Change]) -> u64 {
    changes.iter().map(|change| change.hunks).sum()
}

/// The sizes of the blobs `ids`.
async fn sizes<'a>(repo: &Repo, ids: &[&'a str]) -> Result<HashMap<&'a str, u64>> {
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
/// the chain's segments do not explain get no range, but those of the turn
/// running, which no segment holds yet.
async fn attribute(
    daemon: &Daemon,
    root: &Root,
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
    let running = root.state().running.clone();
    let name = |id: &str| {
        daemon
            .registry
            .get(id)
            .map_or(id, |spec| spec.name.as_str())
            .to_owned()
    };
    for origin in known.values_mut() {
        if let Some(agent) = origin["agent"].as_str() {
            origin["agent"] = name(agent).into();
        }
    }
    let uncommitted = running.map(|running| {
        json!({ "author": "agent", "agent": name(&running.agent), "turn": running.turn, "title": running.title })
    });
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
async fn changed_lines(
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
            Some("user") => json!({ "author": "user" }),
            Some("agent") => {
                let (Some(agent), Some(turn)) = (
                    trailer("Dev-Agent"),
                    trailer("Dev-Turn").and_then(|t| t.parse::<u64>().ok()),
                ) else {
                    continue;
                };
                let title = message.lines().next().unwrap_or_default();
                json!({ "author": "agent", "agent": agent, "turn": turn, "title": title })
            }
            _ => continue,
        };
        origins.insert(id.to_owned(), origin);
    }
    Ok(origins)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_skip_what_the_editor_adds() {
        assert_eq!(title(Some("\n  fix it  \nmore")), "fix it");
        assert_eq!(title(None), "sketch");
        let hunk = "```diff\n--- a/x\n+++ b/x\n-old\n```\n\nwhy is this here?";
        assert_eq!(title(Some(hunk)), "why is this here?");
        let selection = "about this:\n\nsrc/q.lua:1-2\n````lua\n```x```\n````\n";
        assert_eq!(title(Some(selection)), "about this:");
        let after = "src/q.lua:1-2\n````lua\ns = [[\n```x```\n````\n\nexplain";
        assert_eq!(title(Some(after)), "explain");
        assert_eq!(
            title(Some("> quoted\n>\n> text\nsrc/a.rs:3\nreply")),
            "reply"
        );
        assert_eq!(title(Some("```diff\n-a\n```")), "```diff");
        assert_eq!(title(Some("> only a quote")), "> only a quote");
        assert_eq!(
            title(Some("see main.rs:12 for it")),
            "see main.rs:12 for it"
        );
    }
}

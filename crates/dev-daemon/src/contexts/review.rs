//! The PR as a review source, with the shapes of the review of change sets: what
//! differs from the merge base of HEAD and the PR's base branch to the work tree,
//! minus what the user marked viewed. `refs/dev/pr-viewed` (per worktree) is a
//! commit whose tree is the viewed state and whose parent is the merge base that
//! state was built on.
//!
//! When the merge base changes (the base branch moved and was merged in, or the
//! branch was rebased), the viewed state is rebuilt from the new merge base: a file
//! the PR changes stays viewed when its viewed content is its content at HEAD.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use anyhow::{Result, bail};
use serde_json::{Value, json};
use tokio::sync::OwnedMutexGuard;

use super::gh::Gh;
use super::{Context, base_remote, of, stored};
use crate::changes::{self, Approved, Edit, Unapprove};
use crate::snapshot::Repo;
use crate::wire::RpcError;

const VIEWED: &str = "pr-viewed";

/// The snapshot the last `dev/pr/review` of each root took, which
/// `dev/pr/reviewFile` reads.
static REVIEWING: LazyLock<Mutex<HashMap<PathBuf, String>>> = LazyLock::new(Mutex::default);

fn reviewing() -> std::sync::MutexGuard<'static, HashMap<PathBuf, String>> {
    REVIEWING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Forgets the snapshots taken for the roots at or under `dir`.
pub(super) fn forget(dir: &Path) {
    reviewing().retain(|root, _| !root.starts_with(dir));
}

/// Serializes the updates of a work tree's viewed state.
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

/// The merge base of HEAD and the PR's base branch: `branch.<name>.gh-merge-base`
/// (which `dev/context/open` and `gh pr create` set) on the base remote, else
/// that remote's default branch.
pub(super) async fn merge_base(repo: &Repo) -> Result<String, RpcError> {
    let branch = repo
        .git(&["symbolic-ref", "-q", "--short", "HEAD"], &[])
        .await
        .map(|branch| branch.trim().to_owned());
    // A review checkout is detached: its marker names the PR's base.
    let checkout = || {
        of(repo.root())
            .filter(Context::checkout)
            .and_then(|checkout| checkout.base)
    };
    let (branch, name) = match branch {
        Ok(branch) => {
            let key = format!("branch.{branch}.gh-merge-base");
            let name = repo.git(&["config", "--get", &key], &[]).await;
            (branch, name)
        }
        Err(_) => match checkout() {
            Some(base) => ("HEAD".to_owned(), Ok(base)),
            None => {
                return Err(RpcError::new(
                    "HEAD is not on a branch: there is no PR to review",
                ));
            }
        },
    };
    let key = format!("branch.{branch}.gh-merge-base");
    let remote = base_remote(repo).await?;
    let base = match name {
        Ok(name) => {
            let src = format!("refs/heads/{}", name.trim());
            stored(repo, &remote.name, &src)
                .await
                .unwrap_or_else(|| format!("refs/remotes/{}/{}", remote.name, name.trim()))
        }
        Err(_) => format!("refs/remotes/{}/HEAD", remote.name),
    };
    let found = repo.git(&["merge-base", &base, "HEAD"], &[]).await;
    match found {
        Ok(found) => Ok(found.trim().to_owned()),
        Err(_) => Err(RpcError::new(format!(
            "no merge base of {branch} with {base}: fetch the PR's base branch, or set it with `git config {key} <branch>`"
        ))),
    }
}

/// The commit and tree of the viewed state on merge base `base`, which starts as
/// the merge base's tree and is rebuilt when the merge base changed.
async fn viewed(repo: &Repo, base: &str) -> Result<(String, String)> {
    let name = repo.dev_ref(VIEWED);
    let format = "--format=%(objectname) %(tree) %(parent)";
    let found = repo.git(&["for-each-ref", format, &name], &[]).await?;
    let (old, tree) = match found.split_whitespace().collect::<Vec<_>>()[..] {
        [commit, tree, parent] if parent == base => {
            return Ok((commit.to_owned(), tree.to_owned()));
        }
        [commit, tree, _] => (commit.to_owned(), rebuilt(repo, tree, base).await?),
        [] => (String::new(), base.to_owned()),
        _ => bail!("unexpected {name}: {found}"),
    };
    let tree = repo
        .git(&["rev-parse", &format!("{tree}^{{tree}}")], &[])
        .await?
        .trim()
        .to_owned();
    let commit = commit(repo, &tree, base).await?;
    repo.git(&["update-ref", &name, &commit, &old], &[]).await?;
    Ok((commit, tree))
}

async fn commit(repo: &Repo, tree: &str, base: &str) -> Result<String> {
    let env = changes::IDENTITY.map(|(key, value)| (key, OsStr::new(value)));
    let args = [
        "commit-tree",
        "--no-gpg-sign",
        tree,
        "-p",
        base,
        "-m",
        "viewed",
    ];
    Ok(repo.git(&args, &env).await?.trim().to_owned())
}

/// The tree of merge base `base` with the files the PR changes set to their
/// content at HEAD where that is their content in the old viewed tree `old`.
async fn rebuilt(repo: &Repo, old: &str, base: &str) -> Result<String> {
    let changed = raw(repo, base, "HEAD").await?;
    let unviewed: HashSet<String> = raw(repo, old, "HEAD")
        .await?
        .into_iter()
        .map(|edit| edit.path)
        .collect();
    let kept: Vec<Edit> = changed
        .into_iter()
        .filter(|edit| !unviewed.contains(&edit.path))
        .collect();
    changes::edit_tree(repo, base, &kept).await
}

/// The files of the whole repository that differ from `from` to `to`, as the
/// edits that make `from` into `to`.
async fn raw(repo: &Repo, from: &str, to: &str) -> Result<Vec<Edit>> {
    let out = repo
        .git_bytes(&[
            "diff",
            "--no-ext-diff",
            "--no-renames",
            "--raw",
            "--no-abbrev",
            "-z",
            from,
            to,
        ])
        .await?;
    let mut edits = Vec::new();
    let mut fields = out.split(|&b| b == 0);
    while let (Some(meta), Some(path)) = (fields.next(), fields.next()) {
        let meta = String::from_utf8_lossy(meta);
        let [_, mode, _, id, _] = meta.trim_start_matches(':').split(' ').collect::<Vec<_>>()[..]
        else {
            break;
        };
        let blob = (!id.bytes().all(|b| b == b'0')).then(|| (mode.to_owned(), id.to_owned()));
        edits.push(Edit {
            path: String::from_utf8_lossy(path).into_owned(),
            blob,
        });
    }
    Ok(edits)
}

/// `dev/pr/review`: the files that differ from the viewed state to a snapshot of
/// the work tree, which `dev/pr/reviewFile` then reads, and those of the PR
/// viewed as they are (`viewed`).
pub async fn review(root: &Path, repo: &Repo) -> Result<Value, RpcError> {
    let (base, snapshot) = tokio::join!(merge_base(repo), repo.snapshot());
    let (base, snapshot) = (base?, snapshot?);
    let _lock = lock(repo).await;
    let (_, viewed) = viewed(repo, &base).await?;
    reviewing().insert(root.to_path_buf(), snapshot.clone());
    let changes = changes::net(repo, &viewed, &snapshot).await?;
    let ids: Vec<&str> = changes
        .iter()
        .flat_map(|c| c.blobs.iter().flatten())
        .map(String::as_str)
        .collect();
    let sizes = changes::sizes(repo, &ids).await?;
    let files: Vec<Value> = changes
        .iter()
        .map(|change| {
            let mut file =
                json!({ "path": change.path, "status": change.status, "hunks": change.hunks });
            let large = change.blobs.iter().flatten().any(|id| {
                sizes
                    .get(id.as_str())
                    .is_some_and(|&size| size > changes::LARGE)
            });
            if large {
                file["skipped"] = "large".into();
            } else if change.binary {
                file["skipped"] = "binary".into();
            }
            file
        })
        .collect();
    let seen: Vec<String> = changes::net(repo, &base, &viewed)
        .await?
        .into_iter()
        .map(|change| change.path)
        .filter(|path| changes.iter().all(|change| change.path != *path))
        .collect();
    let mut result = json!({
        "base": base,
        "files": files,
        "hunks": changes::total(&changes),
        "viewed": seen,
    });
    if let Some(number) = of(root).and_then(|context| context.number) {
        result["number"] = number.into();
    }
    Ok(result)
}

/// `dev/pr/baseFile`: `path` as it is at the merge base of the branch checked
/// out, which the whole diff of the file is made against, whatever was marked
/// viewed: `base`, null for a file the branch adds; `skipped` says why a file
/// too large or not text has none.
pub async fn base_file(repo: &Repo, path: &str) -> Result<Value, RpcError> {
    let path = changes::relative(path)?;
    let base = merge_base(repo).await?;
    let name = format!("{base}:{}{path}", repo.prefix());
    let checked = repo
        .git_stdin(
            &["cat-file", "--batch-check"],
            format!("{name}\n").as_bytes(),
        )
        .await?;
    let [id, "blob", size] = checked.trim().split(' ').collect::<Vec<_>>()[..] else {
        return Ok(json!({ "base": null }));
    };
    if size.parse::<u64>().is_ok_and(|size| size > changes::LARGE) {
        return Ok(json!({ "base": null, "skipped": "large" }));
    }
    let bytes = repo.git_bytes(&["cat-file", "blob", id]).await?;
    Ok(match String::from_utf8(bytes) {
        Ok(text) => json!({ "base": text }),
        Err(_) => json!({ "base": null, "skipped": "binary" }),
    })
}

/// `dev/pr/reviewFile`: `path` in the viewed state and in the snapshot of the last
/// `dev/pr/review` (taking one if there was none, or a new one if `fresh`, which
/// later ones then read), with the PR's commits that last touched the lines that
/// differ, or the user for lines not committed.
pub async fn review_file(
    root: &Path,
    repo: &Repo,
    path: &str,
    fresh: bool,
) -> Result<Value, RpcError> {
    let path = changes::relative(path)?;
    let base = merge_base(repo).await?;
    let (snapshot, viewed) = {
        let _lock = lock(repo).await;
        let (_, viewed) = viewed(repo, &base).await?;
        let kept = reviewing().get(root).cloned().filter(|_| !fresh);
        let snapshot = match kept {
            Some(snapshot) => snapshot,
            None => {
                let snapshot = repo.snapshot().await?;
                reviewing().insert(root.to_path_buf(), snapshot.clone());
                snapshot
            }
        };
        (snapshot, viewed)
    };
    let full = format!("{}{path}", repo.prefix());
    let names = format!("{viewed}:{full}\n{snapshot}:{full}\n");
    let checked = repo
        .git_stdin(&["cat-file", "--batch-check"], names.as_bytes())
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
    if blobs
        .iter()
        .flatten()
        .any(|&(_, size)| size > changes::LARGE)
    {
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
        Some(after) => attribute(repo, &base, path, &ids, after).await?,
        None => (Vec::new(), Vec::new()),
    };
    Ok(json!({ "before": before, "after": after, "origins": origins, "lines": lines }))
}

/// Who last changed the lines of `after` that differ from the blob `ids[0]`, by
/// `git blame` over the commits from `base` to HEAD: the origins, the PR's
/// commits oldest first then the user's uncommitted lines, and the
/// `{ start, count, origin }` ranges. Lines from `base` or before get no range.
async fn attribute(
    repo: &Repo,
    base: &str,
    path: &str,
    ids: &[Option<String>; 2],
    after: &str,
) -> Result<(Vec<Value>, Vec<Value>)> {
    let changed = changes::changed_lines(repo, ids, after).await?;
    if changed.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let range = format!("{base}..HEAD");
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
    let mut ranges: Vec<(u64, u64, Option<String>)> = Vec::new();
    let mut commits: HashMap<String, (String, String)> = HashMap::new();
    // A path HEAD lacks is the user's.
    let list = ["rev-list", "--reverse", &range];
    let (blamed, listed) = tokio::join!(
        repo.git_stdin_bytes(&args, after.as_bytes(), &[]),
        repo.git(&list, &[])
    );
    match blamed {
        Ok(out) => {
            let out = String::from_utf8_lossy(&out);
            let mut boundaries = HashSet::new();
            let mut header = true;
            let mut commit = String::new();
            for line in out.lines() {
                if header {
                    header = false;
                    if let [id, _, start, count] = line.split(' ').collect::<Vec<_>>()[..]
                        && let (Ok(start), Ok(count)) = (start.parse::<u64>(), count.parse::<u64>())
                    {
                        commit = id.to_owned();
                        let committed = !id.bytes().all(|b| b == b'0');
                        ranges.push((start, count, committed.then(|| id.to_owned())));
                    }
                } else if line == "boundary" {
                    boundaries.insert(commit.clone());
                } else if let Some(who) = line.strip_prefix("author ") {
                    commits.entry(commit.clone()).or_default().0 = who.to_owned();
                } else if let Some(title) = line.strip_prefix("summary ") {
                    commits.entry(commit.clone()).or_default().1 = title.to_owned();
                } else if line.starts_with("filename ") {
                    header = true;
                }
            }
            ranges.retain(|(_, _, id)| id.as_ref().is_none_or(|id| !boundaries.contains(id)));
            ranges.sort_unstable();
        }
        Err(_) => ranges.push((1, after.lines().count() as u64, None)),
    }
    let positions: HashMap<String, usize> = listed?
        .split_whitespace()
        .enumerate()
        .map(|(position, id)| (id.to_owned(), position))
        .collect();
    let origin = |commit: Option<&str>| match commit {
        Some(sha) => {
            let (who, title) = commits.get(sha).cloned().unwrap_or_default();
            json!({ "author": "commit", "sha": sha, "title": title, "who": who })
        }
        None => json!({ "author": "user" }),
    };
    let mut origins: Vec<(Option<&str>, Value)> = Vec::new();
    let mut indices: HashMap<Option<&str>, usize> = HashMap::new();
    let mut lines: Vec<(u64, u64, usize)> = Vec::new();
    for (start, count, commit) in &ranges {
        let end = start + count;
        for &(first, length) in &changed {
            let (from, to) = ((*start).max(first), end.min(first + length));
            if from >= to {
                continue;
            }
            let index = *indices.entry(commit.as_deref()).or_insert_with(|| {
                origins.push((commit.as_deref(), origin(commit.as_deref())));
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
    let position = |commit: Option<&str>| {
        commit.map_or(usize::MAX, |commit| {
            positions.get(commit).copied().unwrap_or_default()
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

/// `dev/pr/approve`: marks `files`' contents viewed, or the work tree's under the
/// root with `all`; returns the hunks and files left to review.
pub async fn approve(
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
        changes::relative(file.path())?;
    }
    let (base, snapshot) = tokio::join!(merge_base(repo), repo.snapshot());
    let (base, snapshot) = (base?, snapshot?);
    let _lock = lock(repo).await;
    let (commit, tree) = viewed(repo, &base).await?;
    let approved = if !all {
        changes::approve_files(repo, &tree, &snapshot, &files).await?
    } else if repo.prefix().is_empty() {
        snapshot.clone()
    } else {
        let edits: Vec<Edit> = changes::net(repo, &tree, &snapshot)
            .await?
            .into_iter()
            .map(|change| Edit {
                path: format!("{}{}", repo.prefix(), change.path),
                blob: change.blobs[1].clone().map(|id| (change.mode, id)),
            })
            .collect();
        changes::edit_tree(repo, &tree, &edits).await?
    };
    if approved != tree {
        let approval = self::commit(repo, &approved, &base).await?;
        let name = repo.dev_ref(VIEWED);
        repo.git(&["update-ref", &name, &approval, &commit], &[])
            .await?;
    }
    let left = changes::Review::of(&changes::net(repo, &approved, &snapshot).await?);
    Ok(json!({ "hunks": left.hunks, "files": left.files }))
}

/// The files of the PR `number` as GitHub has them for the user: the PR's id
/// there, its head commit, and whether each file is ticked viewed.
async fn on_github(
    gh: Gh<'_>,
    repo: &str,
    number: u64,
) -> Result<(String, String, HashMap<String, bool>), RpcError> {
    const QUERY: &str = "query=query($owner: String!, $name: String!, $number: Int!, $cursor: String) { \
        repository(owner: $owner, name: $name) { pullRequest(number: $number) { id headRefOid \
        files(first: 100, after: $cursor) { pageInfo { hasNextPage endCursor } \
        nodes { path viewerViewedState } } } } }";
    let (owner, name) = super::repo_name(repo)?;
    let (owner, name) = (format!("owner={owner}"), format!("name={name}"));
    let number = format!("number={number}");
    let mut files = HashMap::new();
    let mut cursor: Option<String> = None;
    loop {
        let mut args = vec![
            "api", "graphql", "-F", &owner, "-F", &name, "-F", &number, "-f", QUERY,
        ];
        let after = cursor.as_ref().map(|cursor| format!("cursor={cursor}"));
        if let Some(after) = &after {
            args.extend(["-f", after]);
        }
        let answer: Value = gh.json(&args).await?;
        let pr = &answer["data"]["repository"]["pullRequest"];
        for file in pr["files"]["nodes"].as_array().into_iter().flatten() {
            if let Some(path) = file["path"].as_str() {
                files.insert(path.to_owned(), file["viewerViewedState"] == "VIEWED");
            }
        }
        let page = &pr["files"]["pageInfo"];
        match page["endCursor"].as_str() {
            Some(end) if page["hasNextPage"] == true => cursor = Some(end.to_owned()),
            _ => {
                let text = |key: &str| pr[key].as_str().unwrap_or_default().to_owned();
                return Ok((text("id"), text("headRefOid"), files));
            }
        }
    }
}

/// Ticks on GitHub the files `mark` of the PR `id` as viewed, and unticks
/// `unmark`, a request per fifty.
async fn tick(gh: Gh<'_>, id: &str, mark: &[String], unmark: &[String]) -> Result<(), RpcError> {
    let changes: Vec<(&str, &String)> = mark
        .iter()
        .map(|path| ("markFileAsViewed", path))
        .chain(unmark.iter().map(|path| ("unmarkFileAsViewed", path)))
        .collect();
    for batch in changes.chunks(50) {
        let fields: String = batch
            .iter()
            .enumerate()
            .map(|(n, (mutation, path))| {
                format!(
                    "m{n}: {mutation}(input: {{pullRequestId: {}, path: {}}}) {{ clientMutationId }} ",
                    json!(id),
                    json!(path)
                )
            })
            .collect();
        let query = format!("query=mutation {{ {fields}}}");
        let _: Value = gh.json(&["api", "graphql", "-f", &query]).await?;
    }
    Ok(())
}

/// `dev/pr/viewed`: brings the viewed state of the PR at `root` and the ticks
/// of its files on GitHub together. A file is ticked there once all of it is
/// viewed here. With `pull`, what is ticked there is viewed here too, unless
/// it was viewed here before it changed, which unticks it there, and what is
/// viewed here is ticked there; else `files` (all of them when `None`) are
/// ticked or unticked as they are here. Nothing when the checkout is not at
/// the head GitHub has: the two would not speak of the same files.
pub async fn sync(
    root: &Path,
    repo: &Repo,
    files: Option<Vec<String>>,
    pull: bool,
) -> Result<Value, RpcError> {
    let apart = |why: &str| Ok(json!({ "synced": false, "why": why }));
    let Some((context, number)) =
        of(root).and_then(|context| Some((context.clone(), context.number?)))
    else {
        return apart("no PR");
    };
    let gh = Gh::new(root, Some(&context.repo));
    let (id, head, ticked) = on_github(gh, &context.repo, number).await?;
    let here = repo.git(&["rev-parse", "HEAD"], &[]).await?;
    if id.is_empty() || here.trim() != head {
        return apart("the checkout is not at the PR's head on GitHub");
    }
    let base = merge_base(repo).await?;
    let _lock = lock(repo).await;
    let (commit, tree) = viewed(repo, &base).await?;
    let changed = raw(repo, &base, "HEAD").await?;
    let unviewed: HashSet<String> = raw(repo, &tree, "HEAD")
        .await?
        .into_iter()
        .map(|edit| edit.path)
        .collect();
    let asked: Option<HashSet<String>> = files.map(|files| {
        files
            .into_iter()
            .map(|path| format!("{}{path}", repo.prefix()))
            .collect()
    });
    // The files viewed here at an earlier content: what changed in them since
    // was not seen, whatever GitHub's tick says, which it drops only some
    // seconds after a push.
    let seen_before: HashSet<String> = raw(repo, &base, &tree)
        .await?
        .into_iter()
        .map(|edit| edit.path)
        .collect();
    let (mut mark, mut unmark, mut pulled) = (Vec::new(), Vec::new(), Vec::new());
    for edit in changed {
        let Some(&there) = ticked.get(&edit.path) else {
            continue;
        };
        let viewed_here = !unviewed.contains(&edit.path);
        if asked
            .as_ref()
            .is_some_and(|asked| !asked.contains(&edit.path))
        {
            continue;
        }
        match (viewed_here, there) {
            (true, false) => mark.push(edit.path),
            (false, true) if pull && !seen_before.contains(&edit.path) => pulled.push(edit),
            (false, true) => unmark.push(edit.path),
            _ => {}
        }
    }
    if !pulled.is_empty() {
        let seen = changes::edit_tree(repo, &tree, &pulled).await?;
        let seen = self::commit(repo, &seen, &base).await?;
        let name = repo.dev_ref(VIEWED);
        repo.git(&["update-ref", &name, &seen, &commit], &[])
            .await?;
    }
    drop(_lock);
    tick(gh, &id, &mark, &unmark).await?;
    Ok(json!({
        "synced": true,
        "marked": mark.len(),
        "unmarked": unmark.len(),
        "pulled": pulled.len(),
    }))
}

/// `dev/pr/unapprove`: marks `files` not viewed again: each gets back, in the
/// viewed state, its content at the merge base; one that has it already is left
/// as it is. Returns the hunks and files left to review, the files marked not
/// viewed, and those left with why.
pub async fn unapprove(repo: &Repo, unapprove: Unapprove) -> Result<Value, RpcError> {
    let files = unapprove.files()?;
    let base = merge_base(repo).await?;
    let _lock = lock(repo).await;
    let (commit, tree) = viewed(repo, &base).await?;
    let mut edits = Vec::new();
    let mut unapproved = Vec::new();
    let mut unchanged = Vec::new();
    for path in files {
        let at_base = changes::file_at(repo, &base, path).await?;
        if at_base == changes::file_at(repo, &tree, path).await? {
            unchanged.push(json!({ "path": path, "why": "not_viewed" }));
            continue;
        }
        edits.push(Edit {
            path: format!("{}{path}", repo.prefix()),
            blob: at_base,
        });
        unapproved.push(path);
    }
    let viewed = if edits.is_empty() {
        tree
    } else {
        let viewed = changes::edit_tree(repo, &tree, &edits).await?;
        let unviewed = self::commit(repo, &viewed, &base).await?;
        let name = repo.dev_ref(VIEWED);
        repo.git(&["update-ref", &name, &unviewed, &commit], &[])
            .await?;
        viewed
    };
    let snapshot = repo.snapshot().await?;
    let left = changes::Review::of(&changes::net(repo, &viewed, &snapshot).await?);
    Ok(json!({
        "hunks": left.hunks,
        "files": left.files,
        "unapproved": unapproved,
        "unchanged": unchanged,
    }))
}

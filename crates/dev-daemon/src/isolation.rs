//! Isolated sessions: a session that works in a git worktree of its own, on a
//! branch `dev/<session>` made from a tree of its workspace (its origin), so
//! that its edits never mix with those of the sessions sharing that tree.
//!
//! The worktree is a tree of the workspace like any other (its own review of
//! the agents' changes, its stack, its PR), marked as the session's: the
//! other sessions' turns record nothing there. It goes where the workspace's
//! trees dev makes go, a workspace without a name being adopted as one first.
//! Its work comes back to the origin by [`land`], or as its own PR.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use dev_socket::MAIN_SESSION;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;

use crate::changes;
use crate::contexts;
use crate::conversation::Conversation;
use crate::sessions::Land;
use crate::snapshot::{self, Repo};
use crate::state::{Daemon, Root, now};
use crate::store::{self, Isolated, Origin};
use crate::wire::RpcError;
use crate::workspaces::link::{self, branches, current};
use crate::workspaces::{self, Link, SessionTree, TreeMeta, Workspace};

/// What [`make`] made, and whether the origin had uncommitted changes then.
pub struct Made {
    pub isolated: Isolated,
    pub dirty: bool,
}

impl Made {
    /// The note that starts the session's life in its worktree.
    pub fn note(&self, how: &str) -> Value {
        let Isolated { tree, branch, from } = &self.isolated;
        let base = from.branch.as_deref().unwrap_or("a detached HEAD");
        let dirty = if self.dirty {
            "its uncommitted changes were not carried over"
        } else {
            "it had no uncommitted changes"
        };
        let text = format!(
            "{how} its own worktree {} on branch {branch}, made from {base} at {} of {}; {dirty}",
            tree.display(),
            short(&from.commit),
            from.tree.display()
        );
        json!({
            "kind": "note",
            "text": text,
            "isolated": {
                "tree": tree,
                "branch": branch,
                "from": { "tree": from.tree, "branch": from.branch, "commit": from.commit },
                "dirty": self.dirty,
            },
        })
    }
}

fn short(commit: &str) -> &str {
    commit.get(..12).unwrap_or(commit)
}

fn failed(what: &str, error: &anyhow::Error) -> RpcError {
    RpcError::new(format!("{what}: {error:#}"))
}

/// The tree an isolated worktree of `source`'s workspace is made from: `tree`
/// when given, else the tree `source` runs in, else the workspace's cwd; never
/// a session's own worktree.
pub fn origin(root: &Root, source: &Conversation, tree: Option<&str>) -> Result<PathBuf, RpcError> {
    let layout = root.layout();
    let usable =
        |path: &Path| layout.trees.iter().any(|t| t == path) && layout.owner(path).is_none();
    if let Some(tree) = tree {
        let path = Path::new(tree);
        if !path.is_absolute() {
            return Err(RpcError::invalid_params("tree must be an absolute path"));
        }
        let path = store::resolve(path);
        if !usable(&path) {
            return Err(RpcError::new(format!(
                "{} is no tree of this workspace a session can be isolated from",
                path.display()
            )));
        }
        return Ok(path);
    }
    let state = source.state();
    let runs = match &state.saved.isolated {
        Some(isolated) => Some(isolated.from.tree.clone()),
        None => state.saved.cwd.clone(),
    };
    runs.into_iter()
        .chain([layout.cwd.clone()])
        .chain(layout.trees.iter().cloned())
        .find(|path| usable(path))
        .ok_or_else(|| RpcError::new("this workspace has no git tree to isolate a session from"))
}

/// The named workspace at `home`, the workspace without a name there adopted
/// as one first, under the name of its folder.
async fn named(daemon: &Daemon, home: &Path) -> Workspace {
    if let Some(workspace) = daemon.workspaces.by_home(home) {
        return workspace;
    }
    let base = home.file_name().map_or_else(
        || "workspace".to_owned(),
        |n| n.to_string_lossy().into_owned(),
    );
    let name = (1..)
        .map(|n| match n {
            1 => base.clone(),
            n => format!("{base}-{n}"),
        })
        .find(|name| daemon.workspaces.find(name).is_none())
        .expect("some name is free");
    let mut trees = Vec::new();
    if Repo::open(home).await.is_ok() {
        trees.push(link::tree_meta(home, false).await);
    }
    let dirs = daemon.data.join(workspaces::WORKSPACES);
    let slug = workspaces::slug(&name);
    let dir = (1..)
        .map(|n| match n {
            1 => dirs.join(&slug),
            n => dirs.join(format!("{slug}-{n}")),
        })
        .find(|dir| !dir.exists() && daemon.workspaces.all().iter().all(|w| &w.dir != dir))
        .expect("some name is free");
    let workspace = Workspace {
        name,
        home: home.to_path_buf(),
        made: false,
        dir,
        trees,
        created: now(),
        children: false,
        of: None,
        satellites: Vec::new(),
    };
    tracing::info!(
        "adopted {} as the workspace {} to hold a session's worktree",
        home.display(),
        workspace.name
    );
    daemon
        .workspaces
        .change(|list| list.push(workspace.clone()));
    workspace
}

/// `name` as a branch name's last part: what git refuses becomes `-`.
fn branch_part(name: &str) -> String {
    let part: String = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let part = part.replace("..", "-");
    let part = part.trim_start_matches('.').trim_end_matches(".lock");
    let part = part.trim_end_matches('.');
    if part.is_empty() {
        "session".to_owned()
    } else {
        part.to_owned()
    }
}

/// Makes the worktree of the session `conversation` of the workspace `root`
/// from the tree `from`: on a new branch `dev/<name>` from its `HEAD`, its
/// uncommitted changes left where they are. Registers it as a tree of the
/// workspace, marked as the session's.
pub async fn make(
    daemon: &Daemon,
    root: &Root,
    conversation: &Conversation,
    from: &Path,
) -> Result<Made, RpcError> {
    let repo = Repo::open(from)
        .await
        .map_err(|error| failed("cannot isolate a session", &error))?;
    if !repo.prefix().is_empty() {
        return Err(RpcError::new(format!(
            "{} is inside a git work tree, not at its top: no worktree is made of it",
            from.display()
        )));
    }
    let commit = repo
        .git(&["rev-parse", "--verify", "-q", "HEAD^{commit}"], &[])
        .await
        .map_err(|_| RpcError::new(format!("{} has no commit yet", from.display())))?
        .trim()
        .to_owned();
    let base = current(from).await;
    let dirty = contexts::status(from)
        .await
        .map_err(|error| failed("cannot isolate a session", &error))?
        .dirty;
    let (id, name) = (conversation.id(), conversation.name());
    let workspace = named(daemon, &root.path).await;
    std::fs::create_dir_all(&workspace.dir).map_err(|error| {
        RpcError::new(format!("cannot make {}: {error}", workspace.dir.display()))
    })?;
    let dir = store::resolve(&workspace.dir);
    let stem = format!(
        "{}-{}",
        from.file_name()
            .map_or_else(|| "tree".into(), |n| n.to_string_lossy()),
        branch_part(&name)
    );
    let path = (1..)
        .map(|n| match n {
            1 => dir.join(&stem),
            n => dir.join(format!("{stem}-{n}")),
        })
        .find(|path| !path.exists() && workspace.tree(path).is_none())
        .expect("some name is free");
    let taken = branches(from).await;
    let part = branch_part(&name);
    let branch = (1..)
        .map(|n| match n {
            1 => format!("dev/{part}"),
            n => format!("dev/{part}-{n}"),
        })
        .find(|branch| !taken.contains(branch))
        .expect("some name is free");
    let target = path.to_string_lossy();
    repo.git(
        &["worktree", "add", "-q", "-b", &branch, &target, &commit],
        &[],
    )
    .await
    .map_err(|error| failed("cannot make the session's worktree", &error))?;
    let path = store::resolve(&path);
    let made_from = workspace.tree(from);
    let remote = made_from.and_then(|tree| tree.repo.clone());
    if let Some(remote) = &remote
        && let Err(error) = contexts::mark(&path, remote, base.as_deref(), &branch).await
    {
        tracing::warn!(
            "cannot mark {} as a branch context: {error:#}",
            path.display()
        );
    }
    let meta = TreeMeta {
        path: path.clone(),
        repo: remote,
        remote: made_from.and_then(|tree| tree.remote.clone()),
        stack: vec![Link::branch(&branch, base.clone(), false)],
        known: branches(&path).await,
        session: Some(SessionTree {
            id: id.clone(),
            from: from.to_path_buf(),
            base: base.clone(),
        }),
        ..TreeMeta::default()
    };
    daemon.workspaces.change(|list| {
        if let Some(held) = list.iter_mut().find(|w| w.home == workspace.home) {
            held.trees.push(meta);
        }
    });
    daemon.relayout(&root.path);
    workspaces::changed(daemon);
    tracing::info!(
        "made {} on {branch} for the session {name} of {}",
        path.display(),
        root.path.display()
    );
    Ok(Made {
        isolated: Isolated {
            tree: path,
            branch,
            from: Origin {
                tree: from.to_path_buf(),
                branch: base,
                commit,
            },
        },
        dirty,
    })
}

/// What deleting the worktree and branch of `isolated` would lose, if
/// anything: uncommitted changes there, commits of its branch neither in the
/// branch it was made from nor pushed.
pub async fn unsafe_to_delete(isolated: &Isolated) -> Option<String> {
    let tree = &isolated.tree;
    let mut lost = Vec::new();
    if tree.is_dir() {
        match contexts::status(tree).await {
            Ok(status) if status.dirty => {
                lost.push(format!(
                    "its worktree {} has uncommitted changes",
                    tree.display()
                ));
            }
            Ok(_) => {}
            Err(error) => lost.push(format!("{error:#}")),
        }
    }
    let at = if tree.is_dir() {
        tree
    } else {
        &isolated.from.tree
    };
    let base = isolated
        .from
        .branch
        .clone()
        .unwrap_or_else(|| isolated.from.commit.clone());
    let head = format!("refs/heads/{}", isolated.branch);
    let count = Repo::at(at)
        .git(
            &[
                "rev-list",
                "--count",
                &head,
                "--not",
                &base,
                "--remotes",
                "--",
            ],
            &[],
        )
        .await;
    if let Ok(count) = count {
        let count: u64 = count.trim().parse().unwrap_or(0);
        if count > 0 {
            let commits = if count == 1 { "commit" } else { "commits" };
            lost.push(format!(
                "its branch {} has {count} {commits} neither in {base} nor pushed",
                isolated.branch
            ));
        }
    }
    (!lost.is_empty()).then(|| lost.join(", and "))
}

/// Removes the worktree of `isolated` and its branch, and the tree from the
/// workspace at `home`.
pub async fn remove(daemon: &Daemon, home: &Path, isolated: &Isolated) {
    let tree = &isolated.tree;
    let origin = Repo::at(&isolated.from.tree);
    if tree.is_dir() {
        let dev_refs = Repo::open(tree).await.ok().map(|repo| repo.dev_ref(""));
        let target = tree.to_string_lossy();
        if let Err(error) = origin
            .git(&["worktree", "remove", "--force", &target], &[])
            .await
        {
            tracing::warn!("cannot remove the worktree {}: {error:#}", tree.display());
        }
        // The daemon's own refs of that worktree, which a new one of its name would inherit.
        if let Some(dev_refs) = dev_refs.filter(|refs| refs != "refs/dev/") {
            let refs = origin
                .git(
                    &["for-each-ref", "--format=delete %(refname)", &dev_refs],
                    &[],
                )
                .await
                .unwrap_or_default();
            if !refs.is_empty() {
                let _ = origin
                    .git_stdin(&["update-ref", "--stdin"], refs.as_bytes())
                    .await;
            }
        }
    } else {
        let _ = origin.git(&["worktree", "prune"], &[]).await;
    }
    if let Err(error) = origin
        .git(&["branch", "-D", "--", &isolated.branch], &[])
        .await
    {
        tracing::warn!("cannot delete the branch {}: {error:#}", isolated.branch);
    }
    contexts::release(daemon, tree);
    daemon.workspaces.change(|list| {
        if let Some(held) = list.iter_mut().find(|w| w.home == home) {
            held.trees.retain(|t| t.path != *tree);
        }
    });
    daemon.relayout(home);
    workspaces::changed(daemon);
}

/// Runs git in `dir`, answering its exit code and output, both streams.
async fn git_status(dir: &Path, args: &[&str]) -> Result<(i32, String, String), RpcError> {
    let output = snapshot::command(dir)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .map_err(|error| RpcError::new(format!("cannot run git: {error}")))?;
    Ok((
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).trim().to_owned(),
    ))
}

/// `dev/session/land`: brings the commits of the branch of the isolated
/// session `conversation` into the branch of its origin tree, which must have
/// it checked out, keeping its history linear, never with a merge commit: a
/// fast-forward when that branch has not moved, else the session's commits
/// replayed onto it as `git rebase` replays them (patches it has already and
/// commits left empty dropped, merges flattened, authors, dates and messages
/// kept, signed as the user's config says), then a fast-forward. With
/// `squash`, the session's work lands as one commit by the user instead.
///
/// It is all computed in the object store before anything moves: a conflict
/// refuses it with nothing moved, as do signing that would need a prompt,
/// uncommitted changes in the origin touching a file the landing changes, a
/// turn of another session sharing the origin, a turn of this session when
/// its branch is to move, and uncommitted changes in its worktree. Never
/// forced. Once landed, the session's branch points at what landed, its
/// worktree following it, so the session goes on on top of it.
///
/// With `dry_run`, nothing changes and no confirmation is needed: it answers
/// `{dry_run, how, branch, into, tree, commits, conflicts}` or refuses as
/// landing would.
///
/// The landed changes wait for review in the origin as they did in the
/// worktree: by whom its chain says, approved where they were approved there
/// (see [`changes::landed`]); the answer's `review` lists the files so.
pub async fn land(
    daemon: &Daemon,
    root: &Arc<Root>,
    conversation: &Arc<Conversation>,
    land: &Land,
) -> Result<Value, RpcError> {
    let dry_run = land.dry_run;
    let message = match &land.message {
        Some(_) if !land.squash => {
            return Err(RpcError::invalid_params("message goes with squash: true"));
        }
        Some(message) if message.trim().is_empty() => {
            return Err(RpcError::invalid_params("message is empty"));
        }
        message => message.as_deref().map(|m| format!("{}\n", m.trim_end())),
    };
    let (isolated, name, id, agent, busy) = {
        let state = conversation.state();
        let isolated = state.saved.isolated.clone().ok_or_else(|| {
            RpcError::new(format!(
                "the session {} is not isolated: its edits are in its workspace's trees already",
                state.name
            ))
        })?;
        let agent = state.saved.agent.clone();
        (
            isolated,
            state.name.clone(),
            state.id.clone(),
            agent,
            state.busy(),
        )
    };
    let origin = &isolated.from.tree;
    let Some(into) = isolated.from.branch.clone() else {
        return Err(RpcError::new(format!(
            "{} was on no branch when {} was made from it: push {} and open a PR instead",
            origin.display(),
            isolated.branch,
            isolated.branch
        )));
    };
    if !land.confirm && !dry_run {
        return Err(RpcError::new(format!(
            "landing moves {into} in {}, a branch the user works on: ask the user, then send confirm: true",
            origin.display()
        )));
    }
    if current(origin).await.as_deref() != Some(into.as_str()) {
        return Err(RpcError::new(format!(
            "{} no longer has {into} checked out: check it out there and land again, or push {} and open a PR",
            origin.display(),
            isolated.branch
        )));
    }
    for other in root.conversations() {
        let state = other.state();
        if state.id != id && state.busy() && state.saved.isolated.is_none() {
            return Err(RpcError::new(format!(
                "a turn of the session {} runs in {}: land once it is done",
                state.name,
                origin.display()
            )));
        }
    }
    if isolated.tree.is_dir() {
        let status = contexts::status(&isolated.tree)
            .await
            .map_err(|error| failed("cannot land", &error))?;
        if status.dirty {
            return Err(RpcError::new(format!(
                "the worktree {} has uncommitted changes, which landing would leave behind: commit them on {} first (ask its agent), then land",
                isolated.tree.display(),
                isolated.branch
            )));
        }
    }
    let repo = Repo::open(origin)
        .await
        .map_err(|error| failed("cannot land", &error))?;
    for state in ["MERGE_HEAD", "REBASE_HEAD", "CHERRY_PICK_HEAD"] {
        if git_status(origin, &["rev-parse", "-q", "--verify", state])
            .await?
            .0
            == 0
        {
            return Err(RpcError::new(format!(
                "{} is in the middle of a merge, rebase or cherry-pick: finish it first",
                origin.display()
            )));
        }
    }
    let old = rev(&repo, &format!("refs/heads/{into}^{{commit}}")).await?;
    let tip = rev(&repo, &format!("refs/heads/{}^{{commit}}", isolated.branch)).await?;
    let ancestor = |a: &str, b: &str| {
        let (a, b) = (a.to_owned(), b.to_owned());
        async move {
            git_status(origin, &["merge-base", "--is-ancestor", &a, &b])
                .await
                .map(|(code, _, _)| code == 0)
        }
    };
    let nothing = || {
        RpcError::new(format!(
            "nothing to land: {into} has every change of {} already",
            isolated.branch
        ))
    };
    if ancestor(&tip, &old).await? {
        return Err(nothing());
    }
    let commits = repo
        .git(&["rev-list", "--count", &tip, "--not", &old], &[])
        .await
        .map_err(|error| failed("cannot land", &error))?
        .trim()
        .parse::<u64>()
        .unwrap_or_default();
    let how = if land.squash {
        "squash"
    } else if ancestor(&old, &tip).await? {
        "fast-forward"
    } else {
        "rebase"
    };
    if busy && how != "fast-forward" {
        return Err(RpcError::new(format!(
            "a turn of the session {name} runs in its worktree {}, which landing moves to what lands: land once it is done",
            isolated.tree.display()
        )));
    }
    let replay = match how {
        "fast-forward" => Replay::Clean(Vec::new()),
        "squash" => squashed(origin, &repo, &old, &tip).await?,
        _ => rebased(origin, &repo, &old, &tip).await?,
    };
    let answer = |how: &str, conflicts: &[String]| {
        json!({
            "dry_run": true,
            "how": how,
            "branch": isolated.branch,
            "into": into,
            "tree": origin,
            "commits": commits,
            "conflicts": conflicts,
        })
    };
    let trees = match replay {
        Replay::Conflict(files) if dry_run => return Ok(answer(how, &files)),
        Replay::Conflict(files) => {
            return Err(RpcError::new(format!(
                "landing {branch} into {into} conflicts in {files}, so nothing moved: rebase {branch} by hand in the session's worktree (`git -C {tree} rebase {into}`, or ask its agent), then land again; or push {branch} and open a PR",
                branch = isolated.branch,
                files = files.join(", "),
                tree = shell_word(&isolated.tree.to_string_lossy()),
            )));
        }
        Replay::Clean(trees) => trees,
    };
    if how != "fast-forward" && trees.is_empty() {
        return Err(nothing());
    }
    let landed_tree = match trees.last() {
        Some((tree, _)) => tree.clone(),
        None => format!("{tip}^{{tree}}"),
    };
    let sign = how != "fast-forward" && signing(origin).await?;
    if dry_run {
        let (code, _, err) =
            git_status(origin, &["read-tree", "-m", "-u", "-n", &old, &landed_tree]).await?;
        if code != 0 {
            return Err(dirty_origin(origin, &err));
        }
        return Ok(answer(how, &[]));
    }
    let result = if how == "fast-forward" {
        tip.clone()
    } else {
        let message = match message {
            Some(message) => message,
            None => squash_message(&repo, &old, &tip, &isolated.branch).await?,
        };
        write(&repo, &old, &trees, sign, &message).await?
    };
    // What both trees hold now is recorded before the landing changes the origin.
    let worktree = match Repo::open(&isolated.tree).await {
        Ok(worktree) => {
            let running = root.running_for(&isolated.tree);
            changes::catch_up(&isolated.tree, &worktree, &running).await;
            Some(worktree)
        }
        Err(_) => None,
    };
    let before = changes::turn_started(origin, &repo, None, &root.running_for(origin)).await;
    let (code, _, err) = git_status(origin, &["read-tree", "-m", "-u", &old, &result]).await?;
    if code != 0 {
        return Err(dirty_origin(origin, &err));
    }
    let reason = format!("dev: land {}", isolated.branch);
    let head = format!("refs/heads/{into}");
    if let Err(error) = repo
        .git(&["update-ref", "-m", &reason, &head, &result, &old], &[])
        .await
    {
        // The branch moved meanwhile: the work tree goes back to it.
        let _ = git_status(origin, &["read-tree", "-m", "-u", &result, &old]).await;
        return Err(failed("cannot land", &error));
    }
    // A session that never ran an agent holds the user's commits alone.
    let trailers = match &agent {
        Some(agent) if name != MAIN_SESSION => {
            format!("Dev-Author: agent\nDev-Agent: {agent}\nDev-Session: {name}")
        }
        Some(agent) => format!("Dev-Author: agent\nDev-Agent: {agent}"),
        None => "Dev-Author: user".to_owned(),
    };
    let landing = changes::Landing {
        from: worktree.as_ref(),
        branch: &isolated.branch,
        trailers,
    };
    let review = match before {
        Some(before) => changes::landed(&daemon.tree(origin), &repo, &before, landing)
            .await
            .inspect_err(|error| {
                tracing::warn!("cannot carry the landing's review over: {error:#}")
            })
            .ok(),
        None => None,
    };
    if review.is_none() {
        changes::turn_ended(&daemon.tree(origin), &repo, &root.running_for(origin)).await;
    }
    let branch_commit = if result == tip {
        tip.clone()
    } else {
        let moved = Moved {
            from: &tip,
            to: &result,
            onto: &old,
            into: &into,
        };
        follow(daemon, root, &isolated, worktree.as_ref(), moved).await
    };
    let text = format!(
        "landed {} into {into} of {} ({how}, {})",
        isolated.branch,
        origin.display(),
        short(&result)
    );
    tracing::info!(root = %root.path.display(), session = name, "{text}");
    let landed = json!({
        "branch": isolated.branch,
        "into": into,
        "tree": origin,
        "how": how,
        "commit": result,
        "branch_commit": branch_commit,
    });
    conversation.push(json!({ "kind": "note", "text": text, "landed": landed }));
    let mut event = landed.clone();
    event["kind"] = "landed".into();
    event["session"] = name.into();
    event["id"] = id.into();
    root.tell_sessions(Some(event));
    workspaces::changed(daemon);
    let mut result = landed;
    result["landed"] = true.into();
    result["commits"] = commits.into();
    result["review"] = review.unwrap_or(Value::Null);
    Ok(result)
}

fn dirty_origin(origin: &Path, err: &str) -> RpcError {
    RpcError::new(format!(
        "uncommitted changes in {} touch files the landing changes ({err}): commit or stash them, then land again",
        origin.display()
    ))
}

/// `word` quoted for a POSIX shell when it needs to be.
fn shell_word(word: &str) -> String {
    let plain = word
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "/._-+:@%=,".contains(c));
    if plain && !word.is_empty() {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

async fn rev(repo: &Repo, name: &str) -> Result<String, RpcError> {
    repo.git(&["rev-parse", "--verify", "-q", name], &[])
        .await
        .map(|oid| oid.trim().to_owned())
        .map_err(|_| RpcError::new(format!("{name} does not resolve")))
}

/// What the session's commits become on top of the origin's branch, as trees
/// alone: nothing is written yet.
enum Replay {
    /// The trees to commit in order, each with the commit it replays; none
    /// for a squash.
    Clean(Vec<(String, Option<String>)>),
    /// The files in conflict.
    Conflict(Vec<String>),
}

/// `theirs` merged into `ours` from `base` (tree-ishes) by `git merge-tree`:
/// the tree, or the files in conflict.
async fn merge(
    dir: &Path,
    base: &str,
    ours: &str,
    theirs: &str,
) -> Result<Result<String, Vec<String>>, RpcError> {
    let merge_base = format!("--merge-base={base}");
    let args = [
        "merge-tree",
        "--write-tree",
        "--name-only",
        "--no-messages",
        &merge_base,
        ours,
        theirs,
    ];
    let (code, out, err) = git_status(dir, &args).await?;
    let mut lines = out.lines();
    let tree = lines.next().unwrap_or_default().to_owned();
    match code {
        0 => Ok(Ok(tree)),
        // A conflict still writes a tree. Without one git refused the merge:
        // before 2.45 it takes commits alone, not trees.
        1 if tree.is_empty() => Err(RpcError::new(format!(
            "git merge-tree failed (landing needs git 2.45 or later): {}",
            err.trim()
        ))),
        1 => Ok(Err(lines
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect())),
        _ => Err(RpcError::new(format!("git merge-tree failed: {err}"))),
    }
}

/// The commits of `tip` that `old` lacks replayed onto `old` as `git rebase`
/// replays them: those whose patch `old` has already, and merges, left out;
/// those the replay leaves empty dropped.
async fn rebased(origin: &Path, repo: &Repo, old: &str, tip: &str) -> Result<Replay, RpcError> {
    let range = format!("{old}...{tip}");
    let args = [
        "rev-list",
        "--reverse",
        "--topo-order",
        "--right-only",
        "--cherry-pick",
        "--no-merges",
        &range,
    ];
    let list = repo
        .git(&args, &[])
        .await
        .map_err(|error| failed("cannot list the commits to land", &error))?;
    let mut onto = rev(repo, &format!("{old}^{{tree}}")).await?;
    let mut trees = Vec::new();
    for commit in list.split_whitespace() {
        let parent = format!("{commit}^");
        let own = rev(repo, &format!("{commit}^{{tree}}")).await?;
        let was = rev(repo, &format!("{parent}^{{tree}}")).await?;
        match merge(origin, &parent, &onto, commit).await? {
            Err(files) => return Ok(Replay::Conflict(files)),
            Ok(tree) if tree == onto && own != was => {}
            Ok(tree) => {
                onto.clone_from(&tree);
                trees.push((tree, Some(commit.to_owned())));
            }
        }
    }
    Ok(Replay::Clean(trees))
}

/// The work of `tip` since it left `old`'s history, on top of `old` as one tree.
async fn squashed(origin: &Path, repo: &Repo, old: &str, tip: &str) -> Result<Replay, RpcError> {
    let base = repo
        .git(&["merge-base", old, tip], &[])
        .await
        .map_err(|error| failed("cannot land", &error))?;
    let old_tree = rev(repo, &format!("{old}^{{tree}}")).await?;
    Ok(match merge(origin, base.trim(), old, tip).await? {
        Err(files) => Replay::Conflict(files),
        Ok(tree) if tree == old_tree => Replay::Clean(Vec::new()),
        Ok(tree) => Replay::Clean(vec![(tree, None)]),
    })
}

/// The message of a squash of the commits of `tip` that `old` lacks: the
/// first one's subject, then every subject.
async fn squash_message(
    repo: &Repo,
    old: &str,
    tip: &str,
    branch: &str,
) -> Result<String, RpcError> {
    let range = format!("{old}..{tip}");
    let log = repo
        .git(
            &["log", "--reverse", "--no-merges", "--format=%s", &range],
            &[],
        )
        .await
        .map_err(|error| failed("cannot land", &error))?;
    let subjects: Vec<&str> = log.lines().filter(|line| !line.is_empty()).collect();
    Ok(match subjects[..] {
        [] => format!("Land {branch}\n"),
        [one] => format!("{one}\n"),
        [first, ..] => {
            let list: Vec<String> = subjects.iter().map(|s| format!("* {s}")).collect();
            format!("{first}\n\n{}\n", list.join("\n"))
        }
    })
}

/// Writes the commits of `trees` on top of `onto`, a replayed one with the
/// author, date and message of the commit it replays, a squash with
/// `message`, by the user's identity; signed with `sign`. Answers the last.
async fn write(
    repo: &Repo,
    onto: &str,
    trees: &[(String, Option<String>)],
    sign: bool,
    message: &str,
) -> Result<String, RpcError> {
    let mut parent = onto.to_owned();
    for (tree, source) in trees {
        let mut args = vec!["commit-tree", tree, "-p", &parent, "-F", "-"];
        if sign {
            args.push("-S");
        }
        let written = match source {
            Some(source) => {
                let raw = repo
                    .git_bytes(&["cat-file", "commit", source])
                    .await
                    .map_err(|error| failed("cannot read a commit to land", &error))?;
                let Some(([name, email, date], message)) = authored(&raw) else {
                    return Err(RpcError::new(format!("cannot read the commit {source}")));
                };
                let env = [
                    ("GIT_AUTHOR_NAME", OsStr::new(&name)),
                    ("GIT_AUTHOR_EMAIL", OsStr::new(&email)),
                    ("GIT_AUTHOR_DATE", OsStr::new(&date)),
                ];
                repo.git_stdin_bytes(&args, message, &env).await
            }
            None => repo.git_stdin_bytes(&args, message.as_bytes(), &[]).await,
        };
        let written =
            written.map_err(|error| failed("cannot write the commits to land", &error))?;
        parent = String::from_utf8_lossy(&written).trim().to_owned();
    }
    Ok(parent)
}

/// The author's name, email and date (`@<seconds> <zone>`) of the raw commit
/// `raw`, and its message.
fn authored(raw: &[u8]) -> Option<([String; 3], &[u8])> {
    let split = raw.windows(2).position(|pair| pair == b"\n\n")?;
    let (headers, message) = (String::from_utf8_lossy(&raw[..split]), &raw[split + 2..]);
    let author = headers
        .lines()
        .find_map(|line| line.strip_prefix("author "))?;
    let (who, date) = author.rsplit_once("> ")?;
    let (name, email) = who.rsplit_once('<')?;
    let fields = [
        name.trim_end().to_owned(),
        email.to_owned(),
        format!("@{date}"),
    ];
    Some((fields, message))
}

async fn config(dir: &Path, args: &[&str]) -> Option<String> {
    let args = [&["config"], args].concat();
    let (code, out, _) = git_status(dir, &args).await.ok()?;
    let value = out.trim();
    (code == 0 && !value.is_empty()).then(|| value.to_owned())
}

/// Whether commits written in `dir` are signed, as `git commit` and `git
/// rebase` sign them there (`commit.gpgsign`). Signing is tried first in a
/// way that never prompts: when it fails, a locked key or a signer that
/// cannot run, the landing is refused rather than left waiting on a prompt.
async fn signing(dir: &Path) -> Result<bool, RpcError> {
    if config(dir, &["--type=bool", "--get", "commit.gpgsign"])
        .await
        .as_deref()
        != Some("true")
    {
        return Ok(false);
    }
    let format = config(dir, &["--get", "gpg.format"])
        .await
        .unwrap_or_else(|| "openpgp".to_owned());
    let mut program = config(dir, &["--get", &format!("gpg.{format}.program")]).await;
    if program.is_none() && format == "openpgp" {
        program = config(dir, &["--get", "gpg.program"]).await;
    }
    let key = config(dir, &["--get", "user.signingkey"]).await;
    let mut literal = None;
    let (program, args) = if format == "ssh" {
        // Without a key git asks `gpg.ssh.defaultKeyCommand`, which may prompt itself.
        let Some(key) = key else {
            return Ok(true);
        };
        let file = match key.strip_prefix("key::") {
            Some(public) => Some(public.to_owned()),
            None => key.starts_with("ssh-").then(|| key.clone()),
        };
        let file = match file {
            Some(public) => {
                let nanos = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |since| since.as_nanos());
                let path = std::env::temp_dir()
                    .join(format!("dev-signing-{}-{nanos}.pub", std::process::id()));
                std::fs::write(&path, public)
                    .map_err(|error| RpcError::new(format!("cannot try signing: {error}")))?;
                literal = Some(path.clone());
                path
            }
            None => match key.strip_prefix("~/") {
                Some(rest) => {
                    PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(rest)
                }
                None => PathBuf::from(&key),
            },
        };
        let args = vec![
            "-Y".into(),
            "sign".into(),
            "-n".into(),
            "git".into(),
            "-f".into(),
            file.to_string_lossy().into_owned(),
        ];
        (program.unwrap_or_else(|| "ssh-keygen".to_owned()), args)
    } else {
        let key = match key {
            Some(key) => key,
            None => {
                let ident = Repo::at(dir)
                    .git(&["var", "GIT_COMMITTER_IDENT"], &[])
                    .await
                    .map_err(|error| failed("cannot try signing", &error))?;
                match ident.rfind('>') {
                    Some(end) => ident[..=end].to_owned(),
                    None => ident.trim().to_owned(),
                }
            }
        };
        let default = if format == "x509" { "gpgsm" } else { "gpg" };
        let args = [
            "--batch",
            "--pinentry-mode",
            "error",
            "--status-fd=2",
            "-bsau",
        ]
        .map(str::to_owned)
        .into_iter()
        .chain([key])
        .collect();
        (program.unwrap_or_else(|| default.to_owned()), args)
    };
    let mut command = tokio::process::Command::new(&program);
    command
        .current_dir(dir)
        .args(&args)
        .env("SSH_ASKPASS_REQUIRE", "never")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let tried = async {
        let mut child = command.spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(b"dev: signing\n").await;
        }
        child.wait_with_output().await
    };
    let tried = tokio::time::timeout(std::time::Duration::from_secs(10), tried).await;
    if let Some(path) = literal {
        let _ = std::fs::remove_file(path);
    }
    let why = match tried {
        Ok(Ok(output)) if output.status.success() => return Ok(true),
        Ok(Ok(output)) => String::from_utf8_lossy(&output.stderr)
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty() && !line.starts_with("[GNUPG:]"))
            .map_or_else(
                || format!("{program} failed ({})", output.status),
                |line| format!("{program}: {}", line.trim()),
            ),
        Ok(Err(error)) => format!("cannot run {program}: {error}"),
        Err(_) => format!("{program} did not answer"),
    };
    Err(RpcError::new(format!(
        "the landed commits are to be signed (commit.gpgsign) and signing does not work without a prompt ({why}): unlock your signing key, then land again"
    )))
}

/// The session's branch moving `from` its tip `to` what landed, rebased or
/// squashed `onto` the origin's commit that was the tip of `into`.
struct Moved<'a> {
    from: &'a str,
    to: &'a str,
    onto: &'a str,
    into: &'a str,
}

/// Moves the session's branch to what landed, its worktree with it, keeping
/// the worktree's review as it was (see [`changes::rebased`]). Answers where
/// the branch is: still at its tip when its worktree cannot follow.
async fn follow(
    daemon: &Daemon,
    root: &Root,
    isolated: &Isolated,
    worktree: Option<&Repo>,
    moved: Moved<'_>,
) -> String {
    let Moved {
        from,
        to,
        onto,
        into,
    } = moved;
    let head = format!("refs/heads/{}", isolated.branch);
    let reason = format!("dev: land {} into {into}", isolated.branch);
    let kept = |error: &dyn std::fmt::Display| {
        tracing::warn!("cannot move {} to what landed: {error:#}", isolated.branch);
        from.to_owned()
    };
    let Some(worktree) = worktree else {
        return match Repo::at(&isolated.from.tree)
            .git(&["update-ref", "-m", &reason, &head, to, from], &[])
            .await
        {
            Ok(_) => to.to_owned(),
            Err(error) => kept(&format!("{error:#}")),
        };
    };
    let tree = &isolated.tree;
    let base = Repo::at(tree).git(&["merge-base", onto, from], &[]).await;
    let before = changes::turn_started(tree, worktree, None, &root.running_for(tree)).await;
    match git_status(tree, &["read-tree", "-m", "-u", from, to]).await {
        Ok((0, _, _)) => {}
        Ok((_, _, err)) => return kept(&err),
        Err(error) => return kept(&error.message),
    }
    if let Err(error) = worktree
        .git(&["update-ref", "-m", &reason, &head, to, from], &[])
        .await
    {
        let _ = git_status(tree, &["read-tree", "-m", "-u", to, from]).await;
        return kept(&format!("{error:#}"));
    }
    if let (Some(before), Ok(base)) = (before, base) {
        let rebased = changes::Rebased {
            before: &before,
            base: base.trim(),
            onto,
            into,
        };
        if let Err(error) = changes::rebased(&daemon.tree(tree), worktree, rebased).await {
            tracing::warn!(
                "cannot keep the review of {} as it was: {error:#}",
                tree.display()
            );
        }
    }
    to.to_owned()
}

/// Whether the session `session` may be isolated: `main` never is.
pub fn isolable(session: &str) -> Result<(), RpcError> {
    if session == MAIN_SESSION {
        return Err(RpcError::new(
            "the main session is not isolated: it works in the workspace's trees, where the isolated sessions land; fork a session to isolate instead",
        ));
    }
    Ok(())
}

/// The trees a deleted workspace's isolated sessions own, to remove with it.
pub fn owned(workspace: &Workspace) -> Vec<Isolated> {
    workspace
        .trees
        .iter()
        .filter_map(|tree| {
            let session = tree.session.as_ref()?;
            let branch = tree.stack.first()?.branch.clone();
            let isolated = Isolated {
                tree: tree.path.clone(),
                branch,
                from: Origin {
                    tree: session.from.clone(),
                    branch: session.base.clone(),
                    commit: String::new(),
                },
            };
            Some(isolated)
        })
        .collect()
}

//! Isolated sessions: a session that works in a git worktree of its own, on a
//! branch `dev/<session>` made from a tree of its workspace (its origin), so
//! that its edits never mix with those of the sessions sharing that tree.
//!
//! The worktree is a tree of the workspace like any other (its own review of
//! the agents' changes, its stack, its PR), marked as the session's: the
//! other sessions' turns record nothing there. It goes where the workspace's
//! trees dev makes go, a workspace without a name being adopted as one first.
//! Its work comes back to the origin by [`land`], or as its own PR.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use dev_socket::MAIN_SESSION;
use serde_json::{Value, json};

use crate::changes;
use crate::contexts;
use crate::conversation::Conversation;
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
/// it checked out: a fast-forward, else a merge commit when the merge is
/// clean. The origin's uncommitted changes stay, unless they touch a file the
/// landing changes: it is then refused, and so it is on a conflict, while a
/// turn of another session that shares the origin runs, and with
/// uncommitted changes in the session's worktree. Never forced.
///
/// With `dry_run`, nothing changes and no confirmation is needed: it answers
/// `{dry_run, how, branch, into, tree, commits}` or refuses as landing would.
///
/// The landed changes wait for review in the origin as they did in the
/// worktree: by whom its chain says, approved where they were approved there
/// (see [`changes::landed`]); the answer's `review` lists the files so.
pub async fn land(
    daemon: &Daemon,
    root: &Arc<Root>,
    conversation: &Arc<Conversation>,
    confirm: bool,
    dry_run: bool,
) -> Result<Value, RpcError> {
    let (isolated, name, id, agent) = {
        let state = conversation.state();
        let isolated = state.saved.isolated.clone().ok_or_else(|| {
            RpcError::new(format!(
                "the session {} is not isolated: its edits are in its workspace's trees already",
                state.name
            ))
        })?;
        let agent = state.saved.agent.clone();
        (isolated, state.name.clone(), state.id.clone(), agent)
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
    if !confirm && !dry_run {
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
    let rev = |name: String| {
        let repo = &repo;
        async move {
            repo.git(
                &["rev-parse", "--verify", "-q", &format!("{name}^{{commit}}")],
                &[],
            )
            .await
            .map(|oid| oid.trim().to_owned())
            .map_err(|_| RpcError::new(format!("{name} does not resolve to a commit")))
        }
    };
    let old = rev(format!("refs/heads/{into}")).await?;
    let tip = rev(format!("refs/heads/{}", isolated.branch)).await?;
    let ancestor = |a: &str, b: &str| {
        let (a, b) = (a.to_owned(), b.to_owned());
        async move {
            git_status(origin, &["merge-base", "--is-ancestor", &a, &b])
                .await
                .map(|(code, _, _)| code == 0)
        }
    };
    if ancestor(&tip, &old).await? {
        return Err(RpcError::new(format!(
            "nothing to land: {into} has every commit of {} already",
            isolated.branch
        )));
    }
    let commits = repo
        .git(&["rev-list", "--count", &tip, "--not", &old], &[])
        .await
        .map_err(|error| failed("cannot land", &error))?
        .trim()
        .parse::<u64>()
        .unwrap_or_default();
    let (result, how) = if ancestor(&old, &tip).await? {
        (tip.clone(), "fast-forward")
    } else {
        let (code, out, err) = git_status(
            origin,
            &[
                "merge-tree",
                "--write-tree",
                "--name-only",
                "--no-messages",
                &old,
                &tip,
            ],
        )
        .await?;
        match code {
            0 => {
                let tree = out.lines().next().unwrap_or_default().to_owned();
                if dry_run {
                    return dry(
                        origin,
                        &old,
                        &tree,
                        "merge",
                        &isolated.branch,
                        &into,
                        commits,
                    )
                    .await;
                }
                let message = format!("Merge branch '{}' into {into}", isolated.branch);
                let commit = repo
                    .git(
                        &["commit-tree", &tree, "-p", &old, "-p", &tip, "-m", &message],
                        &[],
                    )
                    .await
                    .map_err(|error| failed("cannot make the merge commit", &error))?;
                (commit.trim().to_owned(), "merge")
            }
            1 => {
                let files: Vec<&str> = out.lines().skip(1).filter(|l| !l.is_empty()).collect();
                return Err(RpcError::new(format!(
                    "landing {} into {into} conflicts in {}: rebase {} on {into} in the session's worktree (ask its agent), then land again; or push it and open a PR",
                    isolated.branch,
                    files.join(", "),
                    isolated.branch
                )));
            }
            _ => return Err(RpcError::new(format!("git merge-tree failed: {err}"))),
        }
    };
    if dry_run {
        return dry(origin, &old, &result, how, &isolated.branch, &into, commits).await;
    }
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
        return Err(RpcError::new(format!(
            "uncommitted changes in {} touch files the landing changes ({err}): commit or stash them, then land again",
            origin.display()
        )));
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

/// The answer of a dry run that would make the origin's work tree go from
/// `old` to `result`, or the refusal a landing would meet there.
async fn dry(
    origin: &Path,
    old: &str,
    result: &str,
    how: &str,
    branch: &str,
    into: &str,
    commits: u64,
) -> Result<Value, RpcError> {
    let (code, _, err) = git_status(origin, &["read-tree", "-m", "-u", "-n", old, result]).await?;
    if code != 0 {
        return Err(RpcError::new(format!(
            "uncommitted changes in {} touch files the landing changes ({err}): commit or stash them, then land again",
            origin.display()
        )));
    }
    Ok(json!({
        "dry_run": true,
        "how": how,
        "branch": branch,
        "into": into,
        "tree": origin,
        "commits": commits,
    }))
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

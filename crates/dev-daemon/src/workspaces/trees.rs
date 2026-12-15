//! A named workspace's trees, added and removed by the user, and the review
//! checkouts of PRs.
//!
//! A PR added to a workspace joins the stack of a tree of its repository it
//! belongs to: one that has its head branch, or its base branch (other than the
//! default branch), or a branch based on its head; else one whose checked-out
//! branch (other than the default branch) is its ancestor or descendant. The
//! tree's checkout is never moved: agents may be working there. Any other PR,
//! or branch, gets a tree of its own in the workspace's directory.

use std::path::{Path, PathBuf};

use base64::prelude::{BASE64_STANDARD, Engine as _};
use serde::Deserialize;
use serde_json::{Value, json};

use super::bases;
use super::link::{self, current, tree_meta};
use super::{Link, TreeMeta, Workspace};
use crate::contexts::{self, Context, PullRequest, Target, Wanted, same_repo};
use crate::snapshot::Repo;
use crate::state::{Daemon, Outbox};
use crate::store;
use crate::wire::RpcError;

/// What `dev/workspace/addTree` adds: a PR, or a branch of a repository.
pub type Add = Target;

/// `dev/workspace/addTree` to the named workspace at `home`: its tree for the
/// PR or branch, made unless it exists. Answers `{workspace, tree, attached}`,
/// `attached` when it joined a tree the workspace had. A new branch that
/// starts at a commit of another host is based on `from` there.
pub async fn add(
    daemon: &Daemon,
    outbox: &Outbox,
    home: &Path,
    add: Add,
    from: Option<bases::Base>,
) -> Result<Value, RpcError> {
    let workspace = daemon
        .workspaces
        .by_home(home)
        .ok_or_else(|| RpcError::new(format!("{} is no named workspace", home.display())))?;
    let (tree, attached) = match add.wanted()? {
        Wanted::Pr { repo, number } => add_pr(daemon, outbox, &workspace, &repo, number).await?,
        Wanted::Branch {
            repo,
            branch,
            base,
            start,
        } => {
            let base = base.as_deref();
            let added = add_branch(
                daemon,
                outbox,
                &workspace,
                &repo,
                &branch,
                base,
                start.as_ref(),
            )
            .await?;
            // Its PR, when it has one: nobody may be there to ask the list.
            if !added.1 {
                contexts::poll::learn(daemon).await;
                if let (Some(from), Some(start)) = (from, &start) {
                    bases::record(daemon, &added.0, from.origin(&start.commit))?;
                }
            }
            added
        }
    };
    daemon.relayout(home);
    super::changed(daemon);
    Ok(json!({ "workspace": home, "tree": tree, "attached": attached }))
}

#[derive(Deserialize)]
pub struct Head {
    /// A git working tree of this host.
    path: PathBuf,
    /// Also answer the bundle of what GitHub is not known to have.
    #[serde(default)]
    bundle: bool,
    /// The branch of its repository to tell of, in place of what is checked out.
    branch: Option<String>,
    /// A commit a tree of another host has of it: also answer how far the
    /// head went from it, and the bundle leaves out what leads to it.
    since: Option<String>,
}

/// The most a bundle sent to another host may weigh.
const BUNDLE_LIMIT: usize = 64 << 20;

/// `dev/tree/head`: what the tree at `path` has checked out, or the `branch`
/// asked of its repository, for a tree of another host to start from it or
/// follow it: `{repo?, branch?, head, ahead}`, `ahead` the commits of `head`
/// that no remote-tracking ref has, as far as this host knows. With `bundle`,
/// those commits as a git bundle in base64 when there are any, under the name
/// `HEAD`, or `refs/heads/<branch>` for a branch asked. With `since`, also
/// `behind`, the commits of `head` that `since` does not have, and `rewritten`
/// when `since` does not lead to `head`. `{gone: true}` for a branch asked
/// that is not there.
pub async fn head(head: Head) -> Result<Value, RpcError> {
    let failed = |error: anyhow::Error| RpcError::new(format!("{error:#}"));
    let repo = Repo::open(&head.path).await.map_err(failed)?;
    let name = match &head.branch {
        Some(branch) => format!("refs/heads/{branch}"),
        None => "HEAD".to_owned(),
    };
    let commit = match repo.git(&["rev-parse", "--verify", "-q", &name], &[]).await {
        Ok(commit) => commit.trim().to_owned(),
        Err(_) if head.branch.is_some() => return Ok(json!({ "gone": true })),
        Err(error) => return Err(failed(error)),
    };
    let branch = match head.branch {
        Some(branch) => branch,
        None => repo
            .git(&["branch", "--show-current"], &[])
            .await
            .map_err(failed)?
            .trim()
            .to_owned(),
    };
    let count = async |args: &[&str]| -> Option<u64> {
        let mut counted = vec!["rev-list", "--count"];
        counted.extend(args);
        repo.git(&counted, &[]).await.ok()?.trim().parse().ok()
    };
    let ahead = count(&[&name, "--not", "--remotes"]).await.unwrap_or(0);
    let mut told = json!({
        "head": commit,
        "ahead": ahead,
        "repo": tree_meta(&head.path, false).await.repo,
    });
    if !branch.is_empty() {
        told["branch"] = branch.into();
    }
    // A commit this host does not have leads nowhere here.
    let since = match &head.since {
        Some(since) => {
            let known = format!("{since}^{{commit}}");
            let has = repo.git(&["cat-file", "-e", &known], &[]).await.is_ok();
            let leads = has
                && repo
                    .git(&["merge-base", "--is-ancestor", since, &commit], &[])
                    .await
                    .is_ok();
            told["rewritten"] = (!leads).into();
            if has {
                told["behind"] = count(&[&commit, "--not", since]).await.into();
            }
            has.then_some(since.as_str())
        }
        None => None,
    };
    let sent = match since {
        Some(since) => count(&[&name, "--not", "--remotes", since])
            .await
            .unwrap_or(0),
        None => ahead,
    };
    if head.bundle && sent > 0 {
        let mut args = vec!["bundle", "create", "-q", "-", &name, "--not", "--remotes"];
        args.extend(since);
        let bundle = repo.git_bytes(&args).await.map_err(failed)?;
        if bundle.len() > BUNDLE_LIMIT {
            return Err(RpcError::new(format!(
                "the {sent} commits GitHub does not have weigh {} MB: push the branch instead",
                bundle.len() >> 20
            )));
        }
        told["bundle"] = BASE64_STANDARD.encode(bundle).into();
    }
    Ok(told)
}

/// `dev/workspace/addTree {workspace, path}`: links the existing git working
/// tree at `path` to the named workspace at `home` where it is, nothing moved
/// or copied; removing it later only unlinks it. Refused for a folder that is
/// no working tree's top, a tree or folder of another workspace, a folder
/// inside a tree or holding one, and a folder with a conversation of its own.
/// Answers as [`add`] does.
pub async fn link_path(daemon: &Daemon, home: &Path, path: &str) -> Result<Value, RpcError> {
    let workspace = daemon
        .workspaces
        .by_home(home)
        .ok_or_else(|| RpcError::new(format!("{} is no named workspace", home.display())))?;
    let given = Path::new(path);
    if !given.is_absolute() || !given.is_dir() {
        return Err(RpcError::invalid_params(format!(
            "{path} is not an absolute path to a folder"
        )));
    }
    let path = store::resolve(given);
    if workspace.tree(&path).is_some() {
        return Ok(json!({ "workspace": home, "tree": path, "attached": true }));
    }
    let top = Repo::at(&path)
        .git(&["rev-parse", "--show-toplevel"], &[])
        .await
        .ok()
        .map(|top| store::resolve(Path::new(top.trim())));
    if top.as_ref() != Some(&path) {
        return Err(RpcError::new(match top {
            Some(top) => format!(
                "{} is inside the git working tree {}: add that one",
                path.display(),
                top.display()
            ),
            None => format!("{} is not a git working tree", path.display()),
        }));
    }
    for other in daemon.workspaces.all() {
        let owns = other.tree(&path).is_some()
            || other.home == path
            || ((other.made || other.children) && path.starts_with(&other.home));
        if owns && other.home != workspace.home {
            return Err(RpcError::new(format!(
                "{} belongs to the workspace {} already",
                path.display(),
                other.name
            )));
        }
        for tree in &other.trees {
            let why = if path.starts_with(&tree.path) {
                "is inside"
            } else if tree.path.starts_with(&path) {
                "holds"
            } else {
                continue;
            };
            return Err(RpcError::new(format!(
                "{} {why} the tree {} of the workspace {}",
                path.display(),
                tree.path.display(),
                other.name
            )));
        }
    }
    if store::has_conversation(daemon.sessions_dir(), &path) {
        return Err(RpcError::new(format!(
            "{} has a conversation of its own: open it as its own workspace, or delete that first",
            path.display()
        )));
    }
    let mut meta = tree_meta(&path, false).await;
    meta.linked = true;
    daemon.workspaces.change(|list| {
        if let Some(held) = list.iter_mut().find(|w| w.home == workspace.home)
            && held.tree(&path).is_none()
        {
            held.trees.push(meta);
        }
    });
    tracing::info!(
        "linked {} to the workspace {}",
        path.display(),
        workspace.name
    );
    daemon.relayout(home);
    super::changed(daemon);
    Ok(json!({ "workspace": home, "tree": path, "attached": false }))
}

fn of_repo<'a>(
    workspace: &'a Workspace,
    repo: &'a str,
) -> impl Iterator<Item = &'a super::TreeMeta> {
    workspace
        .trees
        .iter()
        .filter(move |tree| tree.repo.as_deref().is_some_and(|r| same_repo(r, repo)))
}

async fn add_pr(
    daemon: &Daemon,
    outbox: &Outbox,
    workspace: &Workspace,
    repo: &str,
    number: u64,
) -> Result<(PathBuf, bool), RpcError> {
    if let Some(tree) =
        of_repo(workspace, repo).find(|tree| tree.stack.iter().any(|l| l.pr == Some(number)))
    {
        return Ok((tree.path.clone(), true));
    }
    let pr = contexts::view(daemon, repo, number).await?;
    if let Some((path, index)) = stack_of(workspace, repo, &pr).await {
        let link = Link {
            branch: pr.head_ref_name.clone(),
            base: Some(pr.base_ref_name.clone()),
            pr: Some(number),
            state: pr.state.clone(),
            draft: pr.is_draft,
            auto: false,
        };
        daemon.workspaces.change(|list| {
            let tree = list
                .iter_mut()
                .find(|w| w.home == workspace.home)
                .and_then(|w| w.tree_mut(&path));
            if let Some(tree) = tree {
                match tree.stack.iter_mut().find(|l| l.branch == link.branch) {
                    Some(held) => *held = link,
                    None => tree.stack.insert(index.min(tree.stack.len()), link),
                }
            }
        });
        tracing::info!("{repo}#{number} joins the stack of {}", path.display());
        return Ok((path, true));
    }
    let at = workspace.free_tree_path(repo);
    let context = contexts::open_pr(daemon, outbox, repo, number, Some(&at), Some(pr)).await?;
    let path = taken(daemon, workspace, &context, &at)?;
    push(daemon, workspace, &path).await;
    Ok((path, false))
}

async fn add_branch(
    daemon: &Daemon,
    outbox: &Outbox,
    workspace: &Workspace,
    repo: &str,
    branch: &str,
    base: Option<&str>,
    start: Option<&contexts::Start>,
) -> Result<(PathBuf, bool), RpcError> {
    if let Some(tree) =
        of_repo(workspace, repo).find(|tree| tree.stack.iter().any(|l| l.branch == branch))
    {
        return Ok((tree.path.clone(), true));
    }
    let at = workspace.free_tree_path(repo);
    let context =
        contexts::open_branch(daemon, outbox, repo, branch, base, start, Some(&at)).await?;
    let path = taken(daemon, workspace, &context, &at)?;
    push(daemon, workspace, &path).await;
    Ok((path, false))
}

/// The tree `context` makes for `workspace`, which was asked for at `at`: a
/// context that existed elsewhere joins the workspace where it is, unless it is
/// another workspace's or has a conversation of its own.
fn taken(
    daemon: &Daemon,
    workspace: &Workspace,
    context: &Context,
    at: &Path,
) -> Result<PathBuf, RpcError> {
    if context.path == at {
        return Ok(context.path.clone());
    }
    let home = daemon.home(&context.path);
    if home != context.path {
        if home == workspace.home {
            return Ok(context.path.clone());
        }
        return Err(RpcError::new(format!(
            "it is checked out at {}, a tree of the workspace at {} already",
            context.path.display(),
            home.display()
        )));
    }
    if store::has_conversation(daemon.sessions_dir(), &context.path) {
        return Err(RpcError::new(format!(
            "it is checked out at {}, a context with a conversation of its own: open that one, or remove it first",
            context.path.display()
        )));
    }
    Ok(context.path.clone())
}

async fn push(daemon: &Daemon, workspace: &Workspace, path: &Path) {
    let meta = tree_meta(path, false).await;
    daemon.workspaces.change(|list| {
        if let Some(held) = list.iter_mut().find(|w| w.home == workspace.home)
            && held.tree(path).is_none()
        {
            held.trees.push(meta);
        }
    });
}

/// The default branch of the repository of the tree at `path`.
async fn default_branch(path: &Path) -> Option<String> {
    link::default_branch(path, link::remote(path).await.name.as_deref()).await
}

/// The tree of `workspace` whose stack PR `pr` of `repo` belongs to, with the
/// place it takes there. See the module's docs.
async fn stack_of(workspace: &Workspace, repo: &str, pr: &PullRequest) -> Option<(PathBuf, usize)> {
    if pr.is_cross_repository {
        return None;
    }
    let (head, base) = (&pr.head_ref_name, &pr.base_ref_name);
    for tree in of_repo(workspace, repo) {
        let stack = &tree.stack;
        if let Some(index) = stack.iter().position(|l| &l.branch == head) {
            return Some((tree.path.clone(), index));
        }
        let default = default_branch(&tree.path).await;
        if Some(base) != default.as_ref()
            && let Some(index) = stack.iter().position(|l| &l.branch == base)
        {
            return Some((tree.path.clone(), index + 1));
        }
        if let Some(index) = stack.iter().position(|l| l.base.as_ref() == Some(head)) {
            return Some((tree.path.clone(), index));
        }
    }
    for tree in of_repo(workspace, repo).filter(|tree| tree.path.is_dir()) {
        let Some(checked_out) = current(&tree.path).await else {
            continue;
        };
        if Some(&checked_out) == default_branch(&tree.path).await.as_ref() {
            continue;
        }
        let git = Repo::at(&tree.path);
        let theirs = format!("refs/remotes/origin/{head}");
        let spec = format!("+refs/heads/{head}:{theirs}");
        let fetched = git
            .git(
                &[
                    "fetch",
                    "-q",
                    "--no-tags",
                    "--no-write-fetch-head",
                    "origin",
                    &spec,
                ],
                &[],
            )
            .await;
        if fetched.is_err() {
            continue;
        }
        let ancestor = |a: String, b: String| {
            let git = &git;
            async move {
                git.git(&["merge-base", "--is-ancestor", &a, &b], &[])
                    .await
                    .is_ok()
            }
        };
        let at = tree
            .stack
            .iter()
            .position(|l| l.branch == checked_out)
            .unwrap_or(tree.stack.len());
        if ancestor(theirs.clone(), "HEAD".to_owned()).await {
            return Some((tree.path.clone(), at));
        }
        if ancestor("HEAD".to_owned(), theirs).await {
            return Some((tree.path.clone(), tree.stack.len()));
        }
    }
    None
}

#[derive(Deserialize)]
pub struct Remove {
    path: PathBuf,
    #[serde(default)]
    force: bool,
}

/// `dev/workspace/removeTree`: removes the tree at `path` from its named
/// workspace, and from disk when dev made it (see [`deletes`]): anything else
/// is only unlinked. Deleting refuses to lose uncommitted or unpushed work, a
/// running turn or an unsubmitted review unless `force`; the commits of a PR
/// GitHub merged as they are here are no unpushed work.
pub async fn remove(daemon: &Daemon, remove: Remove) -> Result<Value, RpcError> {
    let path = store::resolve(&remove.path);
    let workspace = daemon
        .workspaces
        .all()
        .into_iter()
        .find(|w| w.tree(&path).is_some())
        .ok_or_else(|| {
            RpcError::new(format!(
                "{} is no tree of a named workspace (a context goes with dev/context/remove)",
                path.display()
            ))
        })?;
    if path == workspace.home {
        return Err(RpcError::new(
            "the home of a workspace is no tree to remove: delete the workspace instead",
        ));
    }
    if let Some(session) = workspace.tree(&path).and_then(|t| t.session.as_ref()) {
        let name = daemon
            .loaded(&workspace.home)
            .and_then(|root| root.name_of(&session.id))
            .unwrap_or_else(|| session.id.clone());
        return Err(RpcError::new(format!(
            "the tree at {} is the worktree of the session {name}: delete that session (dev/session/delete) to remove it",
            path.display()
        )));
    }
    let deleted = workspace
        .tree(&path)
        .is_some_and(|tree| deletes(daemon, tree));
    if deleted {
        if !remove.force
            && let Some(why) = unsafe_to_remove(daemon, &path).await
        {
            return Err(RpcError::new(format!(
                "the tree at {} is kept: {why}; remove it with force to lose that",
                path.display()
            )));
        }
        drop_tree(daemon, &path, true).await?;
    } else {
        tracing::info!("unlinked {} from {}", path.display(), workspace.name);
    }
    daemon.workspaces.change(|list| {
        if let Some(held) = list.iter_mut().find(|w| w.home == workspace.home) {
            held.trees.retain(|tree| tree.path != path);
        }
    });
    daemon.relayout(&workspace.home);
    super::changed(daemon);
    Ok(json!({}))
}

/// Whether the branch checked out in the tree at `path` is that of a PR GitHub
/// merged and that has every commit of the tree, as it is or by its patch:
/// nothing is lost with the tree, whatever became of the branch there.
async fn merged_as_is(daemon: &Daemon, path: &Path, status: &contexts::Status) -> bool {
    let (Some(branch), Some(head)) = (&status.branch, &status.head) else {
        return false;
    };
    let tree = daemon
        .workspaces
        .all()
        .iter()
        .find_map(|w| w.tree(path).cloned());
    let context = contexts::of(path).filter(|c| c.path == path);
    let linked = tree.as_ref().and_then(|tree| {
        let link = tree.stack.iter().find(|link| &link.branch == branch)?;
        Some((tree.repo.clone()?, link.pr?))
    });
    let Some((repo, number)) =
        linked.or_else(|| context.and_then(|c| Some((c.repo.clone(), c.number?))))
    else {
        return false;
    };
    let Ok(found) = contexts::seen(daemon, &repo, &[number]).await else {
        return false;
    };
    let pr = &found[format!("pr{number}")];
    if pr["state"] != "MERGED" {
        return false;
    }
    if pr["headRefOid"].as_str() == Some(head) {
        return true;
    }
    // Rebased on GitHub before it merged, as the PRs of a stack are: the
    // commits here are the PR's if each one's patch is in it.
    let git = Repo::at(path);
    let fetched = format!("refs/dev/pr-head/{number}");
    let spec = format!("+refs/pull/{number}/head:{fetched}");
    if git
        .git(&["fetch", "--no-tags", "origin", &spec], &[])
        .await
        .is_err()
    {
        return false;
    }
    git.git(&["cherry", &fetched, "HEAD"], &[])
        .await
        .is_ok_and(|mine| !mine.lines().any(|line| line.starts_with('+')))
}

/// Why removing the tree at `path` would lose work, if it would.
pub async fn unsafe_to_remove(daemon: &Daemon, path: &Path) -> Option<String> {
    if !path.is_dir() {
        return None;
    }
    match contexts::status(path).await {
        Ok(status) => {
            if let Some(why) = status.unsafe_to_remove()
                && (status.dirty || !merged_as_is(daemon, path, &status).await)
            {
                return Some(why);
            }
        }
        Err(error) => return Some(format!("{error:#}")),
    }
    if !daemon.running_in(path).is_empty() {
        return Some("an agent turn is running in its workspace".to_owned());
    }
    contexts::held(daemon, path)
}

/// Whether removing `tree` from its workspace deletes it: dev made it (a
/// context's worktree, or a folder in the data dir) and it was not linked.
pub fn deletes(daemon: &Daemon, tree: &TreeMeta) -> bool {
    !tree.linked
        && (contexts::of(&tree.path).is_some_and(|c| c.path == tree.path)
            || tree.path.starts_with(&daemon.data))
}

/// Removes the tree at `path`, one [`deletes`] holds for, from disk, and what
/// the daemon holds for it.
pub async fn drop_tree(daemon: &Daemon, path: &Path, force: bool) -> Result<(), RpcError> {
    if contexts::of(path).is_some_and(|c| c.path == path) {
        contexts::remove(daemon, path, force).await?;
        return Ok(());
    }
    if path.exists() && path.starts_with(&daemon.data) {
        std::fs::remove_dir_all(path)
            .map_err(|error| RpcError::new(format!("cannot remove {}: {error}", path.display())))?;
        tracing::info!("removed the tree at {}", path.display());
        contexts::release(daemon, path);
    }
    Ok(())
}

/// `dev/pr/checkout`: where PR `target` can be reviewed at its head: a tree or
/// context that has its branch checked out, else its review checkout, made or
/// moved to the PR's head. Answers `{path, checkout}`.
pub async fn checkout(daemon: &Daemon, outbox: &Outbox, target: Target) -> Result<Value, RpcError> {
    let Wanted::Pr { repo, number } = target.wanted()? else {
        return Err(RpcError::invalid_params(
            "give a PR as {repo, number} or {ref}",
        ));
    };
    let pr = contexts::view(daemon, &repo, number).await?;
    let head = (!pr.is_cross_repository).then_some(pr.head_ref_name.as_str());
    let found = contexts::scan(&daemon.data).into_iter().find(|c| {
        same_repo(&c.repo, &repo)
            && (c.number == Some(number) || (head.is_some() && c.branch.as_deref() == head))
    });
    if let Some(context) = found {
        return Ok(json!({ "path": context.path, "checkout": false }));
    }
    if let Some(head) = head {
        for workspace in daemon.workspaces.all() {
            for tree in workspace.trees.iter().filter(|t| {
                t.repo.as_deref().is_some_and(|r| same_repo(r, &repo)) && t.path.is_dir()
            }) {
                if current(&tree.path).await.as_deref() == Some(head) {
                    return Ok(json!({ "path": tree.path, "checkout": false }));
                }
            }
        }
    }
    let path = contexts::review_checkout(daemon, outbox, &repo, number, &pr).await?;
    Ok(json!({ "path": path, "checkout": true }))
}

#[derive(Deserialize)]
pub struct Release {
    path: PathBuf,
    #[serde(default)]
    force: bool,
}

/// `dev/pr/release`: the review checkout at `path` is no longer used.
pub async fn release(daemon: &Daemon, release: Release) -> Result<Value, RpcError> {
    let path = store::resolve(&release.path);
    contexts::release_checkout(daemon, &path, release.force).await
}

/// `dev/workspace/refresh`: links what the workspace's agents made, as the end
/// of a turn does, and has the other hosts asked again for what its trees are
/// based on there. Answers its entry.
pub async fn refresh(daemon: &Daemon, home: &Path) -> Result<Value, RpcError> {
    if link::link(daemon, home).await {
        daemon.relayout(home);
    }
    daemon.peers.recheck.send_replace(());
    super::changed(daemon);
    Ok(super::entry(daemon, home))
}

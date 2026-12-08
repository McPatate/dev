//! What joins a workspace without the user adding it, looked for when a turn
//! of its agents ends and on `dev/workspace/refresh`, never by watching: a git
//! repository that appears in a home of dev's own becomes a tree, a branch
//! made in a tree that builds on its stack (or is checked out there) joins
//! it, and a stack's branch whose PR the PR list knows gets that PR.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::{Link, TreeMeta};
use crate::contexts::{self, Context, poll};
use crate::snapshot::Repo;
use crate::state::Daemon;
use crate::store;

/// Takes in `stack` what `context`, a worktree's marker, says of the branch it
/// has checked out and of that branch's PR.
pub fn overlay(stack: &mut Vec<Link>, context: &Context) {
    let Some(branch) = &context.branch else {
        return;
    };
    let index = match stack.iter().position(|link| &link.branch == branch) {
        Some(index) => index,
        None => {
            stack.push(Link::branch(branch, context.base.clone(), false));
            stack.len() - 1
        }
    };
    let link = &mut stack[index];
    if context.number.is_some() {
        link.pr = context.number;
        link.base = context.base.clone().or(link.base.take());
    }
    if let Some(state) = context.state() {
        link.state = Some(state.to_owned());
    }
    if let Some(draft) = context.draft() {
        link.draft = Some(draft);
    }
}

/// `owner/name` as the URL of a repository ends with it.
pub fn origin_repo(url: &str) -> Option<String> {
    let trimmed = url.trim().trim_end_matches('/');
    let trimmed = trimmed.strip_suffix(".git").unwrap_or(trimmed);
    let mut parts = trimmed.rsplit(['/', ':']);
    let name = parts.next()?;
    let owner = parts.next()?;
    let repo = format!("{owner}/{name}");
    contexts::repo_name(&repo).ok()?;
    Some(repo)
}

async fn git(path: &Path, args: &[&str]) -> Option<String> {
    Repo::at(path).git(args, &[]).await.ok()
}

/// The branch checked out at `path`, unless detached.
pub async fn current(path: &Path) -> Option<String> {
    git(path, &["symbolic-ref", "-q", "--short", "HEAD"])
        .await
        .map(|branch| branch.trim().to_owned())
        .filter(|branch| !branch.is_empty())
}

/// The local branches of the repository at `path`.
pub async fn branches(path: &Path) -> Vec<String> {
    git(
        path,
        &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
    )
    .await
    .unwrap_or_default()
    .lines()
    .map(str::to_owned)
    .collect()
}

/// The branches checked out in the other worktrees of the repository at `path`.
async fn checked_out_elsewhere(path: &Path) -> HashSet<String> {
    let listed = git(path, &["worktree", "list", "--porcelain"])
        .await
        .unwrap_or_default();
    let mut elsewhere = HashSet::new();
    let mut here = false;
    for line in listed.lines() {
        if let Some(worktree) = line.strip_prefix("worktree ") {
            here = store::resolve(Path::new(worktree)) == path;
        } else if let Some(branch) = line.strip_prefix("branch refs/heads/")
            && !here
        {
            elsewhere.insert(branch.to_owned());
        }
    }
    elsewhere
}

/// The branch of `stack` that `branch` builds on, the topmost.
async fn below(path: &Path, stack: &[Link], branch: &str) -> Option<String> {
    for link in stack.iter().rev() {
        let built = Repo::at(path)
            .git(&["merge-base", "--is-ancestor", &link.branch, branch], &[])
            .await
            .is_ok();
        if built {
            return Some(link.branch.clone());
        }
    }
    None
}

/// What a tree at `path` is as found there: its repository (its context's, else
/// as `origin` names it), its branch as its stack, its branches known.
pub async fn tree_meta(path: &Path, auto: bool) -> TreeMeta {
    let context = contexts::of(path).filter(|c| c.path == path);
    let repo = match &context {
        Some(context) => Some(context.repo.clone()),
        None => git(path, &["config", "--get", "remote.origin.url"])
            .await
            .and_then(|url| origin_repo(&url)),
    };
    let mut stack = Vec::new();
    if let Some(branch) = current(path).await {
        let base = context.as_ref().and_then(|c| c.base.clone());
        stack.push(Link::branch(&branch, base, auto));
    }
    if let Some(context) = &context {
        overlay(&mut stack, context);
    }
    TreeMeta {
        path: path.to_path_buf(),
        repo,
        stack,
        auto,
        known: branches(path).await,
        session: None,
    }
}

/// Links what the agents of the workspace at `home` made, and tells the
/// editors if that changed it.
pub async fn after_turn(daemon: &Daemon, home: &Path) {
    if link(daemon, home).await {
        daemon.relayout(home);
        super::changed(daemon);
    }
}

/// Links what the agents of the named workspace at `home` made since it was
/// last looked at; whether that changed it.
pub async fn link(daemon: &Daemon, home: &Path) -> bool {
    let Some(workspace) = daemon.workspaces.by_home(home) else {
        return false;
    };
    let mut found: Vec<TreeMeta> = Vec::new();
    if workspace.made
        && let Ok(entries) = std::fs::read_dir(home)
    {
        for entry in entries.flatten() {
            let path = store::resolve(&entry.path());
            let new = path.is_dir()
                && path.join(".git").exists()
                && workspace.tree(&path).is_none()
                && daemon.workspaces.home_of(&path).is_none();
            if new {
                tracing::info!("{} joins the workspace {}", path.display(), workspace.name);
                found.push(tree_meta(&path, true).await);
            }
        }
    }
    let mut grown: Vec<(PathBuf, Vec<String>, Vec<Link>)> = Vec::new();
    for tree in workspace.trees.iter().filter(|tree| tree.path.is_dir()) {
        let all = branches(&tree.path).await;
        let fresh: Vec<&String> = all.iter().filter(|b| !tree.known.contains(b)).collect();
        if fresh.is_empty() {
            continue;
        }
        let head = current(&tree.path).await;
        let elsewhere = checked_out_elsewhere(&tree.path).await;
        let mut joined = Vec::new();
        for branch in fresh {
            if tree.stack.iter().any(|link| &link.branch == branch) || elsewhere.contains(branch) {
                continue;
            }
            let base = below(&tree.path, &tree.stack, branch).await;
            if head.as_ref() == Some(branch) || base.is_some() {
                joined.push(Link::branch(branch, base, true));
            }
        }
        grown.push((tree.path.clone(), all, joined));
    }
    let linked = !found.is_empty() || grown.iter().any(|(_, _, joined)| !joined.is_empty());
    if !found.is_empty() || !grown.is_empty() {
        daemon.workspaces.update(|list| {
            let Some(held) = list.iter_mut().find(|w| w.home == home) else {
                return false;
            };
            for meta in found {
                if held.tree(&meta.path).is_none() {
                    held.trees.push(meta);
                }
            }
            for (path, known, joined) in grown {
                if let Some(tree) = held.tree_mut(&path) {
                    tree.known = known;
                    for link in joined {
                        if !tree.stack.iter().any(|l| l.branch == link.branch) {
                            tree.stack.push(link);
                        }
                    }
                }
            }
            true
        });
    }
    let attached = prs(daemon);
    linked || attached
}

/// Attaches to the stacks' branches the PRs the PR list, as last fetched, has
/// for them, and keeps what it says of those PRs; whether that changed any.
/// No network.
pub fn prs(daemon: &Daemon) -> bool {
    let Some(listed) = poll::cached(daemon) else {
        return false;
    };
    daemon.workspaces.update(|list| {
        let mut changed = false;
        for tree in list.iter_mut().flat_map(|w| w.trees.iter_mut()) {
            let Some(repo) = tree.repo.clone() else {
                continue;
            };
            for link in &mut tree.stack {
                let found = listed.iter().find(|pr: &&Value| {
                    pr["repo"]
                        .as_str()
                        .is_some_and(|r| contexts::same_repo(r, &repo))
                        && match link.pr {
                            Some(number) => pr["number"].as_u64() == Some(number),
                            None => pr["branch"].as_str() == Some(link.branch.as_str()),
                        }
                });
                let Some(pr) = found else {
                    continue;
                };
                let before = link.clone();
                link.pr = pr["number"].as_u64();
                link.state = Some("OPEN".to_owned());
                link.draft = pr["draft"].as_bool();
                if link.base.is_none() {
                    link.base = pr["base"].as_str().map(str::to_owned);
                }
                changed |= *link != before;
            }
        }
        changed
    })
}

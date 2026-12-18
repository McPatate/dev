//! Signing again what GitHub rewrote. When PRs of a stack merge, GitHub
//! rebases the branches left in it and commits them itself: the user's
//! signatures are gone from them. `dev/pr/resign` makes those commits again,
//! each with the tree, the author and the message it had, signed as the
//! user's git configuration says, pushes them where GitHub's were, and brings
//! the workspace's trees of those branches to them.

use std::ffi::OsStr;
use std::path::Path;

use serde::Deserialize;
use serde_json::{Value, json};

use super::checks::{self, Of, Sync};
use crate::snapshot::Repo;
use crate::state::Daemon;
use crate::wire::RpcError;

#[derive(Deserialize)]
pub struct Resign {
    #[serde(flatten)]
    of: Of,
    #[serde(default)]
    confirm: bool,
}

/// Where the branches of the stack are fetched to.
const FETCHED: &str = "refs/dev/stack";

/// A commit of the stack on GitHub, from `git log`.
struct Commit {
    id: String,
    parents: Vec<String>,
    tree: String,
    author: [String; 3],
    message: Vec<u8>,
    /// Made by the user and signed: left as it is.
    kept: bool,
}

/// The open PRs of a stack of GitHub's as fetched from it: one line of
/// commits from its base, and where each branch is on it.
struct Line {
    slug: Option<String>,
    number: Value,
    base: String,
    remote: String,
    open: Vec<(u64, String)>,
    chain: Vec<Commit>,
    /// Each open PR: its number, its branch, its tip and where that is in `chain`.
    tips: Vec<(u64, String, String, usize)>,
}

/// Where the branches of the stack are fetched to.
fn at(branch: &str) -> String {
    format!("{FETCHED}/{branch}")
}

/// Fetches the stack the PR `of` (the one of `root` when not given) is in and
/// reads it; `None` when no PR of it is open. Refused when its branches are
/// not one line of commits.
async fn line(repo: &Repo, root: &Path, of: &Of) -> Result<Option<Line>, RpcError> {
    let slug = of.repo.clone().or_else(|| super::comments::repo_of(root));
    let of = Of {
        number: of.number,
        repo: slug.clone(),
    };
    let stack = checks::stack(root, of).await?;
    let Some(base) = stack["base"].as_str() else {
        return Err(RpcError::new("this PR is in no stack of GitHub's"));
    };
    let open: Vec<(u64, String)> = stack["prs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|pr| pr["state"] == "open")
        .filter_map(|pr| Some((pr["number"].as_u64()?, pr["branch"].as_str()?.to_owned())))
        .collect();
    let Some((_, top)) = open.last() else {
        return Ok(None);
    };
    let git = async |args: &[&str]| repo.git(args, &[]).await.map(|out| out.trim().to_owned());
    let remote = super::base_remote(repo).await?.name;
    let mut fetch = vec!["fetch".to_owned(), "--no-tags".to_owned(), remote.clone()];
    fetch.extend(
        open.iter()
            .map(|(_, branch)| branch.as_str())
            .chain([base])
            .map(|branch| format!("+refs/heads/{branch}:{}", at(branch))),
    );
    git(&fetch.iter().map(String::as_str).collect::<Vec<_>>()).await?;

    let range = format!("{}..{}", at(base), at(top));
    let format = "--format=%H%x1f%P%x1f%T%x1f%an%x1f%ae%x1f%aI%x1f%ce";
    let mine = git(&["config", "user.email"]).await.unwrap_or_default();
    let listed = git(&["log", "--reverse", "--topo-order", format, &range]).await?;
    let mut chain: Vec<Commit> = listed
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split('\x1f').collect();
            let [id, parents, tree, name, email, date, committer] = fields[..] else {
                return None;
            };
            Some(Commit {
                id: id.to_owned(),
                parents: parents.split_whitespace().map(str::to_owned).collect(),
                tree: tree.to_owned(),
                author: [name.to_owned(), email.to_owned(), date.to_owned()],
                message: Vec::new(),
                kept: committer == mine,
            })
        })
        .collect();
    // Whether each is signed is read in the commit itself: git only tells of a
    // signature it can verify, which it cannot without the keys to do so.
    let mut ids: String = chain.iter().map(|c| format!("{}\n", c.id)).collect();
    ids.truncate(ids.len().saturating_sub(1));
    ids.push('\n');
    let mut raw = &repo
        .git_stdin_bytes(&["cat-file", "--batch"], ids.as_bytes(), &[])
        .await?[..];
    for commit in &mut chain {
        let size = raw
            .iter()
            .position(|&byte| byte == b'\n')
            .and_then(|end| {
                let header = std::str::from_utf8(&raw[..end]).ok()?;
                let size: usize = header.rsplit(' ').next()?.parse().ok()?;
                raw = &raw[end + 1..];
                (raw.len() > size).then_some(size)
            })
            .ok_or_else(|| RpcError::new(format!("cannot read the commit {}", commit.id)))?;
        let (object, rest) = raw.split_at(size);
        raw = &rest[1..];
        let headers = object
            .windows(2)
            .position(|pair| pair == b"\n\n")
            .unwrap_or(object.len());
        commit.message = object.get(headers + 2..).unwrap_or_default().to_vec();
        let signed = object[..headers]
            .split(|&byte| byte == b'\n')
            .any(|line| line.starts_with(b"gpgsig"));
        commit.kept = commit.kept && signed;
    }
    let linear = chain.iter().enumerate().all(|(index, commit)| {
        commit.parents.len() == 1 && (index == 0 || commit.parents[0] == chain[index - 1].id)
    });
    let mut tips = Vec::new();
    for (number, branch) in &open {
        let tip = git(&["rev-parse", &at(branch)]).await?;
        let index = chain.iter().position(|commit| commit.id == tip);
        tips.push((*number, branch.clone(), tip, index));
    }
    let mut placed = Vec::new();
    for (number, branch, tip, index) in tips {
        match index {
            Some(index) if linear => placed.push((number, branch, tip, index)),
            _ => {
                return Err(RpcError::new(
                    "the branches of the stack are not one line of commits on GitHub: nothing was done",
                ));
            }
        }
    }
    Ok(Some(Line {
        slug,
        number: stack["number"].clone(),
        base: base.to_owned(),
        remote,
        open,
        chain,
        tips: placed,
    }))
}

/// Forgets what [`line`] fetched.
async fn forget(repo: &Repo, line: &Line) {
    for branch in line
        .open
        .iter()
        .map(|(_, b)| b.as_str())
        .chain([line.base.as_str()])
    {
        let _ = repo.git(&["update-ref", "-d", &at(branch)], &[]).await;
    }
}

/// `dev/pr/resign`: signs again the commits of the open PRs of the stack the
/// PR is in that are not the user's own signed ones, from the lowest such
/// commit up, and pushes their branches over what GitHub has, each only if it
/// is still where it was read. Without `confirm`, only tells what it would do.
/// `state` is `off` when the user's git signs no commit, `signed` when there
/// is nothing to sign, `plan` with the `commits` and `branches` it would
/// rewrite, `resigned` once done, with what became of the `trees` of the
/// workspaces on those branches. Refused while gpg is locked.
pub async fn resign(daemon: &Daemon, root: &Path, resign: Resign) -> Result<Value, RpcError> {
    let repo = Repo::open(root).await?;
    if !super::signing(&repo).await? {
        return Ok(json!({ "state": "off" }));
    }
    let Some(line) = line(&repo, root, &resign.of).await? else {
        return Ok(json!({ "state": "signed" }));
    };
    let Line {
        slug,
        remote,
        chain,
        tips,
        ..
    } = &line;
    let git = async |args: &[&str]| repo.git(args, &[]).await.map(|out| out.trim().to_owned());
    let Some(first) = chain.iter().position(|commit| !commit.kept) else {
        return Ok(json!({ "state": "signed" }));
    };
    let moved: Vec<&(u64, String, String, usize)> = tips
        .iter()
        .filter(|(_, _, _, index)| *index >= first)
        .collect();
    let branches: Vec<Value> = moved
        .iter()
        .map(|(number, branch, _, _)| json!({ "number": number, "branch": branch }))
        .collect();
    let commits = chain.len() - first;
    if !resign.confirm {
        return Ok(json!({ "state": "plan", "commits": commits, "branches": branches }));
    }

    let mut parent = chain[first].parents[0].clone();
    let mut made = Vec::new();
    for commit in &chain[first..] {
        let [name, email, date] = &commit.author;
        let env: [(&str, &OsStr); 3] = [
            ("GIT_AUTHOR_NAME", name.as_ref()),
            ("GIT_AUTHOR_EMAIL", email.as_ref()),
            ("GIT_AUTHOR_DATE", date.as_ref()),
        ];
        let args = ["commit-tree", "-S", &commit.tree, "-p", &parent, "-F", "-"];
        let new = repo.git_stdin_bytes(&args, &commit.message, &env).await?;
        parent = String::from_utf8_lossy(&new).trim().to_owned();
        made.push(parent.clone());
    }
    let mut push = vec!["push".to_owned(), "--atomic".to_owned()];
    for (_, branch, tip, _) in &moved {
        push.push(format!("--force-with-lease=refs/heads/{branch}:{tip}"));
    }
    push.push(remote.clone());
    for (_, branch, _, index) in &moved {
        let new = &made[index - first];
        push.push(format!("{new}:refs/heads/{branch}"));
    }
    git(&push.iter().map(String::as_str).collect::<Vec<_>>())
        .await
        .map_err(|error| RpcError::new(format!("the signed commits were not pushed: {error:#}")))?;
    forget(&repo, &line).await;
    tracing::info!(
        "signed {commits} commits of stack #{} again, on {} branches",
        line.number,
        moved.len()
    );

    let on: Vec<(u64, String)> = moved.iter().map(|(n, b, _, _)| (*n, b.clone())).collect();
    let trees = follow(daemon, slug.as_deref(), &on).await;
    Ok(json!({ "state": "resigned", "commits": commits, "branches": branches, "trees": trees }))
}

/// Brings the trees of the workspaces on the branches `moved` (each with its
/// PR's number) of the repository `slug` to what was pushed there, where
/// nothing of their own is lost: `{ path, branch, state }` each, or `error`
/// for one left as it was, as a tree with uncommitted changes is.
async fn follow(daemon: &Daemon, slug: Option<&str>, moved: &[(u64, String)]) -> Vec<Value> {
    let mut trees = Vec::new();
    for tree in daemon.workspaces.all().iter().flat_map(|w| w.trees.clone()) {
        let same = match (&tree.repo, slug) {
            (Some(theirs), Some(ours)) => super::same_repo(theirs, ours),
            _ => false,
        };
        let Some(branch) = crate::workspaces::link::current(&tree.path).await else {
            continue;
        };
        let Some((number, _)) = moved.iter().find(|(_, b)| *b == branch) else {
            continue;
        };
        if !same {
            continue;
        }
        let sync = Sync {
            of: Of {
                number: Some(*number),
                repo: slug.map(str::to_owned),
            },
            force: false,
            forward: false,
        };
        let mut entry = json!({ "path": tree.path, "branch": branch });
        match checks::sync(daemon, &tree.path, sync).await {
            Ok(done) => entry["state"] = done["state"].clone(),
            Err(error) => entry["error"] = error.message.into(),
        }
        trees.push(entry);
    }
    trees
}

/// `dev/stack/restack`: the branch checked out at `root`, of a PR of a stack
/// of GitHub's, has commits GitHub does not (added, or amended): pushes it,
/// and with it the branches of the PRs above it, their commits made again on
/// top of it, each with the author and the message it had, signed when the
/// user's git signs. All in one push, each branch only if it is still where it
/// was read; the trees on those branches then follow. `state` is `current`
/// when GitHub has the branch as it is here, `conflict` (nothing pushed) with
/// the `branch` and the `commit` that does not apply, else `restacked` with
/// the `branches` pushed and the `trees`: those in `skipped` were left as they
/// were (uncommitted changes, commits of their own), each with `why`, and are
/// the caller's to tell the user of.
pub async fn restack(daemon: &Daemon, root: &Path, of: Of) -> Result<Value, RpcError> {
    let repo = Repo::open(root).await?;
    let git = async |args: &[&str]| repo.git(args, &[]).await.map(|out| out.trim().to_owned());
    let branch = git(&["branch", "--show-current"]).await?;
    if branch.is_empty() {
        return Err(RpcError::new(
            "this tree is on no branch: nothing to restack from",
        ));
    }
    if !git(&["status", "--porcelain", "--untracked-files=no"])
        .await?
        .is_empty()
    {
        return Err(RpcError::new(
            "this tree has uncommitted changes: commit them first, a restack pushes what is committed",
        ));
    }
    let sign = super::signing(&repo).await?;
    let Some(line) = line(&repo, root, &of).await? else {
        return Err(RpcError::new("no PR of this stack is open"));
    };
    let Some(place) = line.tips.iter().position(|(_, b, _, _)| *b == branch) else {
        forget(&repo, &line).await;
        return Err(RpcError::new(format!(
            "{branch} is not the branch of an open PR of stack #{}",
            line.number
        )));
    };
    let (_, _, tip, index) = &line.tips[place];
    let local = git(&["rev-parse", "HEAD"]).await?;
    if local == *tip {
        forget(&repo, &line).await;
        return Ok(json!({ "state": "current" }));
    }
    // What the branch stands on is to be under it still: the branch below, as GitHub has it.
    let under = match place {
        0 => at(&line.base),
        _ => line.tips[place - 1].2.clone(),
    };
    if git(&["merge-base", "--is-ancestor", &under, &local])
        .await
        .is_err()
    {
        forget(&repo, &line).await;
        return Err(RpcError::new(format!(
            "{branch} here does not build on what GitHub has under it in the stack: restack from the lowest branch that changed"
        )));
    }

    let mut parent = local.clone();
    let mut made = Vec::new();
    for (offset, commit) in line.chain[index + 1..].iter().enumerate() {
        let base = format!("--merge-base={}", commit.parents[0]);
        let merged = git(&["merge-tree", "--write-tree", &base, &parent, &commit.id]).await;
        let Ok(tree) = merged else {
            let holder = line
                .tips
                .iter()
                .find(|(_, _, _, at)| *at > index + offset)
                .map(|(_, branch, _, _)| branch.clone());
            forget(&repo, &line).await;
            return Ok(json!({ "state": "conflict", "branch": holder, "commit": commit.id }));
        };
        let tree = tree.lines().next().unwrap_or_default().to_owned();
        let [name, email, date] = &commit.author;
        let env: [(&str, &OsStr); 3] = [
            ("GIT_AUTHOR_NAME", name.as_ref()),
            ("GIT_AUTHOR_EMAIL", email.as_ref()),
            ("GIT_AUTHOR_DATE", date.as_ref()),
        ];
        let mut args = vec!["commit-tree"];
        args.push(if sign { "-S" } else { "--no-gpg-sign" });
        args.extend([tree.as_str(), "-p", parent.as_str(), "-F", "-"]);
        let new = repo.git_stdin_bytes(&args, &commit.message, &env).await?;
        parent = String::from_utf8_lossy(&new).trim().to_owned();
        made.push(parent.clone());
    }
    let mut push = vec!["push".to_owned(), "--atomic".to_owned()];
    for (_, branch, tip, _) in &line.tips[place..] {
        push.push(format!("--force-with-lease=refs/heads/{branch}:{tip}"));
    }
    push.push(line.remote.clone());
    push.push(format!("{local}:refs/heads/{branch}"));
    for (_, above, _, at) in &line.tips[place + 1..] {
        push.push(format!("{}:refs/heads/{above}", made[at - index - 1]));
    }
    let pushed = git(&push.iter().map(String::as_str).collect::<Vec<_>>()).await;
    forget(&repo, &line).await;
    pushed.map_err(|error| RpcError::new(format!("the stack was not pushed: {error:#}")))?;
    // What this branch tracks follows the push, for the tools that compare with it.
    if let Ok(upstream) = git(&["rev-parse", "--symbolic-full-name", "@{upstream}"]).await
        && upstream.starts_with("refs/remotes/")
    {
        let _ = git(&["update-ref", &upstream, &local]).await;
    }
    tracing::info!(
        "restacked {} branches of stack #{} on {branch}",
        line.tips.len() - place - 1,
        line.number
    );
    let above: Vec<(u64, String)> = line.tips[place + 1..]
        .iter()
        .map(|(n, b, _, _)| (*n, b.clone()))
        .collect();
    let trees = follow(daemon, line.slug.as_deref(), &above).await;
    let skipped: Vec<Value> = trees
        .iter()
        .filter_map(|tree| {
            let why = match (tree["error"].as_str(), tree["state"].as_str()) {
                (Some(error), _) => error.to_owned(),
                (None, Some("diverged")) => {
                    "it has commits of its own that are not pushed".to_owned()
                }
                _ => return None,
            };
            Some(json!({ "path": tree["path"], "branch": tree["branch"], "why": why }))
        })
        .collect();
    let branches: Vec<Value> = line.tips[place..]
        .iter()
        .map(|(number, branch, _, _)| json!({ "number": number, "branch": branch }))
        .collect();
    Ok(json!({ "state": "restacked", "branches": branches, "trees": trees, "skipped": skipped }))
}

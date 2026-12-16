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
    let slug = resign
        .of
        .repo
        .clone()
        .or_else(|| super::comments::repo_of(root));
    let of = Of {
        number: resign.of.number,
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
        return Ok(json!({ "state": "signed" }));
    };
    let git = async |args: &[&str]| repo.git(args, &[]).await.map(|out| out.trim().to_owned());
    let remote = super::base_remote(&repo).await?.name;
    let at = |branch: &str| format!("{FETCHED}/{branch}");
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
    if !linear || tips.iter().any(|(_, _, _, index)| index.is_none()) {
        return Err(RpcError::new(
            "the branches of the stack are not one line of commits on GitHub: nothing was signed",
        ));
    }
    let Some(first) = chain.iter().position(|commit| !commit.kept) else {
        return Ok(json!({ "state": "signed" }));
    };
    let moved: Vec<&(u64, String, String, Option<usize>)> = tips
        .iter()
        .filter(|(_, _, _, index)| index.is_some_and(|index| index >= first))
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
    push.push(remote);
    for (_, branch, _, index) in &moved {
        let new = &made[index.unwrap_or(first) - first];
        push.push(format!("{new}:refs/heads/{branch}"));
    }
    git(&push.iter().map(String::as_str).collect::<Vec<_>>())
        .await
        .map_err(|error| RpcError::new(format!("the signed commits were not pushed: {error:#}")))?;
    for (_, branch) in open
        .iter()
        .map(|(n, b)| (n, b.as_str()))
        .chain([(&0, base)])
    {
        let _ = git(&["update-ref", "-d", &at(branch)]).await;
    }
    tracing::info!(
        "signed {commits} commits of stack #{} again, on {} branches",
        stack["number"],
        moved.len()
    );

    // The trees on those branches follow, where nothing of their own is lost.
    let mut trees = Vec::new();
    for tree in daemon.workspaces.all().iter().flat_map(|w| w.trees.clone()) {
        let same = match (&tree.repo, &slug) {
            (Some(theirs), Some(ours)) => super::same_repo(theirs, ours),
            _ => false,
        };
        let Some(branch) = crate::workspaces::link::current(&tree.path).await else {
            continue;
        };
        let Some((number, _, _, _)) = moved.iter().find(|(_, b, _, _)| *b == branch) else {
            continue;
        };
        if !same {
            continue;
        }
        let sync = Sync {
            of: Of {
                number: Some(*number),
                repo: slug.clone(),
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
    Ok(json!({ "state": "resigned", "commits": commits, "branches": branches, "trees": trees }))
}

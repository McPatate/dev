//! A tree whose branch started from a branch of another host: what it is
//! based on there, how far that branch went since, and the rebase onto it.
//!
//! Two hosts never share a branch: a session made on another host works on a
//! branch of its own, cut from the head of a branch of this one, its base. The
//! host of the tree asks the base's host for the base's head when it reaches it
//! and when that host says its trees changed (see [`crate::mirror::follow`]);
//! the commits themselves only cross when the tree is rebased.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use base64::prelude::{BASE64_STANDARD, Engine as _};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::changes;
use crate::contexts::{self, Start};
use crate::snapshot::Repo;
use crate::state::Daemon;
use crate::store;
use crate::wire::RpcError;

/// The branch of another host a tree's branch started from.
#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct Origin {
    /// The id of its host, see [`crate::peers::Peers::id`].
    pub host: String,
    /// A tree of its repository there.
    pub tree: PathBuf,
    pub branch: String,
    /// The commit of it the tree's branch is on top of.
    pub start: String,
    /// What its host last said of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seen: Option<Seen>,
}

#[derive(Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Seen {
    /// Empty for a branch that is gone.
    pub head: String,
    /// The commits of `head` the tree's branch is not on top of.
    #[serde(default)]
    pub behind: u64,
    /// The start is not part of it any more: it was rebased or amended.
    #[serde(default)]
    pub rewritten: bool,
    #[serde(default)]
    pub gone: bool,
}

impl Origin {
    /// As a tree's entry of `dev/workspaces` tells it: `{host, branch, start,
    /// behind?, rewritten?, gone?}`, `host` its peer's name, `null` when its
    /// host is no peer that was reached since this daemon started.
    pub fn entry(&self, daemon: &Daemon) -> Value {
        let mut entry = json!({
            "host": daemon.peers.named(&self.host),
            "branch": self.branch,
            "start": self.start,
        });
        if let Some(seen) = &self.seen {
            if seen.gone {
                entry["gone"] = true.into();
            } else if seen.head != self.start {
                entry["behind"] = seen.behind.into();
                entry["rewritten"] = seen.rewritten.into();
            }
        }
        entry
    }

    /// What asks its host for its head, as `dev/tree/head` takes it.
    fn asked(&self, bundle: bool) -> Value {
        json!({
            "path": self.tree,
            "branch": self.branch,
            "since": self.start,
            "bundle": bundle,
        })
    }
}

#[derive(Deserialize)]
pub struct Follow {
    /// A tree of a named workspace of this host.
    path: PathBuf,
    from: Base,
    start: String,
}

/// The base of a new tree, as the host that has it names it.
#[derive(Deserialize)]
pub struct Base {
    host: String,
    tree: PathBuf,
    branch: String,
}

impl Base {
    pub fn origin(self, start: &str) -> Origin {
        Origin {
            host: self.host,
            tree: self.tree,
            branch: self.branch,
            start: start.to_owned(),
            seen: None,
        }
    }
}

/// `dev/tree/follow {path, from: {host, tree, branch}, start}`: the branch of
/// the tree at `path` is on top of the commit `start` of `branch`, of the
/// repository the host of id `host` has at `tree`.
pub fn follow(daemon: &Daemon, follow: Follow) -> Result<Value, RpcError> {
    let path = store::resolve(&follow.path);
    record(daemon, &path, follow.from.origin(&follow.start))?;
    Ok(json!({}))
}

/// Keeps `origin` as what the tree at `path` is based on, and has it asked.
pub fn record(daemon: &Daemon, path: &Path, origin: Origin) -> Result<(), RpcError> {
    let kept = daemon.workspaces.change(|list| {
        let tree = list.iter_mut().find_map(|w| w.tree_mut(path))?;
        tree.origin = Some(origin);
        Some(())
    });
    if kept.is_none() {
        return Err(RpcError::new(format!(
            "{} is no tree of a named workspace",
            path.display()
        )));
    }
    daemon.peers.recheck.send_replace(());
    super::changed(daemon);
    Ok(())
}

fn origin(daemon: &Daemon, path: &Path) -> Option<Origin> {
    daemon
        .workspaces
        .all()
        .iter()
        .find_map(|w| w.tree(path))
        .and_then(|tree| tree.origin.clone())
}

/// What to ask the host of id `host` with `dev/tree/head`, for each tree here
/// that is based on a branch of it.
pub fn asks(daemon: &Daemon, host: &str) -> Vec<(PathBuf, Value)> {
    daemon
        .workspaces
        .all()
        .iter()
        .flat_map(|workspace| &workspace.trees)
        .filter_map(|tree| {
            let origin = tree.origin.as_ref().filter(|origin| origin.host == host)?;
            Some((tree.path.clone(), origin.asked(false)))
        })
        .collect()
}

/// Takes in what its base's host answered for the tree at `path`: a head the
/// tree's branch holds already is its start from now on.
pub async fn seen(daemon: &Daemon, path: &Path, answer: &Value) {
    let Some(held) = origin(daemon, path) else {
        return;
    };
    let mut now = held.clone();
    let head = answer["head"].as_str().unwrap_or_default();
    if answer["gone"] == true || head.is_empty() {
        now.seen = Some(Seen {
            gone: true,
            ..Seen::default()
        });
    } else if head != held.start && holds(path, head).await {
        now.start = head.to_owned();
        now.seen = None;
    } else {
        now.seen = Some(Seen {
            head: head.to_owned(),
            behind: answer["behind"].as_u64().unwrap_or(0),
            rewritten: answer["rewritten"] == true,
            gone: false,
        });
    }
    if now == held {
        return;
    }
    daemon.workspaces.change(|list| {
        if let Some(tree) = list.iter_mut().find_map(|w| w.tree_mut(path))
            && tree.origin.as_ref() == Some(&held)
        {
            tree.origin = Some(now);
        }
    });
    super::changed(daemon);
}

/// Whether what the tree at `path` has checked out is on top of `commit`.
async fn holds(path: &Path, commit: &str) -> bool {
    let Ok(repo) = Repo::open(path).await else {
        return false;
    };
    repo.git(&["merge-base", "--is-ancestor", commit, "HEAD"], &[])
        .await
        .is_ok()
}

#[derive(Deserialize)]
pub struct Rebase {
    path: PathBuf,
}

/// `dev/tree/rebase {path}`: rebases the branch of the tree at `path` onto the
/// head of the branch it is based on, on another host, whose commits are
/// fetched from that host for it. Refused with uncommitted changes to tracked
/// files; a rebase that stops on a conflict is undone, the base's head left at
/// the tree's ref `refs/dev/…/base` to rebase onto by hand. Answers `{head,
/// rebased}`, `rebased` the commits moved.
pub async fn rebase(daemon: &Daemon, rebase: Rebase) -> Result<Value, RpcError> {
    let failed = |error: anyhow::Error| RpcError::new(format!("{error:#}"));
    let path = store::resolve(&rebase.path);
    let Some(origin) = origin(daemon, &path) else {
        return Err(RpcError::new(format!(
            "{} is not based on a branch of another host",
            path.display()
        )));
    };
    let Some(host) = daemon.peers.named(&origin.host) else {
        return Err(RpcError::new(
            "the host of its base is no peer reached from here: declare it with `dev peer add`",
        ));
    };
    let told = daemon
        .peers
        .ask(&host, "dev/tree/head", origin.asked(true))
        .await?;
    let Some(head) = told["head"].as_str() else {
        seen(daemon, &path, &told).await;
        return Err(RpcError::new(format!(
            "{} is gone on {host}",
            origin.branch
        )));
    };
    let repo = Repo::open(&path).await.map_err(failed)?;
    if head == origin.start {
        return Ok(json!({ "head": head, "rebased": 0 }));
    }
    let dirty = repo
        .git(&["status", "--porcelain", "--untracked-files=no"], &[])
        .await
        .map_err(failed)?;
    if !dirty.trim().is_empty() {
        return Err(RpcError::new(
            "the tree has uncommitted changes: commit or stash them first",
        ));
    }
    let bundle = match told["bundle"].as_str() {
        Some(bundle) => Some(
            BASE64_STANDARD
                .decode(bundle)
                .map_err(|_| RpcError::new(format!("{host} sent a bundle that is not base64")))?,
        ),
        None => None,
    };
    let from = Start {
        commit: head.to_owned(),
        bundle,
    };
    let kept = repo.dev_ref(changes::BASE);
    let name = format!("refs/heads/{}", origin.branch);
    contexts::take(&repo, &from, &name, &kept)
        .await
        .map_err(failed)?;
    signs(&repo).await?;
    let moved = repo
        .git(
            &["rev-list", "--count", "HEAD", "--not", &origin.start],
            &[],
        )
        .await
        .map_err(failed)?;
    let quiet = [("GIT_EDITOR", OsStr::new("true"))];
    let args = ["rebase", "-q", "--onto", head, &origin.start];
    if let Err(error) = repo.git(&args, &quiet).await {
        let _ = repo.git(&["rebase", "--abort"], &[]).await;
        return Err(RpcError::new(format!(
            "the rebase onto {} of {host} stopped and was undone: rebase by hand with `git rebase --onto {kept} {}`\n{error:#}",
            origin.branch,
            &origin.start[..origin.start.len().min(12)],
        )));
    }
    daemon.workspaces.change(|list| {
        if let Some(origin) = list
            .iter_mut()
            .find_map(|w| w.tree_mut(&path))
            .and_then(|tree| tree.origin.as_mut())
        {
            origin.start = head.to_owned();
            origin.seen = None;
        }
    });
    changes::stale(&path);
    super::changed(daemon);
    Ok(json!({ "head": head, "rebased": moved.trim().parse::<u64>().unwrap_or(0) }))
}

/// Refuses when the commits a rebase makes would be signed and gpg cannot
/// sign without asking for the passphrase: the daemon has no terminal to ask in.
async fn signs(repo: &Repo) -> Result<(), RpcError> {
    let wanted = repo.git(&["config", "--bool", "commit.gpgsign"], &[]).await;
    if !wanted.is_ok_and(|value| value.trim() == "true") {
        return Ok(());
    }
    let format = repo.git(&["config", "gpg.format"], &[]).await;
    if format.is_ok_and(|format| !matches!(format.trim(), "" | "openpgp")) {
        return Ok(());
    }
    let program = repo.git(&["config", "gpg.program"], &[]).await;
    let program = program.map_or_else(|_| "gpg".to_owned(), |program| program.trim().to_owned());
    let mut probe = tokio::process::Command::new(program);
    probe
        .args(["--batch", "--pinentry-mode", "error", "--clearsign"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    match probe.status().await {
        Ok(status) if status.success() => Ok(()),
        _ => Err(RpcError::new(
            "gpg is locked and the rebased commits are to be signed: unlock it first",
        )),
    }
}

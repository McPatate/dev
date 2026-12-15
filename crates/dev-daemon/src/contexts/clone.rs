//! The clone of a repository that its contexts are worktrees of, at
//! `repos/<owner>/<name>`: bare, as nothing works in it but its worktrees, and
//! whole: a blame or a diff of old commits reads what is there, where the
//! user's git may not reach GitHub (an editor over ssh has no agent). Made
//! with the default branch alone; the branches a context needs are fetched
//! when it is made. The clones made blobless before are [completed](complete).

use std::fs::DirBuilder;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;

use super::{Gh, REPOS, WORKTREES, lock, repo_name, same_repo, utf8};
use crate::snapshot::{self, Repo};
use crate::state::{Daemon, Outbox, Outgoing};
use crate::wire::{self, RpcError};

pub struct RepoClone {
    pub dir: PathBuf,
    /// `owner/name`, as GitHub spells it.
    pub name: String,
}

impl RepoClone {
    /// Where its contexts go.
    pub fn worktrees(&self, data: &Path) -> PathBuf {
        data.join(WORKTREES).join(&self.name)
    }

    pub async fn default_branch(&self) -> Result<String, RpcError> {
        default_branch(&Repo::at(&self.dir)).await
    }
}

/// The default branch of the clone `repo`, as `origin/HEAD` says.
pub async fn default_branch(repo: &Repo) -> Result<String, RpcError> {
    let head = repo
        .git(
            &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
            &[],
        )
        .await
        .map_err(|_| RpcError::new("the clone does not know its default branch: give a base"))?;
    let head = head.trim();
    Ok(head.strip_prefix("origin/").unwrap_or(head).to_owned())
}

/// The clone of `repo` on disk, whatever the case it is spelled in.
fn find(data: &Path, repo: &str) -> Option<RepoClone> {
    let (owner, name) = repo.split_once('/')?;
    let matching = |dir: &Path, wanted: &str| {
        std::fs::read_dir(dir).ok()?.flatten().find_map(|entry| {
            let found = entry.file_name().into_string().ok()?;
            same_repo(&found, wanted).then(|| (found, entry.path()))
        })
    };
    let (owner, owner_dir) = matching(&data.join(REPOS), owner)?;
    let (name, dir) = matching(&owner_dir, name)?;
    dir.join("HEAD").is_file().then(|| RepoClone {
        dir,
        name: format!("{owner}/{name}"),
    })
}

#[derive(Deserialize)]
struct Named {
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Info {
    name_with_owner: String,
    url: String,
    ssh_url: String,
    default_branch_ref: Option<Named>,
}

/// The clone of `repo`, made unless it exists. Another request for the same
/// repository waits for the clone; the others do not. `outbox` is told how it
/// goes with `dev/clone/progress`.
pub async fn ensure(
    daemon: &Daemon,
    outbox: Option<&Outbox>,
    repo: &str,
) -> Result<RepoClone, RpcError> {
    let data = &daemon.data;
    if let Some(clone) = find(data, repo) {
        return Ok(clone);
    }
    let _lock = lock(&data.join(REPOS).join(repo.to_lowercase())).await;
    if let Some(clone) = find(data, repo) {
        return Ok(clone);
    }
    let gh = Gh::new(data, None);
    let view = [
        "repo",
        "view",
        repo,
        "--json",
        "nameWithOwner,url,sshUrl,defaultBranchRef",
    ];
    let protocol = ["config", "get", "git_protocol", "-h", "github.com"];
    let (info, protocol) = tokio::join!(gh.json::<Info>(&view), gh.text(&protocol));
    let info = info?;
    let default = info
        .default_branch_ref
        .map(|branch| branch.name)
        .ok_or_else(|| RpcError::new(format!("{repo} is empty: there is nothing to clone")))?;
    let url = match protocol.as_deref() {
        Ok("ssh") => info.ssh_url,
        _ => info.url,
    };
    let (owner, name) = repo_name(&info.name_with_owner)?;
    let dir = data.join(REPOS).join(owner).join(name);
    let partial = dir.with_file_name(format!(".{name}.cloning"));
    let mut progress = Progress::new(outbox, &info.name_with_owner);
    let made = async {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(data.join(REPOS).join(owner))?;
        match std::fs::remove_dir_all(&partial) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error.into()),
            _ => {}
        }
        make(&partial, &url, &default, &mut progress).await?;
        std::fs::rename(&partial, &dir)?;
        anyhow::Ok(())
    }
    .await;
    if let Err(error) = made {
        let _ = std::fs::remove_dir_all(&partial);
        let message = format!("cannot clone {}: {error:#}", info.name_with_owner);
        progress.done(Some(&message));
        return Err(RpcError::new(message));
    }
    progress.done(None);
    tracing::info!("cloned {} at {}", info.name_with_owner, dir.display());
    Ok(RepoClone {
        dir,
        name: info.name_with_owner,
    })
}

async fn make(dir: &Path, url: &str, default: &str, progress: &mut Progress<'_>) -> Result<()> {
    let parent = dir.parent().unwrap_or(dir);
    Repo::at(parent)
        .git(&["init", "-q", "--bare", utf8(dir)?], &[])
        .await?;
    let repo = Repo::at(dir);
    repo.git(&["remote", "add", "origin", url], &[]).await?;
    let spec = format!("+refs/heads/{default}:refs/remotes/origin/{default}");
    let mut child = snapshot::command(dir)
        .args([
            "fetch",
            "--no-tags",
            "--no-write-fetch-head",
            "--progress",
            "origin",
            &spec,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut stderr = child.stderr.take().expect("piped above");
    let mut said = Vec::new();
    let mut pending = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        let read = stderr.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        pending.extend_from_slice(&buffer[..read]);
        while let Some(end) = pending.iter().position(|&b| b == b'\r' || b == b'\n') {
            let line: Vec<u8> = pending.drain(..=end).collect();
            let line = String::from_utf8_lossy(&line).trim().to_owned();
            if !progress.line(&line) && !line.is_empty() {
                said.push(line);
            }
        }
    }
    if !child.wait().await?.success() {
        let said = said.join("; ");
        bail!("git fetch failed: {said}");
    }
    let head = format!("refs/remotes/origin/{default}");
    repo.git(&["symbolic-ref", "refs/remotes/origin/HEAD", &head], &[])
        .await?;
    Ok(())
}

/// Whether the clone at `dir` was made blobless: `origin` is its promisor.
fn partial(dir: &Path) -> bool {
    std::fs::read_to_string(dir.join("config")).is_ok_and(|config| config.contains("promisor"))
}

/// The objects the refs and reflogs of the clone reach that it does not hold.
async fn missing(repo: &Repo) -> Result<Vec<String>> {
    let listed = repo
        .git(
            &[
                "rev-list",
                "--objects",
                "--all",
                "--reflog",
                "--missing=print",
            ],
            &[],
        )
        .await?;
    Ok(listed
        .lines()
        .filter_map(|line| line.strip_prefix('?'))
        .map(str::to_owned)
        .collect())
}

/// Makes whole the clone at `dir`, made blobless: fetches in one go what it
/// does not hold, then no longer takes `origin` as its promisor. It stays as
/// it was, fetching a blob when one is read, if something is still missing.
pub async fn complete(dir: &Path) -> Result<()> {
    let repo = Repo::at(dir);
    let wanted = missing(&repo).await?;
    if !wanted.is_empty() {
        let mut input = wanted.join("\n");
        input.push('\n');
        // As git fetches a blob that is read, all of them at once.
        repo.git_stdin(
            &[
                "-c",
                "fetch.negotiationAlgorithm=noop",
                "fetch",
                "origin",
                "--no-tags",
                "--no-write-fetch-head",
                "--recurse-submodules=no",
                "--filter=blob:none",
                "--stdin",
            ],
            input.as_bytes(),
        )
        .await?;
        let left = missing(&repo).await?.len();
        if left > 0 {
            bail!("{left} objects are still missing");
        }
    }
    for key in ["remote.origin.promisor", "remote.origin.partialclonefilter"] {
        repo.git(&["config", "--unset-all", key], &[]).await?;
    }
    tracing::info!(
        "the clone at {} is whole: {} objects fetched",
        dir.display(),
        wanted.len()
    );
    Ok(())
}

/// Completes, one after the other, the clones under `data` made blobless.
pub async fn complete_all(data: PathBuf) {
    let dirs = |dir: &Path| -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
            .unwrap_or_default()
    };
    for owner in dirs(&data.join(REPOS)) {
        for dir in dirs(&owner) {
            if !partial(&dir) {
                continue;
            }
            if let Err(error) = complete(&dir).await {
                tracing::warn!("the clone at {} stays blobless: {error:#}", dir.display());
            }
        }
    }
}

/// How often a phase's percentage is told at most.
const EVERY: Duration = Duration::from_millis(500);

/// Tells `outbox` how a clone goes: `dev/clone/progress` with `{repo, phase,
/// percent}` on each phase and every so often within one, then `{repo, done}`.
struct Progress<'a> {
    outbox: Option<&'a Outbox>,
    repo: &'a str,
    phase: String,
    percent: u64,
    told: Instant,
}

impl<'a> Progress<'a> {
    fn new(outbox: Option<&'a Outbox>, repo: &'a str) -> Self {
        Self {
            outbox,
            repo,
            phase: String::new(),
            percent: 0,
            told: Instant::now(),
        }
    }

    /// Reads a line of git's progress; false if it is none.
    fn line(&mut self, line: &str) -> bool {
        let line = line.strip_prefix("remote: ").unwrap_or(line);
        let Some((phase, rest)) = line.split_once(':') else {
            return false;
        };
        let Some(percent) = rest
            .trim_start()
            .split_once('%')
            .and_then(|(percent, _)| percent.parse::<u64>().ok())
        else {
            return false;
        };
        let new_phase = phase != self.phase;
        let finished = percent == 100 && self.percent != 100;
        if new_phase || finished || (percent != self.percent && self.told.elapsed() >= EVERY) {
            self.phase = phase.to_owned();
            self.percent = percent;
            self.told = Instant::now();
            self.send(json!({ "repo": self.repo, "phase": phase, "percent": percent }));
        }
        true
    }

    fn done(&self, error: Option<&str>) {
        let mut params = json!({ "repo": self.repo, "done": true });
        if let Some(error) = error {
            params["error"] = error.into();
        }
        self.send(params);
    }

    fn send(&self, params: Value) {
        if let Some(outbox) = self.outbox {
            let message = wire::notification("dev/clone/progress", params);
            let _ = outbox.send(Outgoing::Message(message));
        }
    }
}

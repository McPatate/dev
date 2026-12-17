//! Contexts: a pull request, or a branch whose PR does not exist yet, each a git
//! worktree the daemon owns under its data dir, whatever folder the editor runs
//! in. One clone per repository at `repos/<owner>/<name>` (bare and blobless, see
//! [`clone`]), its contexts at `worktrees/<owner>/<name>/pr-<number>` and
//! `worktrees/<owner>/<name>/<branch, escaped>`. A PR context has the PR's head
//! checked out and its branch set up as `gh pr checkout` would, so that `git
//! pull` and `git push` follow the PR. GitHub is reached through `gh`.
//!
//! What a context is, and what its creation added to the clone's config, is in
//! `dev-context` in the worktree's git dir: the context's path says nothing, a
//! branch context keeps its path once its PR exists.

pub mod checks;
pub mod clone;
pub mod comments;
mod gh;
pub mod poll;
pub mod resign;
pub mod review;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use anyhow::{Context as _, Result, bail};
use base64::prelude::{BASE64_STANDARD, Engine as _};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::OwnedMutexGuard;

use crate::snapshot::Repo;
use crate::state::{Daemon, Outbox};
use crate::wire::RpcError;

pub use gh::Gh;

const MARKER: &str = "dev-context";
const REPOS: &str = "repos";
pub const WORKTREES: &str = "worktrees";
/// Where the review checkouts go: detached worktrees at a PR's head.
const CHECKOUTS: &str = "checkouts";

/// The daemon's data dir: `$DEV_DATA_DIR`, else `dev` under `$XDG_DATA_HOME`
/// (default `~/.local/share`), resolved as far as it exists, as git resolves
/// the worktree paths it writes. Made by the first clone, not before.
pub fn data_dir() -> Result<PathBuf> {
    let var = |name| std::env::var_os(name).filter(|value| !value.is_empty());
    let data = match (var("DEV_DATA_DIR"), var("XDG_DATA_HOME")) {
        (Some(dir), _) => PathBuf::from(dir),
        (None, Some(dir)) => PathBuf::from(dir).join("dev"),
        (None, None) => {
            PathBuf::from(var("HOME").context("HOME is not set")?).join(".local/share/dev")
        }
    };
    let existing = data
        .ancestors()
        .find_map(|dir| Some((dir, dir.canonicalize().ok()?)));
    Ok(match existing {
        Some((dir, resolved)) => resolved.join(data.strip_prefix(dir).unwrap_or(Path::new(""))),
        None => data,
    })
}

/// What `dev-context` says: what the context is, and what its creation added.
#[derive(Default, Clone)]
struct Marker {
    /// `owner/name`; absent from the contexts of `<clone>/.dev/` of old.
    repo: Option<String>,
    number: Option<u64>,
    base: Option<String>,
    /// The branch it made, which its removal deletes.
    branch: Option<String>,
    /// The branch its PR is of: another one checked out there is not the PR's.
    head: Option<String>,
    remote: Option<String>,
    /// `(remote, refspec)`
    fetch: Vec<(String, String)>,
    /// What the PR was last seen as: `OPEN`, `CLOSED` or `MERGED`.
    state: Option<String>,
    draft: Option<bool>,
    /// A review checkout, no context: detached at the PR's head, for its review alone.
    checkout: bool,
}

impl Marker {
    fn parse(text: &str) -> Self {
        let mut marker = Self::default();
        for line in text.lines() {
            match line.split_once(' ') {
                Some(("repo", repo)) => marker.repo = Some(repo.to_owned()),
                Some(("pr", number)) => marker.number = number.parse().ok(),
                Some(("base", base)) => marker.base = Some(base.to_owned()),
                Some(("branch", branch)) => marker.branch = Some(branch.to_owned()),
                Some(("head", head)) => marker.head = Some(head.to_owned()),
                Some(("remote", remote)) => marker.remote = Some(remote.to_owned()),
                Some(("state", state)) => marker.state = Some(state.to_owned()),
                Some(("draft", draft)) => marker.draft = draft.parse().ok(),
                Some(("checkout", checkout)) => marker.checkout = checkout == "true",
                Some(("fetch", rest)) => {
                    if let Some((remote, spec)) = rest.split_once(' ') {
                        marker.fetch.push((remote.to_owned(), spec.to_owned()));
                    }
                }
                _ => {}
            }
        }
        marker
    }

    fn text(&self) -> String {
        let mut text = String::new();
        let mut line = |key: &str, value: &dyn std::fmt::Display| {
            text.push_str(&format!("{key} {value}\n"));
        };
        if let Some(repo) = &self.repo {
            line("repo", repo);
        }
        if let Some(number) = &self.number {
            line("pr", number);
        }
        if let Some(base) = &self.base {
            line("base", base);
        }
        if let Some(branch) = &self.branch {
            line("branch", branch);
        }
        if let Some(head) = &self.head {
            line("head", head);
        }
        if let Some(remote) = &self.remote {
            line("remote", remote);
        }
        for (remote, spec) in &self.fetch {
            line("fetch", &format!("{remote} {spec}"));
        }
        if let Some(state) = &self.state {
            line("state", state);
        }
        if let Some(draft) = &self.draft {
            line("draft", draft);
        }
        if self.checkout {
            line("checkout", &true);
        }
        text
    }

    /// The branch the PR is of, as far as known: the one it was seen on, else
    /// the one made for it.
    fn pr_branch(&self) -> Option<&str> {
        self.head.as_deref().or(self.branch.as_deref())
    }

    /// Replaced at once: [`scan`] reads it meanwhile. A PR it did not have
    /// before is the PR of the branch checked out then.
    fn write(&self, admin: &Path) -> Result<()> {
        let mut marker = self.clone();
        if marker.number.is_some() && !marker.checkout {
            let before = std::fs::read_to_string(admin.join(MARKER))
                .ok()
                .map(|text| Self::parse(&text));
            let same = before.is_some_and(|before| before.number == marker.number);
            if !same {
                marker.head = checked_out_at(admin).or(marker.head);
            } else if marker.head.is_none() && marker.branch.is_none() {
                marker.head = checked_out_at(admin);
            }
        }
        let temporary = admin.join(format!("{MARKER}.tmp"));
        std::fs::write(&temporary, marker.text())?;
        Ok(std::fs::rename(&temporary, admin.join(MARKER))?)
    }

    /// Takes in what the PR was seen as; whether that changed anything.
    fn saw(&mut self, state: Option<&str>, draft: Option<bool>) -> bool {
        let before = (self.state.clone(), self.draft);
        if let Some(state) = state {
            self.state = Some(state.to_owned());
        }
        if draft.is_some() {
            self.draft = draft;
        }
        before != (self.state.clone(), self.draft)
    }

    /// Takes back what the context's creation added to the clone, as far as it can.
    async fn undo(&self, repo: &Repo) {
        let mut undone = Vec::new();
        if let Some(branch) = &self.branch {
            undone.push(repo.git(&["branch", "-D", "--", branch], &[]).await);
        }
        for (remote, spec) in &self.fetch {
            if self.remote.as_ref() == Some(remote) {
                continue;
            }
            let key = format!("remote.{remote}.fetch");
            undone.push(
                repo.git(&["config", "--fixed-value", "--unset", &key, spec], &[])
                    .await,
            );
            if let Some((_, stored)) = spec.split_once(':') {
                undone.push(repo.git(&["update-ref", "-d", stored], &[]).await);
            }
        }
        if let Some(remote) = &self.remote {
            let used = repo
                .git(&["config", "--get-regexp", r"^branch\..*\.remote$"], &[])
                .await
                .unwrap_or_default()
                .lines()
                .any(|line| {
                    line.split_once(' ')
                        .is_some_and(|(_, value)| value == remote)
                });
            if !used {
                undone.push(repo.git(&["remote", "remove", remote], &[]).await);
            }
        }
        for error in undone.into_iter().filter_map(Result::err) {
            tracing::warn!("cannot take back a context's setup: {error:#}");
        }
    }
}

/// A context, as its worktree's git dir describes it.
#[derive(Clone)]
pub struct Context {
    pub path: PathBuf,
    /// The worktree's git dir, `<clone>/worktrees/<id>`.
    admin: PathBuf,
    /// `owner/name`
    pub repo: String,
    pub number: Option<u64>,
    pub base: Option<String>,
    /// The branch checked out, unless detached.
    pub branch: Option<String>,
    /// Whether that branch is another than its PR's.
    apart: bool,
    marker: Marker,
}

/// The branch checked out in the worktree whose git dir is `admin`.
fn checked_out_at(admin: &Path) -> Option<String> {
    let head = std::fs::read_to_string(admin.join("HEAD")).ok()?;
    head.trim()
        .strip_prefix("ref: refs/heads/")
        .map(str::to_owned)
}

impl Context {
    /// The context whose worktree git dir is `admin`, if it is one.
    fn read(admin: &Path) -> Option<Self> {
        let marker = Marker::parse(&std::fs::read_to_string(admin.join(MARKER)).ok()?);
        let gitdir = std::fs::read_to_string(admin.join("gitdir")).ok()?;
        let path = Path::new(gitdir.trim()).parent()?.to_path_buf();
        let branch = checked_out_at(admin);
        // Another branch checked out there than its PR's has no PR of its own yet.
        let apart = match (marker.pr_branch(), &branch) {
            (Some(of_pr), Some(branch)) => of_pr != branch,
            _ => false,
        };
        Some(Self {
            path,
            admin: admin.to_path_buf(),
            repo: marker.repo.clone()?,
            number: marker.number.filter(|_| !apart),
            apart,
            base: marker.base.clone(),
            branch,
            marker,
        })
    }

    /// Its clone's git dir.
    fn clone_dir(&self) -> PathBuf {
        common_dir(&self.admin)
    }

    /// What its PR was last seen as: `OPEN`, `CLOSED` or `MERGED`.
    pub fn state(&self) -> Option<&str> {
        self.marker.state.as_deref().filter(|_| !self.apart)
    }

    pub fn draft(&self) -> Option<bool> {
        self.marker.draft.filter(|_| !self.apart)
    }

    /// Whether it is a review checkout rather than a context.
    pub fn checkout(&self) -> bool {
        self.marker.checkout
    }

    fn kind(&self) -> &'static str {
        if self.number.is_some() {
            "pr"
        } else {
            "branch"
        }
    }

    /// What `dev/context/open` answers, and `dev/contexts` starts its entry with.
    fn entry(&self) -> Value {
        let mut entry = json!({
            "kind": self.kind(),
            "path": self.path,
            "repo": self.repo,
            "branch": self.branch,
        });
        if let Some(number) = self.number {
            entry["number"] = number.into();
        }
        if let Some(base) = &self.base {
            entry["base"] = base.as_str().into();
        }
        if self.number.is_some() {
            if let Some(state) = &self.marker.state {
                entry["state"] = state.as_str().into();
            }
            if let Some(draft) = self.marker.draft {
                entry["draft"] = draft.into();
            }
        }
        entry
    }

    /// Keeps in its marker what its PR was seen as; whether that changed it.
    fn saw(&self, state: Option<&str>, draft: Option<bool>) -> bool {
        self.keep(|marker| marker.saw(state, draft))
    }

    /// Takes in the branch GitHub has as the base of its PR, which changes
    /// when the PR under it in a stack is merged; whether that changed it.
    fn based(&self, base: &str) -> bool {
        self.keep(|marker| {
            let changed = marker.base.as_deref() != Some(base);
            marker.base = Some(base.to_owned());
            changed
        })
    }

    /// Applies `change` to its marker and writes it, if it changes anything
    /// in it and in the one on disk; whether it did.
    fn keep(&self, change: impl Fn(&mut Marker) -> bool) -> bool {
        if !change(&mut self.marker.clone()) {
            return false;
        }
        // Read again: what was read before may be stale.
        let Some(mut marker) = std::fs::read_to_string(self.admin.join(MARKER))
            .ok()
            .map(|text| Marker::parse(&text))
        else {
            return false;
        };
        if marker.number != self.number || !change(&mut marker) {
            return false;
        }
        match marker.write(&self.admin) {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(
                    "cannot keep the PR state of {}: {error:#}",
                    self.path.display()
                );
                false
            }
        }
    }
}

/// Marks the worktree at `path`, made on `branch` for a session, as a branch
/// context of `repo` built on `base`: its PR is then made and followed as any
/// branch context's.
pub async fn mark(path: &Path, repo: &str, base: Option<&str>, branch: &str) -> Result<()> {
    let admin = Repo::open(path).await?.git_dir().to_path_buf();
    let marker = Marker {
        repo: Some(repo.to_owned()),
        base: base.map(str::to_owned),
        branch: Some(branch.to_owned()),
        ..Marker::default()
    };
    marker.write(&admin)
}

/// The common git dir of the worktree whose own git dir is `admin`.
fn common_dir(admin: &Path) -> PathBuf {
    admin
        .parent()
        .and_then(Path::parent)
        .unwrap_or(admin)
        .to_path_buf()
}

/// The context at `root` or around it, if `root` is in one: no git run.
pub fn of(root: &Path) -> Option<Context> {
    let dot_git = root
        .ancestors()
        .map(|dir| dir.join(".git"))
        .find(|dot_git| dot_git.exists())?;
    let link = std::fs::read_to_string(&dot_git).ok()?;
    let admin = PathBuf::from(link.trim().strip_prefix("gitdir: ")?);
    Context::read(&admin).filter(|context| Some(context.path.as_path()) == dot_git.parent())
}

/// The contexts on disk, their worktree included, by repository then PR number
/// then branch: no git run.
pub fn scan(data: &Path) -> Vec<Context> {
    let mut contexts = worktrees(data);
    contexts.retain(|context| !context.checkout());
    contexts
}

/// The review checkouts on disk.
pub fn checkouts(data: &Path) -> Vec<Context> {
    let mut checkouts = worktrees(data);
    checkouts.retain(Context::checkout);
    checkouts
}

/// The worktrees of the clones with a marker, contexts and review checkouts.
fn worktrees(data: &Path) -> Vec<Context> {
    let dirs = |dir: &Path| -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|entry| entry.file_type().is_ok_and(|t| t.is_dir()))
                    .map(|entry| entry.path())
                    .collect()
            })
            .unwrap_or_default()
    };
    let mut contexts: Vec<Context> = dirs(&data.join(REPOS))
        .iter()
        .flat_map(|owner| dirs(owner))
        .flat_map(|clone| dirs(&clone.join("worktrees")))
        .filter_map(|admin| Context::read(&admin))
        .filter(|context| context.path.join(".git").exists())
        .collect();
    contexts.sort_by(|a, b| {
        (
            a.repo.to_lowercase(),
            a.number.is_none(),
            a.number,
            &a.branch,
        )
            .cmp(&(
                b.repo.to_lowercase(),
                b.number.is_none(),
                b.number,
                &b.branch,
            ))
    });
    contexts
}

/// `owner/name`, checked to be one: it makes paths.
pub fn repo_name(repo: &str) -> Result<(&str, &str), RpcError> {
    let invalid = || {
        RpcError::invalid_params(format!(
            "{repo} is not a GitHub repository: give it as owner/name"
        ))
    };
    let (owner, name) = repo.split_once('/').ok_or_else(invalid)?;
    let valid = |part: &str, extra: &[u8]| {
        !part.is_empty()
            && !part.starts_with('.')
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || extra.contains(&b))
    };
    if !valid(owner, b"") || !valid(name, b"_.") {
        return Err(invalid());
    }
    Ok((owner, name))
}

/// `owner/name#123`, or a PR's URL: `https://github.com/owner/name/pull/123`.
fn reference(text: &str) -> Result<(String, u64), RpcError> {
    let text = text.trim();
    let invalid = || {
        RpcError::invalid_params(format!(
            "{text} is no PR reference: give owner/name#123 or the PR's URL"
        ))
    };
    let (repo, number) = match text.split_once('#') {
        Some((repo, number)) if !repo.contains("://") => (repo.to_owned(), number),
        _ => {
            let rest = text
                .split_once("://")
                .map_or(text, |(_, rest)| rest)
                .split(['?', '#'])
                .next()
                .unwrap_or_default();
            match rest.split('/').collect::<Vec<_>>()[..] {
                [_host, owner, name, "pull" | "pulls", number, ..] => {
                    (format!("{owner}/{name}"), number)
                }
                _ => return Err(invalid()),
            }
        }
    };
    repo_name(&repo)?;
    let number = number.parse().map_err(|_| invalid())?;
    Ok((repo, number))
}

/// A branch as one path component, never `pr-<digits>` (a PR context's name).
fn escape(branch: &str) -> String {
    let escaped = branch.replace('%', "%25").replace('/', "%2F");
    match escaped.strip_prefix("pr-") {
        Some(rest) if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) => {
            format!("pr%2D{rest}")
        }
        _ => escaped,
    }
}

/// Serializes the requests that change a clone, or make it.
async fn lock(dir: &Path) -> OwnedMutexGuard<()> {
    static LOCKS: LazyLock<Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>> =
        LazyLock::new(Mutex::default);
    let lock = LOCKS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entry(dir.to_path_buf())
        .or_default()
        .clone();
    lock.lock_owned().await
}

fn utf8(path: &Path) -> Result<&str> {
    path.to_str()
        .with_context(|| format!("{} is not a UTF-8 path", path.display()))
}

/// A PR, as `{repo, number}` or `{ref}`, or a branch of a repository whose PR
/// does not exist yet, as `{repo, branch, base?}`.
#[derive(Deserialize, Default)]
pub struct Target {
    repo: Option<String>,
    number: Option<u64>,
    /// `owner/name#123`, or a PR's URL.
    #[serde(rename = "ref")]
    reference: Option<String>,
    branch: Option<String>,
    base: Option<String>,
    /// For a new branch: the commit it starts at, in place of its base's head
    /// on GitHub.
    start: Option<String>,
    /// With `start`: a git bundle that holds it, in base64, for a commit that
    /// is on another host alone.
    bundle: Option<String>,
}

/// Where a new branch starts when not at its base's head on GitHub.
pub struct Start {
    pub commit: String,
    /// A bundle that holds the commit.
    pub bundle: Option<Vec<u8>>,
}

/// What a [`Target`] names.
pub enum Wanted {
    Pr {
        repo: String,
        number: u64,
    },
    Branch {
        repo: String,
        branch: String,
        base: Option<String>,
        start: Option<Start>,
    },
}

impl Target {
    pub fn is_empty(&self) -> bool {
        self.repo.is_none()
            && self.number.is_none()
            && self.reference.is_none()
            && self.branch.is_none()
            && self.base.is_none()
    }

    pub fn wanted(self) -> Result<Wanted, RpcError> {
        match self {
            Target {
                reference: Some(text),
                repo: None,
                number: None,
                branch: None,
                base: None,
                start: None,
                bundle: None,
            } => {
                let (repo, number) = reference(&text)?;
                Ok(Wanted::Pr { repo, number })
            }
            Target {
                repo: Some(repo),
                number: Some(number),
                reference: None,
                branch: None,
                base: None,
                start: None,
                bundle: None,
            } => {
                repo_name(&repo)?;
                Ok(Wanted::Pr { repo, number })
            }
            Target {
                repo: Some(repo),
                branch: Some(branch),
                base,
                start,
                bundle,
                reference: None,
                number: None,
            } => {
                repo_name(&repo)?;
                let start = match start {
                    Some(commit) => {
                        if commit.len() != 40 || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
                            return Err(RpcError::invalid_params("start must be a full commit id"));
                        }
                        let bundle = bundle
                            .map(|bundle| BASE64_STANDARD.decode(bundle))
                            .transpose()
                            .map_err(|_| RpcError::invalid_params("bundle must be base64"))?;
                        Some(Start { commit, bundle })
                    }
                    None if bundle.is_some() => {
                        return Err(RpcError::invalid_params("a bundle goes with start"));
                    }
                    None => None,
                };
                Ok(Wanted::Branch {
                    repo,
                    branch,
                    base,
                    start,
                })
            }
            _ => Err(RpcError::invalid_params(
                "give a PR as {repo, number} or {ref}, or a branch as {repo, branch, base?, start?}",
            )),
        }
    }
}

/// What `dev/context/open` is asked for.
#[derive(Deserialize)]
pub struct Open {
    #[serde(flatten)]
    target: Target,
    /// The workspace to add it to (its name, or its home or a tree's path),
    /// rather than opening it standalone.
    workspace: Option<String>,
}

/// `dev/context/open`: the context of a PR, or of a branch of a repository whose
/// PR does not exist yet, made unless it exists; with `workspace`, what
/// `dev/workspace/addTree` does instead. `outbox` hears how a clone goes, if
/// one is needed.
pub async fn open(daemon: &Daemon, outbox: &Outbox, open: Open) -> Result<Value, RpcError> {
    if let Some(workspace) = open.workspace {
        let workspace = daemon
            .workspaces
            .find(&workspace)
            .ok_or_else(|| RpcError::new(format!("there is no workspace {workspace}")))?;
        return crate::workspaces::trees::add(daemon, outbox, &workspace.home, open.target, None)
            .await;
    }
    let context = match open.target.wanted()? {
        Wanted::Pr { repo, number } => open_pr(daemon, outbox, &repo, number, None, None).await,
        Wanted::Branch {
            repo,
            branch,
            base,
            start,
        } => {
            let base = base.as_deref();
            open_branch(daemon, outbox, &repo, &branch, base, start.as_ref(), None).await
        }
    }?;
    poll::contexts_changed(daemon);
    Ok(context.entry())
}

pub fn same_repo(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

/// The PR `number` of `repo` as GitHub has it.
pub async fn view(daemon: &Daemon, repo: &str, number: u64) -> Result<PullRequest, RpcError> {
    repo_name(repo)?;
    Gh::new(&daemon.data, Some(repo))
        .json(&["pr", "view", &number.to_string(), "--json", VIEWED])
        .await
}

/// The context of PR `number` of `repo`, made at `at` (else its place under
/// `worktrees/`) unless the PR has one already, wherever it is. `viewed` is the
/// PR if it was looked up already.
pub async fn open_pr(
    daemon: &Daemon,
    outbox: &Outbox,
    repo: &str,
    number: u64,
    at: Option<&Path>,
    viewed: Option<PullRequest>,
) -> Result<Context, RpcError> {
    repo_name(repo)?;
    let opened = |data: &Path| {
        scan(data)
            .into_iter()
            .find(|c| same_repo(&c.repo, repo) && c.number == Some(number))
    };
    if let Some(context) = opened(&daemon.data) {
        return Ok(context);
    }
    let pr = match viewed {
        Some(pr) => pr,
        None => view(daemon, repo, number).await?,
    };
    let clone = clone::ensure(daemon, Some(outbox), repo).await?;
    let _lock = lock(&clone.dir).await;
    if let Some(context) = opened(&daemon.data) {
        return Ok(context);
    }
    let repo = Repo::at(&clone.dir);
    let path = match at {
        Some(at) => at.to_path_buf(),
        None => clone.worktrees(&daemon.data).join(format!("pr-{number}")),
    };
    prune(&repo, &path).await?;
    let base = base_remote(&repo).await?;
    let head = head(&repo, &base, number, &pr).await?;
    let branch = branch(&repo, number, &pr, &head).await?;
    if let Some(mut context) = checked_out(&daemon.data, &clone.name, &branch) {
        // A branch context whose PR now exists: it becomes that PR's.
        context.marker.number = Some(number);
        context.marker.base = Some(pr.base_ref_name.clone());
        context.marker.saw(pr.state.as_deref(), pr.is_draft);
        context.marker.write(&context.admin)?;
        let context = Context::read(&context.admin).context("the context just updated")?;
        return Ok(context);
    }
    let mut marker = Marker {
        repo: Some(clone.name.clone()),
        number: Some(number),
        base: Some(pr.base_ref_name.clone()),
        state: pr.state.clone(),
        draft: pr.is_draft,
        ..Marker::default()
    };
    let made = create(&repo, &base, &head, &pr, &branch, &path, &mut marker).await;
    let context = finish(&repo, &path, made, &marker).await?;
    tracing::info!(
        "opened the context of {}#{number} at {}",
        clone.name,
        path.display()
    );
    Ok(context)
}

/// The context of the clone `repo` that has `branch` checked out.
fn checked_out(data: &Path, repo: &str, branch: &str) -> Option<Context> {
    scan(data)
        .into_iter()
        .find(|c| same_repo(&c.repo, repo) && c.branch.as_deref() == Some(branch))
}

/// Prunes the worktree git knows at `path` if its directory is gone.
async fn prune(repo: &Repo, path: &Path) -> Result<(), RpcError> {
    if !path.exists() {
        repo.git(&["worktree", "prune"], &[]).await?;
    } else if !path.join(".git").exists() {
        return Err(RpcError::new(format!(
            "{} is in the way of the context: remove it",
            path.display()
        )));
    }
    Ok(())
}

/// The context made at `path`, or what its making left taken back.
async fn finish(
    repo: &Repo,
    path: &Path,
    made: Result<()>,
    marker: &Marker,
) -> Result<Context, RpcError> {
    let made = match made {
        Ok(()) => of(path).context("the context just made cannot be read"),
        Err(error) => Err(error),
    };
    match made {
        Ok(context) => Ok(context),
        Err(error) => {
            let target = path.to_string_lossy();
            if path.exists()
                && repo
                    .git(&["worktree", "remove", "--force", &target], &[])
                    .await
                    .is_ok()
            {
                tracing::info!("removed the context {} left half made", path.display());
            }
            marker.undo(repo).await;
            Err(error.into())
        }
    }
}

/// The context of `branch` of `repo`, made at `at` (else its place under
/// `worktrees/`) unless a context has it checked out already.
pub async fn open_branch(
    daemon: &Daemon,
    outbox: &Outbox,
    repo: &str,
    branch: &str,
    base: Option<&str>,
    from: Option<&Start>,
    at: Option<&Path>,
) -> Result<Context, RpcError> {
    repo_name(repo)?;
    if let Some(context) = checked_out(&daemon.data, repo, branch) {
        return Ok(context);
    }
    let clone = clone::ensure(daemon, Some(outbox), repo).await?;
    let _lock = lock(&clone.dir).await;
    if let Some(context) = checked_out(&daemon.data, &clone.name, branch) {
        return Ok(context);
    }
    let repo = Repo::at(&clone.dir);
    let valid = repo
        .git(&["check-ref-format", "--branch", branch], &[])
        .await;
    if valid.is_err() || branch.starts_with('-') {
        return Err(RpcError::invalid_params(format!(
            "{branch} is not a valid branch name"
        )));
    }
    let base = match base {
        Some(base) => base.to_owned(),
        None => clone.default_branch().await?,
    };
    let path = match at {
        Some(at) => at.to_path_buf(),
        None => clone.worktrees(&daemon.data).join(escape(branch)),
    };
    prune(&repo, &path).await?;
    let mut marker = Marker {
        repo: Some(clone.name.clone()),
        base: Some(base.clone()),
        ..Marker::default()
    };
    let made = start(&repo, branch, &base, from, &path, &mut marker).await;
    let context = finish(&repo, &path, made, &marker).await?;
    tracing::info!(
        "opened the context of {}:{branch} at {}",
        clone.name,
        path.display()
    );
    Ok(context)
}

/// Makes the worktree of a new branch `branch` of the clone `repo`: from the
/// remote branch of that name if there is one, else from the commit `from`,
/// else from `base`. The branch pushes to `origin` under its own name, and its
/// review is against `base`.
async fn start(
    repo: &Repo,
    branch: &str,
    base: &str,
    from: Option<&Start>,
    path: &Path,
    marker: &mut Marker,
) -> Result<()> {
    let base_spec = format!("+refs/heads/{base}:refs/remotes/origin/{base}");
    let head = format!("refs/heads/{branch}");
    let specs = [base_spec.as_str()];
    let list = ["ls-remote", "--heads", "origin", &head];
    let (fetched, listed) = tokio::join!(fetch(repo, "origin", &specs), repo.git(&list, &[]));
    fetched.with_context(|| format!("cannot fetch the base branch {base}"))?;
    let pushed = !listed?.trim().is_empty();
    let start = if pushed {
        let spec = format!("+{head}:refs/remotes/origin/{branch}");
        fetch(repo, "origin", &[&spec]).await?;
        format!("refs/remotes/origin/{branch}")
    } else if let Some(from) = from {
        let kept = format!("refs/dev/start/{}", &from.commit[..12]);
        take(repo, from, "HEAD", &kept).await?;
        from.commit.clone()
    } else {
        format!("refs/remotes/origin/{base}")
    };
    if repo
        .git(&["rev-parse", "--verify", "-q", &head], &[])
        .await
        .is_err()
    {
        repo.git(&["branch", "--no-track", branch, &start], &[])
            .await?;
        marker.branch = Some(branch.to_owned());
    }
    add_worktree(repo, path, branch).await?;
    let set = |field: &'static str, value: String| {
        let key = format!("branch.{branch}.{field}");
        async move { repo.git(&["config", &key, &value], &[]).await }
    };
    set("remote", "origin".to_owned()).await?;
    set("merge", head.clone()).await?;
    set("gh-merge-base", base.to_owned()).await?;
    marker.write(Repo::open(path).await?.git_dir())?;
    Ok(())
}

/// Makes sure the clone `repo` holds the commit of `from`, taking it from its
/// bundle when it has one, where it is named `name`, and keeps it at the ref
/// `kept`. A bundle leaves out what its host knew GitHub to have, so what is
/// missing of that is fetched once.
pub async fn take(repo: &Repo, from: &Start, name: &str, kept: &str) -> Result<()> {
    let commit = format!("{}^{{commit}}", from.commit);
    let has = async || repo.git(&["cat-file", "-e", &commit], &[]).await.is_ok();
    let all = ["+refs/heads/*:refs/remotes/origin/*"];
    if !has().await {
        match &from.bundle {
            Some(bundle) => {
                let file = repo
                    .git_dir()
                    .join(format!("dev-start-{}.bundle", &from.commit[..12]));
                std::fs::write(&file, bundle)?;
                let spec = format!("+{name}:{kept}");
                let unbundle = async || fetch(repo, utf8(&file)?, &[&spec]).await;
                let mut taken = unbundle().await;
                if taken.is_err() {
                    fetch(repo, "origin", &all).await?;
                    taken = unbundle().await;
                }
                let _ = std::fs::remove_file(&file);
                taken.context("cannot take the commits sent along")?;
                anyhow::ensure!(has().await, "what was sent along does not hold the commit");
            }
            None => {
                fetch(repo, "origin", &all).await?;
                if !has().await {
                    bail!(
                        "the commit {} is not on GitHub: push it, or send it along",
                        &from.commit[..12]
                    );
                }
            }
        }
    }
    repo.git(&["update-ref", kept, &from.commit], &[]).await?;
    Ok(())
}

async fn add_worktree(repo: &Repo, path: &Path, branch: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    repo.git(&["worktree", "add", "-q", utf8(path)?, branch], &[])
        .await?;
    Ok(())
}

async fn fetch(repo: &Repo, remote: &str, specs: &[&str]) -> Result<String> {
    let mut args = vec!["fetch", "-q", "--no-tags", "--no-write-fetch-head", remote];
    args.extend(specs);
    repo.git(&args, &[]).await
}

async fn create(
    repo: &Repo,
    base: &Remote,
    head: &Head,
    pr: &PullRequest,
    branch: &str,
    path: &Path,
    marker: &mut Marker,
) -> Result<()> {
    if let Some(url) = &head.add {
        let tracked = pr.head_ref_name.as_str();
        repo.git(
            &[
                "remote",
                "add",
                "--no-tags",
                "-t",
                tracked,
                &head.remote,
                url,
            ],
            &[],
        )
        .await?;
        marker.remote = Some(head.remote.clone());
    }
    let (stored, added) = tracking(repo, &head.remote, &head.src, &head.fallback).await?;
    marker
        .fetch
        .extend(added.map(|spec| (head.remote.clone(), spec)));
    let base_src = format!("refs/heads/{}", pr.base_ref_name);
    let base_fallback = format!("refs/remotes/{}/{}", base.name, pr.base_ref_name);
    let (base_stored, added) = tracking(repo, &base.name, &base_src, &base_fallback).await?;
    marker
        .fetch
        .extend(added.map(|spec| (base.name.clone(), spec)));

    let head_spec = format!("+{}:{stored}", head.src);
    let base_spec = format!("+{base_src}:{base_stored}");
    if head.remote == base.name {
        fetch(repo, &base.name, &[&head_spec, &base_spec]).await?;
    } else {
        let (head_specs, base_specs) = ([head_spec.as_str()], [base_spec.as_str()]);
        tokio::try_join!(
            fetch(repo, &head.remote, &head_specs),
            fetch(repo, &base.name, &base_specs)
        )?;
    }

    let full = format!("refs/heads/{branch}");
    match repo.git(&["rev-parse", "--verify", "-q", &full], &[]).await {
        Ok(old) => {
            let old = old.trim();
            let behind = repo
                .git(&["merge-base", "--is-ancestor", old, &stored], &[])
                .await
                .is_ok();
            if behind {
                repo.git(&["update-ref", &full, &stored, old], &[]).await?;
            }
        }
        Err(_) => {
            repo.git(&["branch", "--no-track", branch, &stored], &[])
                .await?;
            marker.branch = Some(branch.to_owned());
        }
    }
    add_worktree(repo, path, branch).await?;
    let set = |field: &'static str, value: String| {
        let key = format!("branch.{branch}.{field}");
        async move { repo.git(&["config", &key, &value], &[]).await }
    };
    set("remote", head.remote.clone()).await?;
    if head.push_remote {
        set("pushRemote", head.remote.clone()).await?;
    }
    set("merge", head.src.clone()).await?;
    set("gh-merge-base", pr.base_ref_name.clone()).await?;
    marker.write(Repo::open(path).await?.git_dir())?;
    Ok(())
}

/// The review checkout of PR `number` of `repo` (`pr` as GitHub has it): a
/// worktree detached at its head at `checkouts/<owner>/<name>/pr-<n>`, for its
/// review alone. Made unless it exists; one that exists is moved to the PR's
/// head as fetched now, unless it holds changes.
pub async fn review_checkout(
    daemon: &Daemon,
    outbox: &Outbox,
    repo: &str,
    number: u64,
    pr: &PullRequest,
) -> Result<PathBuf, RpcError> {
    let clone = clone::ensure(daemon, Some(outbox), repo).await?;
    let _lock = lock(&clone.dir).await;
    let git = Repo::at(&clone.dir);
    let path = daemon
        .data
        .join(CHECKOUTS)
        .join(&clone.name)
        .join(format!("pr-{number}"));
    let remote = base_remote(&git).await?;
    // The base repository has every PR's head, from a fork too.
    let head = format!("refs/remotes/{}/pull/{number}", remote.name);
    let base_src = format!("refs/heads/{}", pr.base_ref_name);
    let base = stored(&git, &remote.name, &base_src)
        .await
        .unwrap_or_else(|| format!("refs/remotes/{}/{}", remote.name, pr.base_ref_name));
    let head_spec = format!("+refs/pull/{number}/head:{head}");
    let base_spec = format!("+{base_src}:{base}");
    fetch(&git, &remote.name, &[&head_spec, &base_spec]).await?;
    if path.join(".git").exists() {
        let dirty = status(&path).await.map_or(true, |status| status.dirty);
        if !dirty {
            Repo::at(&path)
                .git(&["checkout", "-q", "--detach", &head], &[])
                .await?;
        }
        return Ok(path);
    }
    prune(&git, &path).await?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(anyhow::Error::from)?;
    }
    git.git(
        &["worktree", "add", "-q", "--detach", utf8(&path)?, &head],
        &[],
    )
    .await?;
    let marker = Marker {
        repo: Some(clone.name.clone()),
        number: Some(number),
        base: Some(pr.base_ref_name.clone()),
        state: pr.state.clone(),
        draft: pr.is_draft,
        checkout: true,
        ..Marker::default()
    };
    let made = async { marker.write(Repo::open(&path).await?.git_dir()) }.await;
    if let Err(error) = made {
        let _ = git
            .git(&["worktree", "remove", "--force", utf8(&path)?], &[])
            .await;
        return Err(error.into());
    }
    tracing::info!(
        "made the review checkout of {}#{number} at {}",
        clone.name,
        path.display()
    );
    Ok(path)
}

/// `dev/pr/release`: removes the review checkout at `path`, refusing to lose
/// changes or an unsubmitted review there unless `force`.
pub async fn release_checkout(
    daemon: &Daemon,
    path: &Path,
    force: bool,
) -> Result<Value, RpcError> {
    let checkout = of(path)
        .filter(|c| c.path == path && c.checkout())
        .ok_or_else(|| {
            RpcError::new(format!("there is no review checkout at {}", path.display()))
        })?;
    let clone = checkout.clone_dir();
    let _lock = lock(&clone).await;
    if !force {
        let dirty = status(path).await.is_ok_and(|status| status.dirty);
        let why = dirty
            .then(|| "it has changes".to_owned())
            .or_else(|| held(daemon, path));
        if let Some(why) = why {
            return Err(RpcError::new(format!(
                "the review checkout at {} is kept: {why}; release it with force to lose that",
                path.display()
            )));
        }
    }
    drop_checkout(&Repo::at(&clone), path).await?;
    release(daemon, path);
    Ok(json!({}))
}

async fn drop_checkout(clone: &Repo, path: &Path) -> Result<()> {
    clone
        .git(&["worktree", "remove", "--force", utf8(path)?], &[])
        .await?;
    tracing::info!("removed the review checkout at {}", path.display());
    Ok(())
}

#[derive(Deserialize)]
pub struct CreatePr {
    title: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    confirm: bool,
}

#[derive(Deserialize)]
struct Created {
    number: u64,
    html_url: String,
}

/// `dev/context/createPr`: pushes the branch of the branch context at `root` to
/// `origin` and opens a draft PR of it against its base; the context, its path
/// and its conversation become the PR's. Without `confirm`, nothing.
/// `dev/pr/ready`: marks a PR ready for review, or a draft again: the PR
/// `number` of `repo` when given, else that of the context or branch at `root`.
pub async fn ready(
    daemon: &Daemon,
    root: &Path,
    pr: (Option<u64>, Option<String>),
    ready: bool,
    confirm: bool,
) -> Result<Value, RpcError> {
    if !confirm {
        return Err(RpcError::new(
            "marking a PR ready for review, or a draft again, changes it on GitHub: ask the user, then send confirm: true",
        ));
    }
    let context = of(root);
    let (number, repo) = pr;
    let number = match number {
        Some(number) => number,
        None => comments::pr_number(root).await?,
    };
    let repo = repo.or_else(|| context.as_ref().map(|context| context.repo.clone()));
    let number_text = number.to_string();
    let mut args = vec!["pr", "ready", number_text.as_str()];
    if !ready {
        args.push("--undo");
    }
    Gh::new(root, repo.as_deref()).text(&args).await?;
    if let Some(context) = context
        && context.number == Some(number)
        && context.saw(None, Some(!ready))
    {
        poll::contexts_changed(daemon);
    }
    Ok(json!({ "draft": !ready, "number": number }))
}

pub async fn create_pr(daemon: &Daemon, root: &Path, create: CreatePr) -> Result<Value, RpcError> {
    if !create.confirm {
        return Err(RpcError::new(
            "creating the PR pushes the branch and opens a draft PR on GitHub: ask the user, then send confirm: true",
        ));
    }
    let title = create.title.trim();
    if title.is_empty() {
        return Err(RpcError::invalid_params("the PR needs a title"));
    }
    let context =
        of(root).ok_or_else(|| RpcError::new(format!("{} is not a context", root.display())))?;
    if let Some(number) = context.number {
        return Err(RpcError::new(format!(
            "this context is PR #{number} already"
        )));
    }
    let branch = context
        .branch
        .clone()
        .ok_or_else(|| RpcError::new("HEAD is not on a branch: there is nothing to push"))?;
    let clone = Repo::at(&context.clone_dir());
    let _lock = lock(&context.clone_dir()).await;
    let base = match &context.base {
        Some(base) => base.clone(),
        None => clone::default_branch(&clone).await?,
    };
    let spec = format!("refs/heads/{branch}:refs/heads/{branch}");
    Repo::at(&context.path)
        .git(&["push", "-q", "origin", &spec], &[])
        .await
        .map_err(|error| RpcError::new(format!("nothing was created: {error:#}")))?;
    let endpoint = format!("repos/{}/pulls", context.repo);
    let request = json!({
        "title": title,
        "body": create.body,
        "head": branch,
        "base": base,
        "draft": true,
    });
    let created: Created = Gh::new(&context.path, Some(&context.repo))
        .send(
            &["api", "--method", "POST", &endpoint, "--input", "-"],
            &request,
        )
        .await
        .map_err(|error| {
            RpcError::new(format!(
                "{branch} was pushed, but the PR was not created: {}",
                error.message
            ))
        })?;
    let mut marker = context.marker.clone();
    marker.number = Some(created.number);
    marker.base = Some(base);
    marker.state = Some("OPEN".to_owned());
    marker.draft = Some(true);
    marker.write(&context.admin).map_err(|error| {
        RpcError::new(format!(
            "PR #{} was created ({}), but this context does not know it: {error:#}",
            created.number, created.html_url
        ))
    })?;
    tracing::info!(
        "created {}#{} from the context at {}",
        context.repo,
        created.number,
        context.path.display()
    );
    poll::contexts_changed(daemon);
    poll::refetch_soon(daemon);
    Ok(json!({ "number": created.number, "url": created.html_url, "path": context.path }))
}

/// `dev/context/remove`: removes the context at `root`, what its creation added
/// and what the daemon holds for it, refusing to lose uncommitted or unpushed
/// work, a running turn or an unsubmitted review unless `force`. A context of
/// `<clone>/.dev/` of old is removed the same way.
pub async fn remove(daemon: &Daemon, root: &Path, force: bool) -> Result<Value, RpcError> {
    let not_one = || RpcError::new(format!("there is no context at {}", root.display()));
    let repo = Repo::open(root).await.map_err(|_| not_one())?;
    let admin = repo.git_dir().to_path_buf();
    let marker = std::fs::read_to_string(admin.join(MARKER)).map_err(|_| not_one())?;
    let marker = Marker::parse(&marker);
    let path = match std::fs::read_to_string(admin.join("gitdir")) {
        Ok(gitdir) => Path::new(gitdir.trim())
            .parent()
            .map(Path::to_path_buf)
            .ok_or_else(not_one)?,
        Err(_) => return Err(not_one()),
    };
    let clone = common_dir(&admin);
    let _lock = lock(&clone).await;
    if !force {
        let why = status(&path).await?.unsafe_to_remove();
        if let Some(why) = why.or_else(|| held(daemon, &path)) {
            return Err(RpcError::new(format!(
                "the context at {} is kept: {why}; remove it with force to lose that",
                path.display()
            )));
        }
    }
    drop_context(&Repo::at(&clone), &path, &marker, force).await?;
    release(daemon, &path);
    poll::contexts_changed(daemon);
    Ok(json!({}))
}

/// What the daemon holds for the context at `path` that its removal would lose.
pub fn held(daemon: &Daemon, path: &Path) -> Option<String> {
    if daemon.running_under(path).is_some() {
        return Some("an agent turn is running in it".to_owned());
    }
    daemon
        .stored_under(path)
        .iter()
        .find_map(|dir| comments::unsent(dir))
}

/// Ends what the daemon holds for the context at `path`, which is gone.
pub fn release(daemon: &Daemon, path: &Path) {
    daemon.forget(path);
    comments::forget(path);
    review::forget(path);
    daemon.github.forget(path);
}

async fn drop_context(clone: &Repo, path: &Path, marker: &Marker, force: bool) -> Result<()> {
    let dev_refs = Repo::open(path).await?.dev_ref("");
    let target = utf8(path)?;
    let mut args = vec!["worktree", "remove"];
    if force {
        args.push("--force");
    }
    args.push(target);
    if let Err(error) = clone.git(&args, &[]).await {
        // A git command still at work for this worktree (a snapshot, a count)
        // wrote in its administrative directory while git deleted it: the work
        // tree is gone by then, and a prune takes what is left.
        if !format!("{error:#}").contains("Directory not empty") {
            return Err(error);
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        if path.exists() {
            clone.git(&args, &[]).await?;
        } else {
            clone.git(&["worktree", "prune"], &[]).await?;
        }
    }
    marker.undo(clone).await;
    // The daemon's own refs of that worktree, which a new one of that name would inherit.
    if dev_refs != "refs/dev/" {
        let refs = clone
            .git(
                &["for-each-ref", "--format=delete %(refname)", &dev_refs],
                &[],
            )
            .await?;
        if !refs.is_empty() {
            clone
                .git_stdin(&["update-ref", "--stdin"], refs.as_bytes())
                .await?;
        }
    }
    tracing::info!("removed the context at {}", path.display());
    Ok(())
}

/// What GitHub says of the PRs `numbers` of `repo`, in one query: under
/// `pr<number>` each, its `state`, `isDraft` and `headRefOid`.
pub async fn seen(daemon: &Daemon, repo: &str, numbers: &[u64]) -> Result<Value, RpcError> {
    let (owner, name) = repo_name(repo)?;
    let fields: String = numbers
        .iter()
        .map(|n| format!("pr{n}: pullRequest(number: {n}) {{ state isDraft headRefOid }} "))
        .collect();
    let query = format!(
        "query=query($owner: String!, $name: String!) {{ repository(owner: $owner, name: $name) {{ {fields}}} }}"
    );
    let (owner, name) = (format!("owner={owner}"), format!("name={name}"));
    let answer: Value = Gh::new(&daemon.data, None)
        .json(&["api", "graphql", "-F", &owner, "-F", &name, "-f", &query])
        .await?;
    Ok(answer["data"]["repository"].clone())
}

/// `dev/context/sweep`: removes the contexts of merged or closed PRs that hold
/// no work of their own, with one `gh` query per repository; tells why the
/// others are kept. Branch contexts, whose PR does not exist, are left alone.
pub async fn sweep(daemon: &Daemon) -> Result<Value, RpcError> {
    let mut by_repo: BTreeMap<String, Vec<(u64, Context)>> = BTreeMap::new();
    for context in scan(&daemon.data) {
        if let Some(number) = context.number {
            by_repo
                .entry(context.repo.clone())
                .or_default()
                .push((number, context));
        }
    }
    let mut removed = Vec::new();
    let mut kept = Vec::new();
    for (repo, contexts) in by_repo {
        let numbers: Vec<u64> = contexts.iter().map(|(n, _)| *n).collect();
        let seen = seen(daemon, &repo, &numbers).await?;
        let Some(first) = contexts.first() else {
            continue;
        };
        let clone = first.1.clone_dir();
        let _lock = lock(&clone).await;
        for (number, context) in contexts {
            let entry = |reason: Option<String>| {
                let mut entry = json!({ "repo": repo, "number": number, "path": context.path });
                if let Some(reason) = reason {
                    entry["reason"] = reason.into();
                }
                entry
            };
            let pr = &seen[format!("pr{number}")];
            context.saw(pr["state"].as_str(), pr["isDraft"].as_bool());
            let state = pr["state"].as_str().unwrap_or_default();
            if !matches!(state, "MERGED" | "CLOSED") {
                let reason = if state.is_empty() {
                    "unknown to GitHub"
                } else {
                    "open"
                };
                kept.push(entry(Some(reason.to_owned())));
                continue;
            }
            let why = match status(&context.path).await {
                // What GitHub has is all there is, whatever the local refs say.
                Ok(status)
                    if status.head.as_deref() == pr["headRefOid"].as_str() && !status.dirty =>
                {
                    None
                }
                Ok(status) => status.unsafe_to_remove(),
                Err(error) => Some(format!("{error:#}")),
            };
            let why = why.or_else(|| held(daemon, &context.path));
            let result = match why {
                Some(why) => Err(why),
                None => {
                    match drop_context(&Repo::at(&clone), &context.path, &context.marker, false)
                        .await
                    {
                        Ok(()) => {
                            release(daemon, &context.path);
                            Ok(())
                        }
                        Err(error) => Err(format!("{error:#}")),
                    }
                }
            };
            match result {
                Ok(()) => removed.push(entry(None)),
                Err(reason) => kept.push(entry(Some(reason))),
            }
        }
    }
    for checkout in checkouts(&daemon.data) {
        let path = checkout.path.clone();
        let watched = daemon
            .roots()
            .iter()
            .any(|root| root.path == path && root.watched());
        let dirty = status(&path).await.map_or(true, |status| status.dirty);
        if watched || dirty || held(daemon, &path).is_some() {
            continue;
        }
        let clone = checkout.clone_dir();
        let _lock = lock(&clone).await;
        if drop_checkout(&Repo::at(&clone), &path).await.is_ok() {
            release(daemon, &path);
            removed.push(json!({
                "repo": checkout.repo,
                "number": checkout.number,
                "path": path,
                "checkout": true,
            }));
        }
    }
    poll::contexts_changed(daemon);
    Ok(json!({ "removed": removed, "kept": kept }))
}

/// The contexts the old wire lists: those that are a workspace of their own,
/// not a tree of a named workspace with another home.
fn own(daemon: &Daemon) -> Vec<Context> {
    let mut contexts = scan(&daemon.data);
    contexts.retain(|c| daemon.home(&c.path) == c.path);
    contexts
}

/// `dev/contexts`: every context with the state of its work tree, then the
/// folders with a stored conversation that are no context (kind `local`). No
/// network. The trees of a named workspace whose home is elsewhere, and the
/// homes dev made, are left to `dev/workspaces`.
pub async fn contexts(daemon: &Daemon) -> Result<Value, RpcError> {
    let contexts = own(daemon);
    let statuses =
        futures::future::join_all(contexts.iter().map(|context| status(&context.path))).await;
    let mut entries: Vec<Value> = contexts
        .iter()
        .zip(statuses)
        .map(|(context, status)| {
            let mut entry = counted(daemon, context);
            match status {
                Ok(status) => {
                    entry["dirty"] = status.dirty.into();
                    entry["ahead"] = status.ahead.into();
                    entry["behind"] = status.behind.into();
                }
                Err(error) => entry["error"] = format!("{error:#}").into(),
            }
            entry
        })
        .collect();
    entries.extend(locals(daemon));
    Ok(json!({ "contexts": entries }))
}

/// [`contexts`] without the state of the work trees, which takes a git run each:
/// what `dev/contexts/changed` tells. No git run.
pub fn listed(daemon: &Daemon) -> Value {
    let contexts = own(daemon);
    let mut entries: Vec<Value> = contexts.iter().map(|c| counted(daemon, c)).collect();
    entries.extend(locals(daemon));
    json!({ "contexts": entries })
}

/// The entry of `context`, with its number of sessions once it has more than `main`.
fn counted(daemon: &Daemon, context: &Context) -> Value {
    let mut entry = context.entry();
    sessions(&mut entry, daemon.session_count(&context.path));
    entry
}

fn sessions(entry: &mut Value, count: usize) {
    if count > 1 {
        entry["sessions"] = count.into();
    }
}

fn locals(daemon: &Daemon) -> Vec<Value> {
    let worktrees = daemon.data.join(WORKTREES);
    let homes = daemon.data.join(crate::workspaces::WORKSPACES);
    let mut entries = Vec::new();
    for stored in daemon.stored_roots() {
        if stored.root.starts_with(&worktrees)
            || stored.root.starts_with(&homes)
            || daemon.home(&stored.root) != stored.root
        {
            continue;
        }
        let mut entry = json!({ "kind": "local", "path": stored.root, "turns": stored.turns });
        if let Some(agent) = stored.agent {
            entry["agent"] = agent.into();
        }
        sessions(&mut entry, stored.sessions);
        if !stored.root.is_dir() {
            entry["missing"] = true.into();
        }
        if legacy(&stored.root) {
            entry["legacy"] = true.into();
        }
        entries.push(entry);
    }
    entries
}

/// Whether `path` is a context of `<clone>/.dev/pr-<n>`, as they were once made.
fn legacy(path: &Path) -> bool {
    let named = path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            name.strip_prefix("pr-")
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        });
    named && path.parent().and_then(Path::file_name) == Some(std::ffi::OsStr::new(".dev"))
}

/// A work tree's state against its upstream.
pub struct Status {
    pub dirty: bool,
    /// Commits not on the upstream, or on no remote without one.
    pub ahead: u64,
    pub behind: u64,
    upstream: Option<String>,
    pub head: Option<String>,
    /// The branch checked out, unless detached.
    pub branch: Option<String>,
}

pub async fn status(path: &Path) -> Result<Status> {
    let repo = Repo::at(path);
    let out = repo
        .git(&["status", "--porcelain=v2", "--branch", "-z"], &[])
        .await?;
    let mut status = Status {
        dirty: false,
        ahead: 0,
        behind: 0,
        upstream: None,
        head: None,
        branch: None,
    };
    let mut counted = false;
    for entry in out.split('\0').filter(|entry| !entry.is_empty()) {
        let Some(header) = entry.strip_prefix("# ") else {
            status.dirty = true;
            continue;
        };
        if let Some(ab) = header.strip_prefix("branch.ab ") {
            let mut counts = ab
                .split(' ')
                .map(|n| n.trim_start_matches(['+', '-']).parse().unwrap_or(0));
            (status.ahead, status.behind) =
                (counts.next().unwrap_or(0), counts.next().unwrap_or(0));
            counted = true;
        } else if let Some(upstream) = header.strip_prefix("branch.upstream ") {
            status.upstream = Some(upstream.to_owned());
        } else if let Some(branch) = header.strip_prefix("branch.head ") {
            status.branch = (branch != "(detached)").then(|| branch.to_owned());
        } else if let Some(oid) = header.strip_prefix("branch.oid ") {
            status.head = (oid != "(initial)").then(|| oid.to_owned());
        }
    }
    if !counted && status.head.is_some() {
        let count = repo
            .git(&["rev-list", "--count", "HEAD", "--not", "--remotes"], &[])
            .await?;
        status.ahead = count.trim().parse().unwrap_or(0);
    }
    Ok(status)
}

impl Status {
    /// Why a context in this state cannot be removed without losing work.
    pub fn unsafe_to_remove(&self) -> Option<String> {
        if self.dirty {
            return Some("it has uncommitted changes".to_owned());
        }
        if self.ahead > 0 {
            let commits = if self.ahead == 1 { "commit" } else { "commits" };
            let target = self.upstream.as_deref().unwrap_or("any remote");
            return Some(format!(
                "it has {} {commits} not pushed to {target}",
                self.ahead
            ));
        }
        None
    }
}

#[derive(Deserialize)]
struct Login {
    login: String,
}

#[derive(Deserialize)]
struct Named {
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequest {
    pub head_ref_name: String,
    pub base_ref_name: String,
    pub is_cross_repository: bool,
    maintainer_can_modify: bool,
    head_repository: Option<Named>,
    head_repository_owner: Option<Login>,
    /// `OPEN`, `CLOSED` or `MERGED`.
    pub state: Option<String>,
    pub is_draft: Option<bool>,
}

const VIEWED: &str = "headRefName,headRepository,headRepositoryOwner,isCrossRepository,maintainerCanModify,baseRefName,state,isDraft";

struct Remote {
    name: String,
    url: String,
}

/// The repository's remotes, in the order git lists them, with the one gh
/// resolved as the base repository's if any.
async fn remotes(repo: &Repo) -> Result<(Vec<Remote>, Option<String>)> {
    let listed = repo
        .git(
            &["config", "--get-regexp", r"^remote\..*\.(url|gh-resolved)$"],
            &[],
        )
        .await
        .unwrap_or_default();
    let mut remotes: Vec<Remote> = Vec::new();
    let mut resolved = None;
    for line in listed.lines() {
        let Some((key, value)) = line.split_once(' ') else {
            continue;
        };
        let Some((name, field)) = key.strip_prefix("remote.").and_then(|k| k.rsplit_once('.'))
        else {
            continue;
        };
        match field {
            "url" => remotes.push(Remote {
                name: name.to_owned(),
                url: value.to_owned(),
            }),
            _ if value == "base" => resolved = Some(name.to_owned()),
            _ => {}
        }
    }
    Ok((remotes, resolved))
}

/// Whether the commits made in `repo` are signed, by the user's git
/// configuration as it is now (`commit.gpgsign`). Refuses when they are and
/// gpg cannot sign without asking for the passphrase: the daemon has no
/// terminal to ask in, and a window asking would come up on the user's screen.
pub async fn signing(repo: &Repo) -> Result<bool, RpcError> {
    let wanted = repo.git(&["config", "--bool", "commit.gpgsign"], &[]).await;
    if !wanted.is_ok_and(|value| value.trim() == "true") {
        return Ok(false);
    }
    let format = repo.git(&["config", "gpg.format"], &[]).await;
    if format.is_ok_and(|format| !matches!(format.trim(), "" | "openpgp")) {
        return Ok(true);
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
        Ok(status) if status.success() => Ok(true),
        _ => Err(RpcError::new(
            "gpg is locked and the commits are to be signed: unlock it first",
        )),
    }
}

/// The remote of the repository PRs are made to, chosen as gh chooses it: the one
/// `gh repo set-default` resolved, else `upstream`, `github`, `origin`, the first.
async fn base_remote(repo: &Repo) -> Result<Remote> {
    let (mut remotes, resolved) = remotes(repo).await?;
    let rank = |remote: &Remote| {
        if Some(&remote.name) == resolved.as_ref() {
            0
        } else {
            match remote.name.as_str() {
                "upstream" => 1,
                "github" => 2,
                "origin" => 3,
                _ => 4,
            }
        }
    };
    let best = (0..remotes.len()).min_by_key(|&index| rank(&remotes[index]));
    match best {
        Some(index) => Ok(remotes.swap_remove(index)),
        None => bail!("the repository has no remote"),
    }
}

/// The URL of the repository `owner/name` on the same host and protocol as `base`,
/// whose path ends with its own owner and name: `git@github.com:acme/widget.git`
/// gives `git@github.com:alice/widget.git`.
fn sibling_url(base: &str, owner: &str, name: &str) -> String {
    let trimmed = base.trim_end_matches('/');
    let (stem, suffix) = match trimmed.strip_suffix(".git") {
        Some(stem) => (stem, ".git"),
        None => (trimmed, ""),
    };
    let host = stem
        .rsplit_once('/')
        .and_then(|(rest, _)| rest.rfind(['/', ':']).map(|at| &rest[..=at]));
    match host {
        Some(host) => format!("{host}{owner}/{name}{suffix}"),
        None => format!("https://github.com/{owner}/{name}.git"),
    }
}

/// Where `remote`'s fetch refspecs store its ref `src`, if any does.
async fn stored(repo: &Repo, remote: &str, src: &str) -> Option<String> {
    let key = format!("remote.{remote}.fetch");
    let specs = repo
        .git(&["config", "--get-all", &key], &[])
        .await
        .unwrap_or_default();
    for spec in specs.lines().map(|spec| spec.trim_start_matches('+')) {
        let Some((from, to)) = spec.split_once(':') else {
            continue;
        };
        if spec.starts_with('^') {
            continue;
        }
        let stored = match from.split_once('*') {
            Some((before, after)) => src
                .strip_prefix(before)
                .and_then(|rest| rest.strip_suffix(after))
                .filter(|middle| !middle.is_empty())
                .map(|middle| to.replacen('*', middle, 1)),
            None => (from == src).then(|| to.to_owned()),
        };
        if stored.is_some() {
            return stored;
        }
    }
    None
}

/// [`stored`], adding a refspec storing `src` at `fallback` when no refspec
/// does; returns the ref and the refspec added.
async fn tracking(
    repo: &Repo,
    remote: &str,
    src: &str,
    fallback: &str,
) -> Result<(String, Option<String>)> {
    if let Some(stored) = stored(repo, remote, src).await {
        return Ok((stored, None));
    }
    let spec = format!("+{src}:{fallback}");
    let key = format!("remote.{remote}.fetch");
    repo.git(&["config", "--add", &key, &spec], &[]).await?;
    Ok((fallback.to_owned(), Some(spec)))
}

/// Where the PR's head comes from.
struct Head {
    remote: String,
    /// Its URL, when the remote is to be added.
    add: Option<String>,
    /// The ref on the remote.
    src: String,
    /// Where it is kept, when the remote's refspecs do not say.
    fallback: String,
    /// `gh pr checkout` sets a fork's `pushRemote` as well, against `remote.pushDefault`.
    push_remote: bool,
}

/// Where the head of PR `number` is: its branch while the PR is open, else
/// (its branch may be gone) or from a fork maintainers cannot push to, the
/// base repository's `refs/pull/<number>/head`.
async fn head(repo: &Repo, base: &Remote, number: u64, pr: &PullRequest) -> Result<Head> {
    let closed = pr.state.as_deref().is_some_and(|state| state != "OPEN");
    let fork = match (&pr.head_repository, &pr.head_repository_owner) {
        (Some(repository), Some(owner))
            if pr.is_cross_repository && pr.maintainer_can_modify && !closed =>
        {
            Some((owner.login.as_str(), repository.name.as_str()))
        }
        _ => None,
    };
    let Some((owner, name)) = fork else {
        let (src, fallback) = if pr.is_cross_repository || closed {
            let src = format!("refs/pull/{number}/head");
            (src, format!("refs/remotes/{}/pull/{number}", base.name))
        } else {
            let src = format!("refs/heads/{}", pr.head_ref_name);
            let fallback = format!("refs/remotes/{}/{}", base.name, pr.head_ref_name);
            (src, fallback)
        };
        return Ok(Head {
            remote: base.name.clone(),
            add: None,
            src,
            fallback,
            push_remote: pr.is_cross_repository,
        });
    };
    let url = sibling_url(&base.url, owner, name);
    let (remotes, _) = remotes(repo).await?;
    let (remote, add) = match remotes.iter().find(|remote| remote.url == url) {
        Some(remote) => (remote.name.clone(), None),
        None => {
            let free = [owner.to_owned(), format!("{owner}-fork")]
                .into_iter()
                .find(|name| remotes.iter().all(|remote| &remote.name != name))
                .with_context(|| format!("remotes {owner} and {owner}-fork exist already"))?;
            (free, Some(url))
        }
    };
    Ok(Head {
        fallback: format!("refs/remotes/{remote}/{}", pr.head_ref_name),
        remote,
        add,
        src: format!("refs/heads/{}", pr.head_ref_name),
        push_remote: true,
    })
}

/// The local branch for the PR: its head's name as `gh pr checkout` picks it,
/// unless a branch of that name follows something else; a fork's branch named
/// like the PR's base is `<owner>/<branch>`.
async fn branch(repo: &Repo, number: u64, pr: &PullRequest, head: &Head) -> Result<String> {
    let name = &pr.head_ref_name;
    let owner = pr
        .head_repository_owner
        .as_ref()
        .map_or("fork", |owner| owner.login.as_str());
    let mut candidates = Vec::new();
    if !pr.is_cross_repository || name != &pr.base_ref_name {
        candidates.push(name.clone());
    }
    if pr.is_cross_repository {
        candidates.push(format!("{owner}/{name}"));
    }
    candidates.push(format!("pr-{number}"));
    for (index, candidate) in candidates.iter().enumerate() {
        let full = format!("refs/heads/{candidate}");
        if repo
            .git(&["rev-parse", "--verify", "-q", &full], &[])
            .await
            .is_err()
        {
            return Ok(candidate.clone());
        }
        if index == 0 && !pr.is_cross_repository {
            return Ok(candidate.clone());
        }
        let config = |field: &str| format!("branch.{candidate}.{field}");
        let remote = repo.git(&["config", "--get", &config("remote")], &[]).await;
        let merge = repo.git(&["config", "--get", &config("merge")], &[]).await;
        if let (Ok(remote), Ok(merge)) = (remote, merge)
            && remote.trim() == head.remote
            && merge.trim() == head.src
        {
            return Ok(candidate.clone());
        }
    }
    bail!(
        "branches {} exist already for other work",
        candidates.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forks_are_reached_like_their_base() {
        let cases = [
            (
                "git@github.com:acme/widget.git",
                "git@github.com:alice/gadget.git",
            ),
            (
                "https://github.com/acme/widget.git",
                "https://github.com/alice/gadget.git",
            ),
            (
                "https://github.com/acme/widget",
                "https://github.com/alice/gadget",
            ),
            (
                "ssh://git@github.com/acme/widget/",
                "ssh://git@github.com/alice/gadget",
            ),
            ("/srv/gh/acme/widget.git", "/srv/gh/alice/gadget.git"),
            ("widget", "https://github.com/alice/gadget.git"),
        ];
        for (base, fork) in cases {
            assert_eq!(sibling_url(base, "alice", "gadget"), fork, "{base}");
        }
    }

    #[test]
    fn prs_are_referenced_by_name_or_url() {
        let pr = |text: &str| reference(text).ok();
        let widget = Some(("acme/widget".to_owned(), 12));
        assert_eq!(pr("acme/widget#12"), widget);
        assert_eq!(pr(" https://github.com/acme/widget/pull/12 "), widget);
        assert_eq!(
            pr("https://github.com/acme/widget/pull/12/files#r1"),
            widget
        );
        assert_eq!(pr("github.com/acme/widget/pull/12?w=1"), widget);
        assert_eq!(pr("acme/widget#x"), None);
        assert_eq!(pr("../etc#1"), None);
        assert_eq!(pr("acme/..#1"), None);
        assert_eq!(pr("https://github.com/acme/widget/issues/12"), None);
    }

    #[test]
    fn branches_name_one_directory() {
        assert_eq!(escape("feat/x%y"), "feat%2Fx%25y");
        assert_eq!(escape("pr-12"), "pr%2D12");
        assert_eq!(escape("pr-x"), "pr-x");
        assert!(legacy(Path::new("/r/.dev/pr-12")));
        assert!(!legacy(Path::new("/r/.dev/pr-")));
        assert!(!legacy(Path::new("/r/dev/pr-1")));
    }
}

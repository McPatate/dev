//! Pull request contexts: a git worktree per PR at `<main work tree>/.dev/pr-<number>`,
//! with the PR's head checked out and its branch set up as `gh pr checkout` would,
//! so that `git pull` and `git push` follow the PR. GitHub is reached through `gh`,
//! only by the requests that need it.
//!
//! What a context's creation added to the repository's config is listed in
//! `dev-context` in the worktree's git dir, for its removal to take back.

pub mod comments;
mod gh;
pub mod review;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::OwnedMutexGuard;

use crate::snapshot::Repo;
use crate::state::Daemon;
use crate::wire::RpcError;

const DIR: &str = ".dev";
const MARKER: &str = "dev-context";

/// Git asking for credentials on a terminal nobody sees would hang the request.
const NO_PROMPT: [(&str, &str); 1] = [("GIT_TERMINAL_PROMPT", "0")];

/// The main work tree of a root's repository, with its worktrees.
struct Main {
    path: PathBuf,
    repo: Repo,
    worktrees: Vec<Worktree>,
}

/// An entry of `git worktree list`.
struct Worktree {
    path: PathBuf,
    /// Its full ref, unless detached.
    branch: Option<String>,
    prunable: bool,
    bare: bool,
}

impl Main {
    /// Also makes sure `.dev/` is ignored, before anything goes there.
    async fn find(root: &Path) -> Result<Self, RpcError> {
        let repo = Repo::open(root).await?;
        let worktrees = worktrees(&repo).await?;
        let path = match worktrees.first() {
            Some(first) if !first.bare => first.path.clone(),
            _ => {
                return Err(RpcError::new(
                    "the repository's main clone is bare: PR contexts need a main work tree",
                ));
            }
        };
        let repo = if path == root {
            repo
        } else {
            Repo::open(&path).await?
        };
        exclude(&repo, &path).await;
        Ok(Self {
            path,
            repo,
            worktrees,
        })
    }

    fn context_path(&self, number: u64) -> PathBuf {
        self.path.join(DIR).join(format!("pr-{number}"))
    }

    /// The contexts on disk, by PR number.
    fn contexts(&self) -> BTreeMap<u64, &Worktree> {
        let dir = self.path.join(DIR);
        self.worktrees
            .iter()
            .filter(|worktree| !worktree.prunable && worktree.path.parent() == Some(&dir))
            .filter_map(|worktree| Some((number(&worktree.path)?, worktree)))
            .collect()
    }

    fn context(&self, number: u64) -> Result<&Worktree, RpcError> {
        self.contexts()
            .remove(&number)
            .ok_or_else(|| RpcError::new(format!("there is no context for PR #{number}")))
    }

    /// Runs git in `dir`, one of the repository's work trees.
    async fn git_in(&self, dir: &Path, args: &[&str]) -> Result<String> {
        let dir = utf8(dir)?;
        let mut all = vec!["-C", dir];
        all.extend(args);
        self.repo.git(&all, &[]).await
    }
}

fn utf8(path: &Path) -> Result<&str> {
    path.to_str()
        .with_context(|| format!("{} is not a UTF-8 path", path.display()))
}

/// The PR number of a context at `path`, from its name.
fn number(path: &Path) -> Option<u64> {
    let name = path.file_name()?.to_str()?.strip_prefix("pr-")?;
    name.bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| name.parse().ok())?
}

async fn worktrees(repo: &Repo) -> Result<Vec<Worktree>> {
    let out = repo
        .git(&["worktree", "list", "--porcelain", "-z"], &[])
        .await?;
    let mut worktrees = Vec::new();
    let mut current: Option<Worktree> = None;
    for line in out.split('\0') {
        if let Some(path) = line.strip_prefix("worktree ") {
            worktrees.extend(current.take());
            current = Some(Worktree {
                path: path.into(),
                branch: None,
                prunable: false,
                bare: false,
            });
        } else if let Some(worktree) = current.as_mut() {
            if let Some(branch) = line.strip_prefix("branch ") {
                worktree.branch = Some(branch.to_owned());
            } else if line == "prunable" || line.starts_with("prunable ") {
                worktree.prunable = true;
            } else if line == "bare" {
                worktree.bare = true;
            }
        }
    }
    worktrees.extend(current);
    Ok(worktrees)
}

/// [`exclude`] for the repository of `root`, if it is in a git work tree with a
/// main work tree.
pub async fn exclude_root(root: PathBuf) {
    let Ok(repo) = Repo::open(&root).await else {
        return;
    };
    let main = match worktrees(&repo).await.as_deref() {
        Ok([first, ..]) if !first.bare => first.path.clone(),
        _ => return,
    };
    if main == root {
        exclude(&repo, &main).await;
    } else if let Ok(repo) = Repo::open(&main).await {
        exclude(&repo, &main).await;
    }
}

/// Makes sure git ignores `.dev/` in the main work tree at `main`, through the
/// common git dir's `info/exclude` so that its worktrees share it, unless
/// something ignores it already. Done once per repository; never fails.
async fn exclude(repo: &Repo, main: &Path) {
    static DONE: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Mutex::default);
    // Roots of one repository load at once.
    static ONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let done = || DONE.lock().unwrap_or_else(PoisonError::into_inner);
    if done().contains(main) {
        return;
    }
    let _one = ONE.lock().await;
    if done().contains(main) {
        return;
    }
    let result = async {
        let pattern = format!("{DIR}/");
        if repo
            .git(&["check-ignore", "-q", &pattern], &[])
            .await
            .is_ok()
        {
            return Ok(None);
        }
        let common = repo
            .git(
                &["rev-parse", "--path-format=absolute", "--git-common-dir"],
                &[],
            )
            .await?;
        let info = Path::new(common.trim()).join("info");
        std::fs::create_dir_all(&info)?;
        let file = info.join("exclude");
        let mut content = match std::fs::read_to_string(&file) {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(error) => return Err(error.into()),
        };
        if !content.is_empty() && !content.ends_with('\n') {
            content.push('\n');
        }
        content.push_str(&format!("/{DIR}/\n"));
        std::fs::write(&file, content)?;
        anyhow::Ok(Some(file))
    }
    .await;
    match result {
        Ok(added) => {
            done().insert(main.to_path_buf());
            if let Some(file) = added {
                tracing::info!("{DIR}/ is now ignored through {}", file.display());
            }
        }
        Err(error) => tracing::warn!("cannot make git ignore {DIR}/: {error:#}"),
    }
}

/// Serializes the requests that change a repository's contexts.
async fn lock(main: &Path) -> OwnedMutexGuard<()> {
    static LOCKS: LazyLock<Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>> =
        LazyLock::new(Mutex::default);
    let lock = LOCKS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entry(main.to_path_buf())
        .or_default()
        .clone();
    lock.lock_owned().await
}

#[derive(Deserialize)]
struct Login {
    login: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Listed {
    number: u64,
    title: String,
    author: Login,
    head_ref_name: String,
    base_ref_name: String,
    is_draft: bool,
    updated_at: String,
    url: String,
}

const LISTED: &str = "number,title,author,headRefName,baseRefName,isDraft,updatedAt,url";

/// `dev/prs`: the user's open PRs and those waiting for his review, newest first.
pub async fn prs(root: &Path) -> Result<Value, RpcError> {
    let main = Main::find(root).await?;
    let list = |filter: &'static [&'static str]| {
        let mut args = vec!["pr", "list", "--state", "open", "--limit", "100"];
        args.extend(filter);
        args.extend(["--json", LISTED]);
        let cwd = main.path.clone();
        async move { gh::json::<Vec<Listed>>(&cwd, &args).await }
    };
    let (mine, asked) = tokio::try_join!(
        list(&["--author", "@me"]),
        list(&["--search", "review-requested:@me"])
    )?;
    let mut prs: BTreeMap<u64, (Listed, bool, bool)> = BTreeMap::new();
    for (listed, mine) in mine
        .into_iter()
        .map(|pr| (pr, true))
        .chain(asked.into_iter().map(|pr| (pr, false)))
    {
        let entry = prs.entry(listed.number).or_insert((listed, false, false));
        if mine {
            entry.1 = true;
        } else {
            entry.2 = true;
        }
    }
    let contexts = main.contexts();
    let mut prs: Vec<(Listed, bool, bool)> = prs.into_values().collect();
    prs.sort_by(|a, b| b.0.updated_at.cmp(&a.0.updated_at));
    let prs: Vec<Value> = prs
        .into_iter()
        .map(|(pr, mine, review_requested)| {
            let mut entry = json!({
                "number": pr.number,
                "title": pr.title,
                "author": pr.author.login,
                "branch": pr.head_ref_name,
                "base": pr.base_ref_name,
                "draft": pr.is_draft,
                "mine": mine,
                "review_requested": review_requested,
                "updated": pr.updated_at,
                "url": pr.url,
            });
            if let Some(context) = contexts.get(&pr.number) {
                entry["context"] = context.path.to_string_lossy().into();
            }
            entry
        })
        .collect();
    Ok(json!({ "prs": prs }))
}

/// A work tree's state against its upstream.
struct Status {
    dirty: bool,
    /// Commits not on the upstream, or on no remote without one.
    ahead: u64,
    behind: u64,
    upstream: Option<String>,
    head: Option<String>,
}

async fn status(main: &Main, path: &Path) -> Result<Status> {
    let out = main
        .git_in(path, &["status", "--porcelain=v2", "--branch", "-z"])
        .await?;
    let mut status = Status {
        dirty: false,
        ahead: 0,
        behind: 0,
        upstream: None,
        head: None,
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
        } else if let Some(oid) = header.strip_prefix("branch.oid ") {
            status.head = (oid != "(initial)").then(|| oid.to_owned());
        }
    }
    if !counted && status.head.is_some() {
        let count = main
            .git_in(path, &["rev-list", "--count", "HEAD", "--not", "--remotes"])
            .await?;
        status.ahead = count.trim().parse().unwrap_or(0);
    }
    Ok(status)
}

impl Status {
    /// Why a context in this state cannot be removed without losing work.
    fn unsafe_to_remove(&self) -> Option<String> {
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

/// `dev/contexts`: the contexts on disk, with their state. No network.
pub async fn contexts(root: &Path) -> Result<Value, RpcError> {
    let main = Main::find(root).await?;
    let contexts = main.contexts();
    let statuses = futures::future::join_all(
        contexts
            .values()
            .map(|worktree| status(&main, &worktree.path)),
    )
    .await;
    let contexts: Vec<Value> = contexts
        .iter()
        .zip(statuses)
        .map(|((number, worktree), status)| {
            let branch = worktree
                .branch
                .as_deref()
                .map(|branch| branch.strip_prefix("refs/heads/").unwrap_or(branch));
            let mut entry = json!({ "number": number, "path": worktree.path, "branch": branch });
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
    Ok(json!({ "main": main.path, "contexts": contexts }))
}

#[derive(Deserialize)]
struct Named {
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PullRequest {
    head_ref_name: String,
    base_ref_name: String,
    is_cross_repository: bool,
    maintainer_can_modify: bool,
    head_repository: Option<Named>,
    head_repository_owner: Option<Login>,
}

const VIEWED: &str = "headRefName,headRepository,headRepositoryOwner,isCrossRepository,maintainerCanModify,baseRefName";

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

/// What a context's creation changed in the repository, as kept in [`MARKER`].
#[derive(Default)]
struct Created {
    branch: Option<String>,
    remote: Option<String>,
    /// `(remote, refspec)`
    fetch: Vec<(String, String)>,
}

impl Created {
    fn parse(text: &str) -> Self {
        let mut created = Self::default();
        for line in text.lines() {
            match line.split_once(' ') {
                Some(("branch", branch)) => created.branch = Some(branch.to_owned()),
                Some(("remote", remote)) => created.remote = Some(remote.to_owned()),
                Some(("fetch", rest)) => {
                    if let Some((remote, spec)) = rest.split_once(' ') {
                        created.fetch.push((remote.to_owned(), spec.to_owned()));
                    }
                }
                _ => {}
            }
        }
        created
    }

    fn text(&self) -> String {
        let mut text = String::new();
        if let Some(branch) = &self.branch {
            text.push_str(&format!("branch {branch}\n"));
        }
        if let Some(remote) = &self.remote {
            text.push_str(&format!("remote {remote}\n"));
        }
        for (remote, spec) in &self.fetch {
            text.push_str(&format!("fetch {remote} {spec}\n"));
        }
        text
    }

    /// Takes the changes back, as far as it can.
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

/// `dev/context/open`: the context of PR `number`, created unless it exists, or
/// the work tree that has its branch checked out already.
pub async fn open(root: &Path, number: u64) -> Result<Value, RpcError> {
    let mut main = Main::find(root).await?;
    let _lock = lock(&main.path).await;
    let path = main.context_path(number);
    if let Some(existing) = main.worktrees.iter().find(|w| w.path == path) {
        if !existing.prunable {
            return Ok(json!({ "path": path }));
        }
        main.repo.git(&["worktree", "prune"], &[]).await?;
        main.worktrees = worktrees(&main.repo).await?;
    }
    let pr: PullRequest = gh::json(
        &main.path,
        &["pr", "view", &number.to_string(), "--json", VIEWED],
    )
    .await?;
    let base = base_remote(&main.repo).await?;
    let head = head(&main.repo, &base, number, &pr).await?;
    let branch = branch(&main.repo, number, &pr, &head).await?;
    let full = format!("refs/heads/{branch}");
    if let Some(worktree) = main
        .worktrees
        .iter()
        .find(|w| w.branch.as_deref() == Some(full.as_str()))
    {
        return Ok(json!({ "path": worktree.path }));
    }
    let mut created = Created::default();
    let result = create(&main, &base, &head, &pr, &branch, &path, &mut created).await;
    if let Err(error) = result {
        if main
            .repo
            .git(
                &["worktree", "remove", "--force", &path.to_string_lossy()],
                &[],
            )
            .await
            .is_ok()
        {
            tracing::info!("removed the context {} left half made", path.display());
        }
        created.undo(&main.repo).await;
        return Err(error.into());
    }
    tracing::info!("opened the context of PR #{number} at {}", path.display());
    Ok(json!({ "path": path }))
}

async fn head(repo: &Repo, base: &Remote, number: u64, pr: &PullRequest) -> Result<Head> {
    let fork = match (&pr.head_repository, &pr.head_repository_owner) {
        (Some(repository), Some(owner)) if pr.is_cross_repository && pr.maintainer_can_modify => {
            Some((owner.login.as_str(), repository.name.as_str()))
        }
        _ => None,
    };
    let Some((owner, name)) = fork else {
        let (src, fallback) = if pr.is_cross_repository {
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

async fn create(
    main: &Main,
    base: &Remote,
    head: &Head,
    pr: &PullRequest,
    branch: &str,
    path: &Path,
    created: &mut Created,
) -> Result<()> {
    let repo = &main.repo;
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
        created.remote = Some(head.remote.clone());
    }
    let (stored, added) = tracking(repo, &head.remote, &head.src, &head.fallback).await?;
    created
        .fetch
        .extend(added.map(|spec| (head.remote.clone(), spec)));
    let base_src = format!("refs/heads/{}", pr.base_ref_name);
    let base_fallback = format!("refs/remotes/{}/{}", base.name, pr.base_ref_name);
    let (base_stored, added) = tracking(repo, &base.name, &base_src, &base_fallback).await?;
    created
        .fetch
        .extend(added.map(|spec| (base.name.clone(), spec)));

    let head_spec = format!("+{}:{stored}", head.src);
    let base_spec = format!("+{base_src}:{base_stored}");
    let env = NO_PROMPT.map(|(key, value)| (key, OsStr::new(value)));
    let fetch = |remote: &str, specs: Vec<&str>| {
        let mut args = vec!["fetch", "--no-tags", "--no-write-fetch-head", remote];
        args.extend(specs);
        let args: Vec<String> = args.into_iter().map(str::to_owned).collect();
        async move {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            repo.git(&args, &env).await
        }
    };
    if head.remote == base.name {
        fetch(&base.name, vec![&head_spec, &base_spec]).await?;
    } else {
        tokio::try_join!(
            fetch(&head.remote, vec![&head_spec]),
            fetch(&base.name, vec![&base_spec])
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
            created.branch = Some(branch.to_owned());
        }
    }
    repo.git(&["worktree", "add", utf8(path)?, branch], &[])
        .await?;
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
    let context = Repo::open(path).await?;
    std::fs::write(context.git_dir().join(MARKER), created.text())?;
    Ok(())
}

/// `dev/context/remove`: removes the context of PR `number`, what its creation
/// added and what the daemon holds for it, refusing to lose uncommitted or
/// unpushed work, a running turn or an unsubmitted review unless `force`.
pub async fn remove(
    daemon: &Daemon,
    root: &Path,
    number: u64,
    force: bool,
) -> Result<Value, RpcError> {
    let main = Main::find(root).await?;
    let _lock = lock(&main.path).await;
    let worktree = main.context(number)?;
    if !force {
        let why = status(&main, &worktree.path).await?.unsafe_to_remove();
        if let Some(why) = why.or_else(|| held(daemon, &worktree.path)) {
            return Err(RpcError::new(format!(
                "the context of PR #{number} is kept: {why}; remove it with force to lose that"
            )));
        }
    }
    drop_context(&main, &worktree.path, force).await?;
    release(daemon, &worktree.path);
    Ok(json!({}))
}

/// What the daemon holds for the context at `path` that its removal would lose.
fn held(daemon: &Daemon, path: &Path) -> Option<String> {
    if daemon.running_under(path).is_some() {
        return Some("an agent turn is running in it".to_owned());
    }
    daemon
        .stored_under(path)
        .iter()
        .find_map(|dir| comments::unsent(dir))
}

/// Ends what the daemon holds for the context at `path`, which is gone.
fn release(daemon: &Daemon, path: &Path) {
    daemon.forget(path);
    comments::forget(path);
    review::forget(path);
}

async fn drop_context(main: &Main, path: &Path, force: bool) -> Result<()> {
    let context = Repo::open(path).await?;
    let created = std::fs::read_to_string(context.git_dir().join(MARKER))
        .map(|text| Created::parse(&text))
        .unwrap_or_default();
    let dev_refs = context.dev_ref("");
    let target = utf8(path)?;
    let mut args = vec!["worktree", "remove"];
    if force {
        args.push("--force");
    }
    args.push(target);
    main.repo.git(&args, &[]).await?;
    created.undo(&main.repo).await;
    // The daemon's own refs of that worktree, which a new one of that name would inherit.
    if dev_refs != "refs/dev/" {
        let refs = main
            .repo
            .git(
                &["for-each-ref", "--format=delete %(refname)", &dev_refs],
                &[],
            )
            .await?;
        if !refs.is_empty() {
            main.repo
                .git_stdin(&["update-ref", "--stdin"], refs.as_bytes())
                .await?;
        }
    }
    tracing::info!("removed the context at {}", path.display());
    Ok(())
}

/// `dev/context/sweep`: removes the contexts of merged or closed PRs that hold
/// no work of their own, with one `gh` query; tells why the others are kept.
pub async fn sweep(daemon: &Daemon, root: &Path) -> Result<Value, RpcError> {
    let main = Main::find(root).await?;
    let _lock = lock(&main.path).await;
    let contexts = main.contexts();
    if contexts.is_empty() {
        return Ok(json!({ "removed": [], "kept": [] }));
    }
    let fields: String = contexts
        .keys()
        .map(|n| format!("pr{n}: pullRequest(number: {n}) {{ state headRefOid }} "))
        .collect();
    let query = format!(
        "query=query($owner: String!, $name: String!) {{ repository(owner: $owner, name: $name) {{ {fields}}} }}"
    );
    let answer: Value = gh::json(
        &main.path,
        &[
            "api",
            "graphql",
            "-F",
            "owner={owner}",
            "-F",
            "name={repo}",
            "-f",
            &query,
        ],
    )
    .await?;
    let mut removed = Vec::new();
    let mut kept = Vec::new();
    for (number, worktree) in contexts {
        let pr = &answer["data"]["repository"][format!("pr{number}")];
        let state = pr["state"].as_str().unwrap_or_default();
        if !matches!(state, "MERGED" | "CLOSED") {
            let reason = if state.is_empty() {
                "unknown to GitHub"
            } else {
                "open"
            };
            kept.push(json!({ "number": number, "reason": reason }));
            continue;
        }
        let why = match status(&main, &worktree.path).await {
            // What GitHub has is all there is, whatever the local refs say.
            Ok(status) if status.head.as_deref() == pr["headRefOid"].as_str() && !status.dirty => {
                None
            }
            Ok(status) => status.unsafe_to_remove(),
            Err(error) => Some(format!("{error:#}")),
        };
        let why = why.or_else(|| held(daemon, &worktree.path));
        let result = match why {
            Some(why) => Err(why),
            None => match drop_context(&main, &worktree.path, false).await {
                Ok(()) => {
                    release(daemon, &worktree.path);
                    Ok(())
                }
                Err(error) => Err(format!("{error:#}")),
            },
        };
        match result {
            Ok(()) => removed.push(number),
            Err(reason) => kept.push(json!({ "number": number, "reason": reason })),
        }
    }
    Ok(json!({ "removed": removed, "kept": kept }))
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
    fn contexts_are_named_after_their_pr() {
        assert_eq!(number(Path::new("/r/.dev/pr-12")), Some(12));
        assert_eq!(number(Path::new("/r/.dev/pr-")), None);
        assert_eq!(number(Path::new("/r/.dev/pr-1x")), None);
        assert_eq!(number(Path::new("/r/.dev/other")), None);
    }
}

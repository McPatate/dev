//! What joins a workspace without the user adding it, looked for when a turn
//! of its agents ends and on `dev/workspace/refresh`, never by watching: a git
//! repository that appears in a home of dev's own (or in a folder of clones
//! adopted with its children) becomes a tree, a branch made in a tree that
//! builds on its stack or on the default branch (or is checked out there)
//! joins it once it has a commit of its own, and a stack's branch whose PR the
//! PR list knows gets that PR. A stack holds work only: never the default
//! branch, never a branch with no commit beyond its base.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, PoisonError};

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

/// The hosts besides github.com that `gh` is logged in to, as its
/// `hosts.yml` lists them, and `GH_HOST`: read from disk, no `gh` run.
fn gh_hosts() -> Vec<String> {
    let var = |name| std::env::var_os(name).filter(|value| !value.is_empty());
    let dir = match (var("GH_CONFIG_DIR"), var("XDG_CONFIG_HOME"), var("HOME")) {
        (Some(dir), _, _) => PathBuf::from(dir),
        (None, Some(config), _) => PathBuf::from(config).join("gh"),
        (None, None, Some(home)) => PathBuf::from(home).join(".config/gh"),
        (None, None, None) => return Vec::new(),
    };
    let listed = std::fs::read_to_string(dir.join("hosts.yml")).unwrap_or_default();
    let mut hosts = hosts_of(&listed);
    if let Some(host) = var("GH_HOST") {
        hosts.push(host.to_string_lossy().into_owned());
    }
    hosts
}

/// The top-level keys of a `hosts.yml`: the hosts.
fn hosts_of(yaml: &str) -> Vec<String> {
    yaml.lines()
        .filter(|line| !line.starts_with([' ', '\t', '#', '-']))
        .filter_map(|line| line.trim_end().strip_suffix(':'))
        .map(|host| host.trim_matches(['"', '\'']).to_owned())
        .filter(|host| !host.is_empty())
        .collect()
}

/// The host and path of a git remote URL: `scheme://[user@]host[:port]/path`
/// or scp-like `[user@]host:path`; `None` for a local path or `file://`.
fn host_and_path(url: &str) -> Option<(&str, &str)> {
    let url = url.trim();
    if let Some((scheme, rest)) = url.split_once("://") {
        if !matches!(
            scheme,
            "https" | "http" | "ssh" | "git" | "git+ssh" | "ssh+git"
        ) {
            return None;
        }
        let (authority, path) = rest.split_once('/')?;
        let host = authority
            .rsplit_once('@')
            .map_or(authority, |(_, host)| host);
        let host = host.split_once(':').map_or(host, |(host, _)| host);
        return Some((host, path));
    }
    let (before, path) = url.split_once(':')?;
    if before.contains('/') {
        return None;
    }
    Some((
        before.rsplit_once('@').map_or(before, |(_, host)| host),
        path,
    ))
}

/// `owner/name` of `url` when it is a repository on GitHub: github.com, or
/// one of `hosts`, the GitHub Enterprise hosts `gh` is configured for.
pub fn github_repo(url: &str, hosts: &[String]) -> Option<String> {
    let (host, path) = host_and_path(url)?;
    let host = host.to_ascii_lowercase();
    let github = matches!(
        host.as_str(),
        "github.com" | "www.github.com" | "ssh.github.com"
    ) || hosts.iter().any(|known| known.eq_ignore_ascii_case(&host));
    if !github {
        return None;
    }
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let (owner, name) = path.split_once('/')?;
    let repo = format!("{owner}/{name}");
    contexts::repo_name(&repo).ok()?;
    Some(repo)
}

/// `url` without the credentials it may hold: the user and password of an
/// `http(s)` URL (a token is often given as its user), the password of any.
pub fn without_credentials(url: &str) -> String {
    let url = url.trim();
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_owned();
    };
    let end = rest.find('/').unwrap_or(rest.len());
    let (authority, path) = rest.split_at(end);
    match authority.rsplit_once('@') {
        Some((user, host)) if user.contains(':') || matches!(scheme, "http" | "https") => {
            format!("{scheme}://{host}{path}")
        }
        _ => url.to_owned(),
    }
}

/// The remote a tree is of: `origin`, else the first; with its URL as kept
/// (credentials stripped) and its GitHub repository if it is one.
#[derive(Default)]
pub struct Remote {
    pub name: Option<String>,
    pub url: Option<String>,
    pub repo: Option<String>,
}

/// The remote of the repository at `path`. No network, no `gh` run.
pub async fn remote(path: &Path) -> Remote {
    let listed = git(path, &["config", "--get-regexp", r"^remote\..*\.url$"])
        .await
        .unwrap_or_default();
    let remotes: Vec<(&str, &str)> = listed
        .lines()
        .filter_map(|line| {
            let (key, url) = line.split_once(' ')?;
            let name = key.strip_prefix("remote.")?.strip_suffix(".url")?;
            Some((name, url))
        })
        .collect();
    let Some(&(name, url)) = remotes
        .iter()
        .find(|(name, _)| *name == "origin")
        .or(remotes.first())
    else {
        return Remote::default();
    };
    Remote {
        name: Some(name.to_owned()),
        url: Some(without_credentials(url)),
        repo: github_repo(url, &gh_hosts()),
    }
}

/// The GitHub repository the tree at `path` is of, for a request that needs
/// GitHub: its context's, else its remote's; a clear error when it has none.
pub async fn github_side(path: &Path) -> Result<String, crate::wire::RpcError> {
    if let Some(context) = contexts::of(path) {
        return Ok(context.repo);
    }
    let found = remote(path).await;
    found.repo.ok_or_else(|| {
        let why = match &found.url {
            Some(url) => format!("its remote {url} is not on GitHub"),
            None => "it has no remote".to_owned(),
        };
        crate::wire::RpcError::new(format!("{} has no GitHub side: {why}", path.display()))
    })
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

async fn exists(path: &Path, reference: &str) -> bool {
    git(path, &["rev-parse", "--verify", "-q", reference])
        .await
        .is_some()
}

/// The default branch of the repository at `path`, whose remote is named
/// `remote`, without the network: what `<remote>/HEAD` points to (set by a
/// clone), else the first of `init.defaultBranch`, `main` and `master` that
/// exists locally or on that remote; `None` if none does.
pub async fn default_branch(path: &Path, remote: Option<&str>) -> Option<String> {
    if let Some(remote) = remote {
        let head = format!("refs/remotes/{remote}/HEAD");
        if let Some(target) = git(path, &["symbolic-ref", "-q", "--short", &head]).await {
            let target = target.trim();
            let prefix = format!("{remote}/");
            return Some(target.strip_prefix(&prefix).unwrap_or(target).to_owned());
        }
    }
    let configured = git(path, &["config", "--get", "init.defaultBranch"])
        .await
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty());
    let candidates = configured
        .into_iter()
        .chain(["main".to_owned(), "master".to_owned()]);
    for name in candidates {
        if exists(path, &format!("refs/heads/{name}")).await {
            return Some(name);
        }
        if let Some(remote) = remote
            && exists(path, &format!("refs/remotes/{remote}/{name}")).await
        {
            return Some(name);
        }
    }
    None
}

/// What a branch is to a tree's stack.
enum Standing {
    /// The repository's default branch: never a link.
    Default,
    /// No commit of its own beyond `base` yet: not a link until it has one.
    Empty,
    /// Work, on `base` if known.
    Work(Option<String>),
    /// Unrelated to the stack and to the default branch.
    Apart,
}

/// What a tree knows of its repository to place a branch.
struct Ground<'a> {
    path: &'a Path,
    remote: Option<&'a str>,
    default: Option<&'a str>,
}

impl Ground<'_> {
    /// Whether `branch` has commits that neither `base` (a local branch) nor,
    /// for the default branch, its remote copy has.
    async fn ahead(&self, branch: &str, base: &str) -> bool {
        let mut args = vec![
            "rev-list".to_owned(),
            "--count".to_owned(),
            "--ignore-missing".to_owned(),
            format!("refs/heads/{branch}"),
            "--not".to_owned(),
            format!("refs/heads/{base}"),
        ];
        if let Some(remote) = self.remote
            && Some(base) == self.default
        {
            args.push(format!("refs/remotes/{remote}/{base}"));
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        git(self.path, &args)
            .await
            .is_none_or(|count| count.trim() != "0")
    }

    /// Whether `branch`, checked out nowhere, belongs to this tree: it builds
    /// on a link of `stack`, or what is checked out here builds on it.
    async fn of_this_tree(&self, stack: &[Link], branch: &str) -> bool {
        below(self.path, stack, branch).await.is_some()
            || Repo::at(self.path)
                .git(&["merge-base", "--is-ancestor", branch, "HEAD"], &[])
                .await
                .is_ok()
    }

    /// Where `branch` stands against `stack`: on its topmost link it builds on,
    /// else on the default branch if it shares its history; `checked_out`
    /// makes it work even when it is related to neither.
    async fn standing(&self, stack: &[Link], branch: &str, checked_out: bool) -> Standing {
        if Some(branch) == self.default {
            return Standing::Default;
        }
        let base = match below(self.path, stack, branch).await {
            Some(base) => Some(base),
            None => match self.default {
                Some(default)
                    if git(self.path, &["merge-base", default, branch])
                        .await
                        .is_some() =>
                {
                    Some(default.to_owned())
                }
                _ => None,
            },
        };
        match base {
            Some(base) if !self.ahead(branch, &base).await => Standing::Empty,
            Some(base) => Standing::Work(Some(base)),
            None if checked_out => Standing::Work(None),
            None => Standing::Apart,
        }
    }
}

/// What a tree at `path` is as found there: its repository (its context's,
/// else its remote's when on GitHub), its remote, its checked-out branch as its
/// stack when that is work (see [`Standing`]), its branches known but for a
/// checked-out one that is no work yet, which joins once it is.
pub async fn tree_meta(path: &Path, auto: bool) -> TreeMeta {
    let context = contexts::of(path).filter(|c| c.path == path);
    let found = remote(path).await;
    let repo = match &context {
        Some(context) => Some(context.repo.clone()),
        None => found.repo.clone(),
    };
    let mut known = branches(path).await;
    let mut stack = Vec::new();
    let checked_out = current(path).await;
    match (&context, checked_out) {
        (Some(context), branch) => {
            if let Some(branch) = branch {
                stack.push(Link::branch(&branch, context.base.clone(), auto));
            }
            overlay(&mut stack, context);
        }
        (None, Some(branch)) => {
            let default = default_branch(path, found.name.as_deref()).await;
            let ground = Ground {
                path,
                remote: found.name.as_deref(),
                default: default.as_deref(),
            };
            match ground.standing(&[], &branch, true).await {
                Standing::Work(base) => stack.push(Link::branch(&branch, base, auto)),
                Standing::Empty => known.retain(|known| known != &branch),
                Standing::Default | Standing::Apart => {}
            }
        }
        (None, None) => {}
    }
    TreeMeta {
        path: path.to_path_buf(),
        repo,
        remote: found.url,
        stack,
        auto,
        known,
        ..TreeMeta::default()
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

/// The git working trees directly in `dir`, by their resolved path.
pub fn children(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| store::resolve(&entry.path()))
        .filter(|path| path.is_dir() && path.join(".git").exists())
        .collect();
    found.sort();
    found
}

/// What a tree's look found changed in it.
struct Seen {
    path: PathBuf,
    repo: Option<String>,
    remote: Option<String>,
    known: Vec<String>,
    joined: Vec<Link>,
    /// Links that are no work: the default branch, joined before it was told apart.
    dropped: Vec<String>,
}

/// Looks at the tree `tree` again: its remote, and its branches made since.
/// `shared` are the branches several trees of the workspace took as theirs
/// before they were told apart: this one drops those that are not.
async fn look(tree: &TreeMeta, shared: &[String]) -> Seen {
    let path = &tree.path;
    let context = contexts::of(path).filter(|c| &c.path == path);
    let found = remote(path).await;
    let default = default_branch(path, found.name.as_deref()).await;
    let ground = Ground {
        path,
        remote: found.name.as_deref(),
        default: default.as_deref(),
    };
    let mine = context.is_none() && tree.session.is_none();
    let dropped: Vec<String> = tree
        .stack
        .iter()
        .filter(|link| mine && link.pr.is_none() && Some(link.branch.as_str()) == ground.default)
        .map(|link| link.branch.clone())
        .collect();
    let mut dropped = dropped;
    let head = current(path).await;
    for link in &tree.stack {
        let theirs = link.auto
            && link.pr.is_none()
            && shared.contains(&link.branch)
            && head.as_ref() != Some(&link.branch);
        if theirs {
            let rest: Vec<Link> = tree
                .stack
                .iter()
                .filter(|other| !shared.contains(&other.branch))
                .cloned()
                .collect();
            if !ground.of_this_tree(&rest, &link.branch).await {
                dropped.push(link.branch.clone());
            }
        }
    }
    let stack: Vec<Link> = tree
        .stack
        .iter()
        .filter(|link| !dropped.contains(&link.branch))
        .cloned()
        .collect();
    let all = branches(path).await;
    // The branch checked out is looked at even when known: one left aside as
    // another tree's may be checked out here since.
    let fresh: Vec<&String> = all
        .iter()
        .filter(|b| !tree.known.contains(b) || head.as_ref() == Some(*b))
        .collect();
    let mut joined = Vec::new();
    let mut pending = Vec::new();
    if !fresh.is_empty() {
        let elsewhere = checked_out_elsewhere(path).await;
        for branch in fresh {
            if stack.iter().any(|link| &link.branch == branch) || elsewhere.contains(branch) {
                continue;
            }
            let checked_out = head.as_ref() == Some(branch);
            // The trees of a workspace share their repository's branches: one
            // made from another tree, or fetched there, is not this tree's.
            if !checked_out && !ground.of_this_tree(&stack, branch).await {
                continue;
            }
            match ground.standing(&stack, branch, checked_out).await {
                Standing::Work(base) => joined.push(Link::branch(branch, base, true)),
                Standing::Empty => pending.push(branch.clone()),
                Standing::Default | Standing::Apart => {}
            }
        }
    }
    Seen {
        path: path.clone(),
        repo: match context {
            Some(context) => Some(context.repo),
            None => found.repo,
        },
        remote: found.url,
        known: all.into_iter().filter(|b| !pending.contains(b)).collect(),
        joined,
        dropped,
    }
}

/// Links what the agents of the named workspace at `home` made since it was
/// last looked at; whether that changed it.
pub async fn link(daemon: &Daemon, home: &Path) -> bool {
    let Some(workspace) = daemon.workspaces.by_home(home) else {
        return false;
    };
    let mut found: Vec<TreeMeta> = Vec::new();
    if workspace.made || workspace.children {
        for path in children(home) {
            let new = workspace.tree(&path).is_none() && daemon.workspaces.home_of(&path).is_none();
            if new {
                tracing::info!("{} joins the workspace {}", path.display(), workspace.name);
                found.push(tree_meta(&path, true).await);
            }
        }
    }
    let loose = |tree: &TreeMeta| -> Vec<String> {
        let links = tree.stack.iter();
        links
            .filter(|link| link.auto && link.pr.is_none())
            .map(|link| link.branch.clone())
            .collect()
    };
    let mut shared: Vec<String> = Vec::new();
    for (index, tree) in workspace.trees.iter().enumerate() {
        for branch in loose(tree) {
            let again = workspace.trees[index + 1..]
                .iter()
                .any(|other| other.repo == tree.repo && loose(other).contains(&branch));
            if again && !shared.contains(&branch) {
                shared.push(branch);
            }
        }
    }
    let mut seen = Vec::new();
    for tree in workspace.trees.iter().filter(|tree| tree.path.is_dir()) {
        seen.push(look(tree, &shared).await);
    }
    let mut linked = !found.is_empty();
    daemon.workspaces.update(|list| {
        let Some(held) = list.iter_mut().find(|w| w.home == home) else {
            return false;
        };
        let mut kept = false;
        for meta in found {
            if held.tree(&meta.path).is_none() {
                held.trees.push(meta);
                kept = true;
            }
        }
        for seen in seen {
            let Some(tree) = held.tree_mut(&seen.path) else {
                continue;
            };
            let before = (tree.repo.clone(), tree.remote.clone(), tree.stack.clone());
            tree.repo = seen.repo;
            tree.remote = seen.remote;
            tree.stack
                .retain(|link| !seen.dropped.contains(&link.branch));
            for link in seen.joined {
                if !tree.stack.iter().any(|l| l.branch == link.branch) {
                    tree.stack.push(link);
                }
            }
            let changed = before != (tree.repo.clone(), tree.remote.clone(), tree.stack.clone());
            linked |= changed;
            kept |= changed || tree.known != seen.known;
            tree.known = seen.known;
        }
        kept
    });
    let attached = prs(daemon);
    record_bases(daemon).await;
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
                // GitHub's, over what was recorded: it retargets a PR when the
                // one under it in a stack is merged.
                if let Some(base) = pr["base"].as_str() {
                    link.base = Some(base.to_owned());
                }
                changed |= *link != before;
            }
        }
        changed
    })
}

/// Records in each tree the base of the PR of the branch checked out there,
/// as `branch.<name>.gh-merge-base`, which the review of that PR is diffed
/// from: a branch checked out by hand has none, and the one recorded when the
/// tree was made is wrong once GitHub retargeted the PR. A tree is looked at
/// again only when its branch or that base changed.
pub async fn record_bases(daemon: &Daemon) {
    static RECORDED: LazyLock<Mutex<HashMap<PathBuf, (String, String)>>> =
        LazyLock::new(Mutex::default);
    let recorded = || RECORDED.lock().unwrap_or_else(PoisonError::into_inner);
    let listed = poll::cached(daemon).unwrap_or_default();
    for tree in daemon.workspaces.all().iter().flat_map(|w| &w.trees) {
        let Some(repo) = &tree.repo else {
            continue;
        };
        let Some(branch) = current(&tree.path).await else {
            continue;
        };
        // Only what GitHub lists is recorded, never what a link or a marker
        // still holds from before: the PR of the branch's link, else the PR
        // of the user's for a branch no link was made for yet (another
        // author's may be of a fork's branch of the same name).
        let linked = tree
            .stack
            .iter()
            .find(|link| link.branch == branch)
            .and_then(|link| link.pr);
        let based = listed
            .iter()
            .find(|pr| {
                let same = match linked {
                    Some(number) => pr["number"].as_u64() == Some(number),
                    None => {
                        pr["branch"].as_str() == Some(branch.as_str())
                            && pr["roles"]
                                .as_array()
                                .is_some_and(|roles| roles.iter().any(|role| role == "authored"))
                    }
                };
                same && pr["repo"]
                    .as_str()
                    .is_some_and(|r| contexts::same_repo(r, repo))
            })
            .and_then(|pr| pr["base"].as_str().map(str::to_owned));
        let Some(base) = based else {
            continue;
        };
        let now = (branch, base);
        if recorded().get(&tree.path) == Some(&now) {
            continue;
        }
        let key = format!("branch.{}.gh-merge-base", now.0);
        let had = git(&tree.path, &["config", "--get", &key]).await;
        if had.as_deref().map(str::trim) != Some(now.1.as_str())
            && git(&tree.path, &["config", &key, &now.1]).await.is_none()
        {
            continue;
        }
        recorded().insert(tree.path.clone(), now);
    }
}

/// Learns what became of the stacks' PRs the list of open ones no longer has,
/// then tidies up after those that were merged or closed: unless its branch
/// is the one checked out in its tree, such a PR leaves the stack, and the
/// checkout made for its review goes. Whether that changed any. One query
/// per repository that has such PRs.
pub async fn settle(daemon: &Daemon) -> bool {
    let listed = poll::cached(daemon).unwrap_or_default();
    let open = |repo: &str, number: u64| {
        listed.iter().any(|pr| {
            pr["number"].as_u64() == Some(number)
                && pr["repo"]
                    .as_str()
                    .is_some_and(|r| contexts::same_repo(r, repo))
        })
    };
    let done = |link: &Link| matches!(link.state.as_deref(), Some("MERGED" | "CLOSED"));
    let mut unknown: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    let mut heads: HashMap<PathBuf, Option<String>> = HashMap::new();
    let trees: Vec<TreeMeta> = daemon
        .workspaces
        .list()
        .iter()
        .flat_map(|w| w.trees.clone())
        .collect();
    for tree in &trees {
        let Some(repo) = &tree.repo else {
            continue;
        };
        for link in &tree.stack {
            let Some(number) = link.pr else {
                continue;
            };
            if !done(link) && !open(repo, number) {
                unknown.entry(repo.to_lowercase()).or_default().push(number);
            }
        }
        if tree.stack.iter().any(|link| link.pr.is_some()) {
            heads.insert(tree.path.clone(), current(&tree.path).await);
        }
    }
    let mut seen: HashMap<(String, u64), Value> = HashMap::new();
    for (repo, mut numbers) in unknown {
        numbers.sort_unstable();
        numbers.dedup();
        match contexts::seen(daemon, &repo, &numbers).await {
            Ok(found) => {
                for number in numbers {
                    seen.insert((repo.clone(), number), found[format!("pr{number}")].clone());
                }
            }
            Err(error) => tracing::debug!("the PRs of {repo} were not asked: {}", error.message),
        }
    }
    let mut gone: Vec<(String, u64)> = Vec::new();
    let changed = daemon.workspaces.update(|list| {
        let mut changed = false;
        for tree in list.iter_mut().flat_map(|w| w.trees.iter_mut()) {
            let Some(repo) = tree.repo.clone() else {
                continue;
            };
            for link in &mut tree.stack {
                let found = link.pr.and_then(|n| seen.get(&(repo.to_lowercase(), n)));
                if let Some(state) = found.and_then(|pr| pr["state"].as_str()) {
                    let before = link.clone();
                    link.state = Some(state.to_owned());
                    link.draft = found.and_then(|pr| pr["isDraft"].as_bool()).or(link.draft);
                    changed |= *link != before;
                }
            }
            let Some(head) = heads.get(&tree.path) else {
                continue;
            };
            let before = tree.stack.len();
            tree.stack.retain(|link| {
                let leaves =
                    link.pr.is_some() && done(link) && head.as_deref() != Some(&link.branch);
                if let (true, Some(number)) = (leaves, link.pr) {
                    gone.push((repo.clone(), number));
                }
                !leaves
            });
            changed |= tree.stack.len() != before;
        }
        changed
    });
    for (repo, number) in gone {
        let checkout = contexts::checkouts(&daemon.data)
            .into_iter()
            .find(|c| c.number == Some(number) && contexts::same_repo(&c.repo, &repo));
        if let Some(checkout) = checkout
            && let Err(error) = contexts::release_checkout(daemon, &checkout.path, false).await
        {
            tracing::debug!(
                "the review checkout of {repo}#{number} stays: {}",
                error.message
            );
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_repo_is_on_github_only_when_its_remote_is() {
        let none: [String; 0] = [];
        for url in [
            "https://github.com/acme/widget.git",
            "https://github.com/acme/widget",
            "https://github.com/acme/widget/",
            "https://x-access-token:secret@github.com/acme/widget.git",
            "http://GitHub.com/acme/widget.git",
            "git@github.com:acme/widget.git",
            "github.com:acme/widget",
            "ssh://git@github.com/acme/widget.git",
            "ssh://git@ssh.github.com:443/acme/widget.git",
            "git://github.com/acme/widget.git",
        ] {
            assert_eq!(
                github_repo(url, &none).as_deref(),
                Some("acme/widget"),
                "{url}"
            );
        }
        for url in [
            "/home/me/remotes/beta",
            "../beta.git",
            "file:///srv/git/acme/widget.git",
            "https://gitlab.com/acme/widget.git",
            "git@gitlab.com:acme/widget.git",
            "https://github.com/acme/widget/extra",
            "https://github.com/acme",
            "https://github.com.evil.example/acme/widget",
            "https://ghe.example.com/acme/widget.git",
        ] {
            assert_eq!(github_repo(url, &none), None, "{url}");
        }
        let hosts =
            hosts_of("github.com:\n    user: me\nghe.example.com:\n    git_protocol: ssh\n");
        assert_eq!(hosts, ["github.com", "ghe.example.com"]);
        assert_eq!(
            github_repo("git@GHE.example.com:team/tool.git", &hosts).as_deref(),
            Some("team/tool")
        );
    }

    #[test]
    fn credentials_are_stripped_from_remotes() {
        assert_eq!(
            without_credentials("https://me:ghp_secret@github.com/acme/widget.git"),
            "https://github.com/acme/widget.git"
        );
        assert_eq!(
            without_credentials("https://ghp_token@gitlab.com/acme/widget"),
            "https://gitlab.com/acme/widget"
        );
        assert_eq!(
            without_credentials("ssh://git:pass@host.example/x.git"),
            "ssh://host.example/x.git"
        );
        for kept in [
            "ssh://git@host.example/x.git",
            "git@github.com:acme/widget.git",
            "/srv/git/x.git",
        ] {
            assert_eq!(without_credentials(kept), kept);
        }
    }
}

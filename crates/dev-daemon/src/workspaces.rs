//! Workspaces: the unit of work. A workspace holds the sessions (their
//! conversations are keyed by its home) and any number of git trees, each a
//! working tree on a branch of some repository, carrying a stack: the chain of
//! branches, and their PRs, that build on each other.
//!
//! A named workspace is made by the user, with a home of dev's own at
//! `workspaces/<dir>` of the data dir (its trees beneath it, one directory each),
//! or adopting an existing folder as its home and first tree (the trees added
//! later go to `workspaces/<dir>`). They are kept in `workspaces.json` in the
//! state dir. Every other home is a workspace of one tree without a name: a
//! context of old (a PR or branch worktree under `worktrees/`), or a folder with
//! a stored conversation; nothing is kept for those.
//!
//! What an agent of the workspace makes joins it (see [`link`]): a repository
//! that appears in the home becomes a tree, a branch made in a tree joins its
//! stack, and the PR of a stack's branch, once known, is attached.

pub mod bases;
pub mod link;
pub mod trees;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::changes::Review;
use crate::contexts::{self, Context};
use crate::root::Layout;
use crate::state::{Daemon, lock, now};
use crate::store;
use crate::wire::RpcError;

const FILE: &str = "workspaces.json";
/// Where the homes of the workspaces dev makes go, in the data dir.
pub const WORKSPACES: &str = "workspaces";

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Workspace {
    pub name: String,
    /// Resolved.
    pub home: PathBuf,
    /// Its home is dev's own `dir`; else an adopted folder.
    #[serde(default)]
    pub made: bool,
    /// Where the trees dev makes for it go: `workspaces/<dir>` of the data
    /// dir, named once and kept across renames.
    pub dir: PathBuf,
    #[serde(default)]
    pub trees: Vec<TreeMeta>,
    #[serde(default)]
    pub created: u64,
    /// An adopted folder whose direct children that are git working trees are
    /// its trees, those that appear later too.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub children: bool,
    /// The workspace of another host this one holds sessions for: it is that
    /// workspace's, found by it and never by its own name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub of: Option<Of>,
    /// The workspaces of other hosts that hold sessions for this one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub satellites: Vec<Satellite>,
}

/// A workspace of another host, as that host names it.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Of {
    /// The id of its host's daemon (`dev/host`).
    pub host: String,
    /// Its home there.
    pub home: String,
    pub name: String,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Satellite {
    pub host: String,
    pub home: String,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct TreeMeta {
    /// Resolved.
    pub path: PathBuf,
    /// `owner/name` on GitHub: only when its remote is a GitHub one (see
    /// [`link::github_repo`]), or it is a context.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// The URL of its remote, credentials stripped; `None` without a remote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<String>,
    /// An existing working tree the user linked by its path: removing it only
    /// unlinks it, wherever it is.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub linked: bool,
    /// Its stack, bottom first.
    #[serde(default)]
    pub stack: Vec<Link>,
    /// An agent of the workspace made it; the user added the others.
    #[serde(default)]
    pub auto: bool,
    /// The local branches when last looked at, so that new ones stand out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub known: Vec<String>,
    /// It is the worktree of a session of the workspace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionTree>,
    /// Its branch started from a branch of another host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<bases::Origin>,
}

/// What makes a tree a session's own worktree.
#[derive(Clone, Serialize, Deserialize)]
pub struct SessionTree {
    /// The session's id.
    pub id: String,
    /// The tree it was made from, and its branch then.
    pub from: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
}

/// A branch of a stack, and its PR once known.
#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct Link {
    pub branch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<u64>,
    /// What its PR was last seen as: `OPEN`, `CLOSED` or `MERGED`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft: Option<bool>,
    /// Joined automatically.
    #[serde(default)]
    pub auto: bool,
}

impl Link {
    pub fn branch(branch: &str, base: Option<String>, auto: bool) -> Self {
        Self {
            branch: branch.to_owned(),
            base,
            pr: None,
            state: None,
            draft: None,
            auto,
        }
    }

    fn entry(&self) -> Value {
        let mut entry = json!({ "branch": self.branch });
        if let Some(base) = &self.base {
            entry["base"] = base.as_str().into();
        }
        if let Some(pr) = self.pr {
            entry["pr"] = pr.into();
        }
        if let Some(state) = &self.state {
            entry["state"] = state.as_str().into();
        }
        if let Some(draft) = self.draft {
            entry["draft"] = draft.into();
        }
        if self.auto {
            entry["auto"] = true.into();
        }
        entry
    }
}

impl Workspace {
    pub fn tree(&self, path: &Path) -> Option<&TreeMeta> {
        self.trees.iter().find(|tree| tree.path == path)
    }

    pub fn tree_mut(&mut self, path: &Path) -> Option<&mut TreeMeta> {
        self.trees.iter_mut().find(|tree| tree.path == path)
    }

    /// Where its agents work: its trees that exist, and the first of them that
    /// is no session's own for a home of dev's own (the harnesses read a
    /// repository's instructions and settings from their cwd alone), its home
    /// for an adopted one.
    pub fn layout(&self) -> Layout {
        let existing = || self.trees.iter().filter(|tree| tree.path.is_dir());
        let trees: Vec<PathBuf> = existing().map(|tree| tree.path.clone()).collect();
        let owned: Vec<(PathBuf, String)> = existing()
            .filter_map(|tree| Some((tree.path.clone(), tree.session.as_ref()?.id.clone())))
            .collect();
        let first = existing().find(|tree| tree.session.is_none());
        let cwd = match first {
            Some(first) if self.made => first.path.clone(),
            _ => self.home.clone(),
        };
        Layout {
            home: self.home.clone(),
            trees,
            cwd,
            name: Some(self.name.clone()),
            owned,
        }
    }

    /// A directory name free in `dir` for a new tree of `repo` (`owner/name`):
    /// the repository's name, suffixed from the second on.
    pub fn free_tree_path(&self, repo: &str) -> PathBuf {
        let name = repo.rsplit('/').next().unwrap_or(repo);
        (1..)
            .map(|n| match n {
                1 => self.dir.join(name),
                n => self.dir.join(format!("{name}-{n}")),
            })
            .find(|path| !path.exists() && self.tree(path).is_none())
            .expect("some name is free")
    }
}

/// The named workspaces, as kept in the state dir.
pub struct Workspaces {
    file: PathBuf,
    list: Mutex<Vec<Workspace>>,
}

#[derive(Serialize, Deserialize, Default)]
struct Kept {
    workspaces: Vec<Workspace>,
}

impl Workspaces {
    /// What is kept in `state`, the daemon's state dir.
    pub fn load(state: &Path) -> Self {
        let file = state.join(FILE);
        let list = match std::fs::read(&file) {
            Ok(bytes) => match serde_json::from_slice::<Kept>(&bytes) {
                Ok(kept) => kept.workspaces,
                Err(error) => {
                    tracing::warn!("cannot read {}: {error}", file.display());
                    Vec::new()
                }
            },
            Err(_) => Vec::new(),
        };
        Self {
            file,
            list: Mutex::new(list),
        }
    }

    fn list(&self) -> MutexGuard<'_, Vec<Workspace>> {
        lock(&self.list)
    }

    pub fn all(&self) -> Vec<Workspace> {
        self.list().clone()
    }

    /// Changes the workspaces with `change`, then keeps them, replaced at once.
    pub fn change<T>(&self, change: impl FnOnce(&mut Vec<Workspace>) -> T) -> T {
        let mut list = self.list();
        let result = change(&mut list);
        self.keep(&list);
        result
    }

    /// Changes the workspaces with `change`, and keeps them if it says it
    /// changed them; whether it did.
    pub fn update(&self, change: impl FnOnce(&mut Vec<Workspace>) -> bool) -> bool {
        let mut list = self.list();
        let changed = change(&mut list);
        if changed {
            self.keep(&list);
        }
        changed
    }

    fn keep(&self, list: &[Workspace]) {
        let kept = Kept {
            workspaces: list.to_vec(),
        };
        let bytes = serde_json::to_vec_pretty(&kept).expect("workspaces serialize");
        if let Err(error) = store::write_private(&self.file, &bytes) {
            tracing::warn!(
                "cannot keep the workspaces in {}: {error}",
                self.file.display()
            );
        }
    }

    /// The home of the named workspace whose home or tree `path` is.
    pub fn home_of(&self, path: &Path) -> Option<PathBuf> {
        self.list()
            .iter()
            .find(|w| w.home == path || w.tree(path).is_some())
            .map(|w| w.home.clone())
    }

    pub fn by_home(&self, home: &Path) -> Option<Workspace> {
        self.list().iter().find(|w| w.home == home).cloned()
    }

    /// The named workspace `key` names: its name, or its home or a tree's path.
    pub fn find(&self, key: &str) -> Option<Workspace> {
        let list = self.list();
        let path = Path::new(key);
        list.iter()
            .find(|w| w.name == key)
            .or_else(|| {
                path.is_absolute()
                    .then(|| {
                        let path = store::resolve(path);
                        list.iter()
                            .find(|w| w.home == path || w.tree(&path).is_some())
                    })
                    .flatten()
            })
            .cloned()
    }
}

/// Why `name` cannot name a workspace, if it cannot.
pub fn invalid_name(name: &str) -> Option<&'static str> {
    if name.trim().is_empty() || name.chars().count() > 64 {
        Some("a workspace name has 1 to 64 characters")
    } else if name.chars().any(char::is_control) {
        Some("a workspace name has no control characters")
    } else {
        None
    }
}

/// `name` as a directory name: what is not alphanumeric, `-`, `_` or `.` becomes `-`.
pub fn slug(name: &str) -> String {
    let slug: String = name
        .trim()
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let slug = slug.trim_start_matches('.').to_owned();
    if slug.is_empty() {
        "workspace".to_owned()
    } else {
        slug
    }
}

/// A workspace as `dev/workspaces` lists it, the state of its trees' work
/// trees aside.
struct Listed {
    entry: Value,
    /// The paths of the entry's trees, in its order.
    trees: Vec<PathBuf>,
}

/// The name a context of old is listed under: its PR, else its branch.
fn context_name(context: &Context) -> String {
    match (context.number, &context.branch) {
        (Some(number), _) => format!("{}#{number}", context.repo),
        (None, Some(branch)) => format!("{}:{branch}", context.repo),
        (None, None) => context.repo.clone(),
    }
}

/// The branch checked out in the working tree at `path`, as its `HEAD` file
/// says: no git run. `None` when detached or unreadable.
fn checked_out(path: &Path) -> Option<String> {
    let dot_git = path.join(".git");
    let admin = if dot_git.is_dir() {
        dot_git
    } else {
        let link = std::fs::read_to_string(&dot_git).ok()?;
        let admin = PathBuf::from(link.trim().strip_prefix("gitdir: ")?);
        if admin.is_absolute() {
            admin
        } else {
            path.join(admin)
        }
    };
    let head = std::fs::read_to_string(admin.join("HEAD")).ok()?;
    head.trim()
        .strip_prefix("ref: refs/heads/")
        .map(str::to_owned)
}

fn tree_entry(daemon: &Daemon, path: &Path, layout: &Layout) -> Value {
    let review = daemon.tree(path).review().unwrap_or_default();
    let mut entry = json!({
        "path": path,
        "review": review.hunks,
        "review_files": review.files,
        "branch": checked_out(path),
    });
    if let Some(head) = daemon.tree(path).head() {
        entry["head"] = head.into();
    }
    if layout.cwd == path {
        entry["cwd"] = true.into();
    }
    if !path.is_dir() {
        entry["missing"] = true.into();
    }
    entry
}

/// The session `id` of the workspace at `home`, as its tree's entry names it:
/// `{id, name}`, the name `null` while its conversations are not loaded.
fn session_of(daemon: &Daemon, home: &Path, id: &str) -> Value {
    let name = daemon.loaded(home).and_then(|root| root.name_of(id));
    json!({ "id": id, "name": name })
}

/// The named workspace `workspace` as listed; a PR of a stack that has one of
/// the review `checkouts` says where, as `checkout`.
fn named(daemon: &Daemon, workspace: &Workspace, checkouts: &[contexts::Context]) -> Listed {
    let layout = workspace.layout();
    let trees: Vec<Value> = workspace
        .trees
        .iter()
        .map(|tree| {
            let mut entry = tree_entry(daemon, &tree.path, &layout);
            let context = contexts::of(&tree.path).filter(|c| c.path == tree.path);
            entry["kind"] = match &context {
                Some(_) => "worktree",
                None if tree.path == workspace.home => "home",
                None => "clone",
            }
            .into();
            if let Some(repo) = &tree.repo {
                entry["repo"] = repo.as_str().into();
            }
            if let Some(remote) = &tree.remote {
                entry["remote"] = remote.as_str().into();
            }
            if tree.linked {
                entry["linked"] = true.into();
            }
            let mut stack = tree.stack.clone();
            if let Some(context) = &context {
                link::overlay(&mut stack, context);
            }
            let links = stack.iter().map(|link| {
                let mut entry = link.entry();
                let checkout = checkouts.iter().find(|c| {
                    c.number.is_some()
                        && c.number == link.pr
                        && tree
                            .repo
                            .as_deref()
                            .is_some_and(|repo| contexts::same_repo(&c.repo, repo))
                });
                if let Some(checkout) = checkout {
                    entry["checkout"] = json!(checkout.path);
                }
                entry
            });
            entry["stack"] = links.collect::<Vec<_>>().into();
            if tree.auto {
                entry["auto"] = true.into();
            }
            if let Some(session) = &tree.session {
                entry["session"] = session_of(daemon, &workspace.home, &session.id);
                entry["from"] = json!({ "tree": session.from, "branch": session.base });
            }
            if let Some(origin) = &tree.origin {
                entry["origin"] = origin.entry(daemon);
            }
            entry
        })
        .collect();
    let mut entry = json!({
        "name": workspace.name,
        "home": workspace.home,
        "kind": if workspace.made { "made" } else { "adopted" },
        "cwd": layout.cwd,
        "trees": trees,
    });
    if !workspace.home.is_dir() {
        entry["missing"] = true.into();
    }
    if let Some(of) = &workspace.of {
        entry["of"] = json!(of);
    }
    if !workspace.satellites.is_empty() {
        entry["satellites"] = json!(workspace.satellites);
    }
    Listed {
        entry,
        trees: workspace.trees.iter().map(|t| t.path.clone()).collect(),
    }
}

/// A context of old, a workspace of its one tree.
fn context(daemon: &Daemon, context: &Context) -> Listed {
    let layout = Layout::single(&context.path);
    let mut tree = tree_entry(daemon, &context.path, &layout);
    tree["kind"] = "worktree".into();
    tree["repo"] = context.repo.as_str().into();
    let mut stack = Vec::new();
    link::overlay(&mut stack, context);
    tree["stack"] = stack.iter().map(Link::entry).collect::<Vec<_>>().into();
    Listed {
        entry: json!({
            "name": context_name(context),
            "home": context.path,
            "kind": "context",
            "cwd": context.path,
            "trees": [tree],
        }),
        trees: vec![context.path.clone()],
    }
}

/// A folder with a stored conversation, a workspace of itself.
fn folder(daemon: &Daemon, path: &Path) -> Listed {
    let layout = Layout::single(path);
    let git = path.ancestors().any(|dir| dir.join(".git").exists());
    let trees: Vec<Value> = if git {
        let mut tree = tree_entry(daemon, path, &layout);
        tree["kind"] = "home".into();
        vec![tree]
    } else {
        Vec::new()
    };
    let name = path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    let mut entry = json!({
        "name": name,
        "home": path,
        "kind": "folder",
        "cwd": path,
        "trees": trees,
    });
    if !path.is_dir() {
        entry["missing"] = true.into();
    }
    Listed {
        entry,
        trees: if git {
            vec![path.to_path_buf()]
        } else {
            Vec::new()
        },
    }
}

/// Every workspace: the named ones by name, then the contexts, then the
/// folders. No git run, no network.
fn every(daemon: &Daemon) -> Vec<Listed> {
    let named_list = daemon.workspaces.all();
    let mut sorted = named_list.clone();
    sorted.sort_by_key(|w| w.name.to_lowercase());
    let taken = |path: &Path| {
        named_list
            .iter()
            .any(|w| w.home == path || w.tree(path).is_some())
    };
    let checkouts = contexts::checkouts(&daemon.data);
    let mut listed: Vec<Listed> = sorted
        .iter()
        .map(|w| named(daemon, w, &checkouts))
        .collect();
    listed.extend(
        contexts::scan(&daemon.data)
            .iter()
            .filter(|c| !taken(&c.path))
            .map(|c| context(daemon, c)),
    );
    let dev_owned = [
        daemon.data.join(contexts::WORKTREES),
        daemon.data.join(WORKSPACES),
    ];
    for stored in daemon.stored_roots() {
        if dev_owned.iter().any(|dir| stored.root.starts_with(dir)) || taken(&stored.root) {
            continue;
        }
        listed.push(folder(daemon, &stored.root));
    }
    for item in &mut listed {
        let home = PathBuf::from(item.entry["home"].as_str().unwrap_or_default());
        item.entry["sessions"] = daemon.sessions_of(&home);
    }
    listed
}

/// What `dev/workspaces/changed` tells: [`list`] without the state of the
/// work trees. No git run.
pub fn listed(daemon: &Daemon) -> Value {
    let entries: Vec<Value> = every(daemon).into_iter().map(|l| l.entry).collect();
    json!({ "workspaces": entries })
}

/// Forgets the trees of the workspaces dev made whose directory is gone from
/// the workspace's own, deleted by hand or by a git command: a tree that is
/// nowhere is no line of the workspace. A workspace whose directory is not
/// there, as on a disk not mounted, is left as it is.
fn prune(daemon: &Daemon) {
    let pruned = daemon.workspaces.update(|list| {
        let mut changed = false;
        for workspace in list.iter_mut().filter(|w| w.made) {
            let dir = workspace.dir.clone();
            if !dir.is_dir() {
                continue;
            }
            let before = workspace.trees.len();
            workspace
                .trees
                .retain(|tree| !tree.path.starts_with(&dir) || tree.path.exists());
            if workspace.trees.len() != before {
                tracing::info!(
                    "forgot {} trees of {} that are gone",
                    before - workspace.trees.len(),
                    workspace.name
                );
                changed = true;
            }
        }
        changed
    });
    if pruned {
        for workspace in daemon.workspaces.all() {
            daemon.relayout(&workspace.home);
        }
    }
}

/// `dev/workspaces`: every workspace with its trees, each with the state of its
/// work tree against its upstream. No network. The heads it finds moved, by a
/// commit made outside dev, are told as any change of the workspaces is.
pub async fn list(daemon: &Daemon) -> Result<Value, RpcError> {
    prune(daemon);
    let paths: Vec<PathBuf> = every(daemon).into_iter().flat_map(|l| l.trees).collect();
    let statuses = futures::future::join_all(paths.iter().map(|path| contexts::status(path))).await;
    for (path, status) in paths.iter().zip(&statuses) {
        if let Ok(status) = status {
            daemon.tree(path).set_head(status.head.clone());
        }
    }
    changed(daemon);
    let mut listed = every(daemon);
    let statuses: HashMap<PathBuf, _> = paths.into_iter().zip(statuses).collect();
    for item in &mut listed {
        let Some(trees) = item.entry["trees"].as_array_mut() else {
            continue;
        };
        for tree in trees.iter_mut() {
            let path = tree["path"].as_str().map(PathBuf::from);
            match path.and_then(|path| statuses.get(&path)) {
                Some(Ok(status)) => {
                    tree["branch"] = status.branch.clone().into();
                    tree["head"] = status.head.clone().into();
                    tree["dirty"] = status.dirty.into();
                    tree["ahead"] = status.ahead.into();
                    tree["behind"] = status.behind.into();
                }
                Some(Err(error)) => tree["error"] = format!("{error:#}").into(),
                None => {}
            }
        }
    }
    let entries: Vec<Value> = listed.into_iter().map(|l| l.entry).collect();
    Ok(json!({ "workspaces": entries }))
}

/// The entry of the workspace whose home is `home`, as listed.
pub fn entry(daemon: &Daemon, home: &Path) -> Value {
    every(daemon)
        .into_iter()
        .map(|l| l.entry)
        .find(|entry| entry["home"].as_str().map(Path::new) == Some(home))
        .unwrap_or(Value::Null)
}

/// What waits for review in the trees of `layout`.
pub fn review(daemon: &Daemon, layout: &Layout) -> Review {
    let mut total = Review::default();
    for tree in &layout.trees {
        let review = daemon.tree(tree).review().unwrap_or_default();
        total.hunks += review.hunks;
        total.files += review.files;
        total.additions += review.additions;
        total.deletions += review.deletions;
    }
    total
}

#[derive(Deserialize)]
pub struct Create {
    name: String,
    /// A folder to adopt as its home and first tree; `~/` is the home
    /// directory of the daemon's user.
    adopt: Option<String>,
    /// With `adopt`: the folder is made when it does not exist.
    #[serde(default)]
    make: bool,
    /// With `adopt`, a folder that is no repository but holds clones: its
    /// direct children that are git working trees are its trees.
    #[serde(default)]
    adopt_children: bool,
    /// A first tree, as `dev/workspace/addTree` takes it.
    #[serde(flatten)]
    tree: trees::Add,
    /// The workspace of another host it holds sessions for. The one made for
    /// it before is answered again, and a name taken here gets a number.
    of: Option<Of>,
}

#[derive(Deserialize)]
pub struct AddSatellite {
    workspace: String,
    /// Not at the top of the params, where `host` names the peer to ask.
    satellite: Satellite,
}

/// `dev/workspace/satellite`: the named workspace has sessions in the workspace
/// `satellite`, made for it at `home` of the host `host`.
pub fn satellite(daemon: &Daemon, add: AddSatellite) -> Result<Value, RpcError> {
    let found = daemon
        .workspaces
        .find(&add.workspace)
        .ok_or_else(|| RpcError::new(format!("there is no workspace {}", add.workspace)))?;
    let added = daemon.workspaces.update(|list| {
        let Some(workspace) = list.iter_mut().find(|w| w.home == found.home) else {
            return false;
        };
        if workspace.satellites.contains(&add.satellite) {
            return false;
        }
        workspace.satellites.push(add.satellite.clone());
        true
    });
    if added {
        changed(daemon);
    }
    Ok(json!({}))
}

/// `dev/workspace/create`: a named workspace, with a home of dev's own (and a
/// first tree if one is given) or the folder `adopt`.
pub async fn create(
    daemon: &Daemon,
    outbox: &crate::state::Outbox,
    create: Create,
) -> Result<Value, RpcError> {
    let mut name = create.name.trim().to_owned();
    if let Some(why) = invalid_name(&name) {
        return Err(RpcError::invalid_params(format!("{name:?}: {why}")));
    }
    if let Some(of) = &create.of {
        if create.adopt.is_some() {
            return Err(RpcError::invalid_params(
                "a workspace for one of another host is dev's own: no folder to adopt",
            ));
        }
        let all = daemon.workspaces.all();
        if let Some(made) = all.iter().find(|w| {
            w.of.as_ref()
                .is_some_and(|other| other.host == of.host && other.home == of.home)
        }) {
            return Ok(json!({ "name": made.name, "home": made.home, "kind": "made", "of": of }));
        }
        name = (1..)
            .map(|n| match n {
                1 => name.clone(),
                n => format!("{name}-{n}"),
            })
            .find(|free| all.iter().all(|w| &w.name != free))
            .expect("some name is free");
    }
    if daemon.workspaces.find(&name).is_some() {
        return Err(RpcError::new(format!(
            "a workspace is named {name} already"
        )));
    }
    let root = daemon.data.join(WORKSPACES);
    let free_dir = |slug: &str| {
        let taken = daemon.workspaces.all();
        (1..)
            .map(|n| match n {
                1 => root.join(slug),
                n => root.join(format!("{slug}-{n}")),
            })
            .find(|dir| !dir.exists() && taken.iter().all(|w| &w.dir != dir))
            .expect("some name is free")
    };
    if create.adopt_children && create.adopt.is_none() {
        return Err(RpcError::invalid_params(
            "adopt_children goes with adopt, the folder whose children to adopt",
        ));
    }
    let mut skipped: Vec<Value> = Vec::new();
    let workspace = match create.adopt {
        Some(folder) => {
            if !create.tree.is_empty() {
                return Err(RpcError::invalid_params(
                    "adopt a folder, or give a first tree: not both",
                ));
            }
            let folder = match (folder.strip_prefix("~/"), std::env::var_os("HOME")) {
                (Some(rest), Some(home)) => Path::new(&home).join(rest).display().to_string(),
                _ => folder,
            };
            let path = Path::new(&folder);
            if create.make && path.is_absolute() && !path.exists() {
                std::fs::create_dir_all(path)
                    .map_err(|error| RpcError::new(format!("cannot make {folder}: {error}")))?;
            }
            if !path.is_absolute() || !path.is_dir() {
                return Err(RpcError::invalid_params(format!(
                    "{folder} is not an absolute path to a folder"
                )));
            }
            let home = store::resolve(path);
            if let Some(owner) = daemon.workspaces.home_of(&home) {
                return Err(RpcError::new(format!(
                    "{} is in the workspace at {} already",
                    home.display(),
                    owner.display()
                )));
            }
            let repo = crate::snapshot::Repo::open(&home).await.is_ok();
            let mut trees = Vec::new();
            if create.adopt_children {
                if repo {
                    return Err(RpcError::invalid_params(format!(
                        "{} is in a git repository: adopt it without adopt_children",
                        home.display()
                    )));
                }
                for path in link::children(&home) {
                    match daemon.workspaces.home_of(&path) {
                        Some(owner) => {
                            skipped.push(json!({ "path": path, "reason": format!("in the workspace at {} already", owner.display()) }));
                        }
                        None if store::has_conversation(daemon.sessions_dir(), &path) => {
                            skipped.push(json!({ "path": path, "reason": "it has a conversation of its own" }));
                        }
                        None => trees.push(link::tree_meta(&path, false).await),
                    }
                }
            } else if repo {
                trees.push(link::tree_meta(&home, false).await);
            }
            Workspace {
                name: name.clone(),
                dir: free_dir(&slug(&name)),
                home,
                made: false,
                trees,
                created: now(),
                children: create.adopt_children,
                of: None,
                satellites: Vec::new(),
            }
        }
        None => {
            let dir = free_dir(&slug(&name));
            std::fs::create_dir_all(&dir).map_err(|error| {
                RpcError::new(format!("cannot make {}: {error}", dir.display()))
            })?;
            let dir = store::resolve(&dir);
            Workspace {
                name: name.clone(),
                home: dir.clone(),
                dir,
                made: true,
                trees: Vec::new(),
                created: now(),
                children: false,
                of: create.of.clone(),
                satellites: Vec::new(),
            }
        }
    };
    let home = workspace.home.clone();
    let first = !create.tree.is_empty();
    daemon.workspaces.change(|list| list.push(workspace));
    daemon.relayout(&home);
    tracing::info!("made the workspace {name} at {}", home.display());
    if first {
        let added = trees::add(daemon, outbox, &home, create.tree, None).await;
        if let Err(error) = added {
            changed(daemon);
            return Err(RpcError::new(format!(
                "the workspace {name} was made, without its first tree: {}",
                error.message
            )));
        }
    }
    changed(daemon);
    let mut made = entry(daemon, &home);
    if !skipped.is_empty() {
        made["skipped"] = skipped.into();
    }
    Ok(made)
}

#[derive(Deserialize)]
pub struct Rename {
    workspace: String,
    name: String,
}

/// `dev/workspace/rename`. A workspace without a name gets one: it is kept from
/// then on, adopted as it is.
pub async fn rename(daemon: &Daemon, rename: Rename) -> Result<Value, RpcError> {
    let name = rename.name.trim().to_owned();
    if let Some(why) = invalid_name(&name) {
        return Err(RpcError::invalid_params(format!("{name:?}: {why}")));
    }
    if let Some(other) = daemon.workspaces.find(&name)
        && Some(&other.home)
            != daemon
                .workspaces
                .find(&rename.workspace)
                .as_ref()
                .map(|w| &w.home)
    {
        return Err(RpcError::new(format!(
            "a workspace is named {name} already"
        )));
    }
    let home = match daemon.workspaces.find(&rename.workspace) {
        Some(workspace) => {
            daemon.workspaces.change(|list| {
                if let Some(held) = list.iter_mut().find(|w| w.home == workspace.home) {
                    held.name = name.clone();
                }
            });
            workspace.home
        }
        None => {
            let home = unnamed(daemon, &rename.workspace)?;
            let mut trees = Vec::new();
            if crate::snapshot::Repo::open(&home).await.is_ok() {
                trees.push(link::tree_meta(&home, false).await);
            }
            let root = daemon.data.join(WORKSPACES);
            let slug = slug(&name);
            let dir = (1..)
                .map(|n| match n {
                    1 => root.join(&slug),
                    n => root.join(format!("{slug}-{n}")),
                })
                .find(|dir| !dir.exists())
                .expect("some name is free");
            daemon.workspaces.change(|list| {
                list.push(Workspace {
                    name: name.clone(),
                    home: home.clone(),
                    made: false,
                    dir,
                    trees,
                    created: now(),
                    children: false,
                    of: None,
                    satellites: Vec::new(),
                });
            });
            home
        }
    };
    daemon.relayout(&home);
    changed(daemon);
    Ok(entry(daemon, &home))
}

/// The home of the workspace without a name `key` is: a context's path or a
/// folder with a stored conversation.
fn unnamed(daemon: &Daemon, key: &str) -> Result<PathBuf, RpcError> {
    let path = Path::new(key);
    let unknown = || RpcError::new(format!("there is no workspace {key}"));
    if !path.is_absolute() {
        return Err(unknown());
    }
    let path = store::resolve(path);
    let known = contexts::of(&path).is_some_and(|c| c.path == path)
        || store::has_conversation(daemon.sessions_dir(), &path);
    if known { Ok(path) } else { Err(unknown()) }
}

#[derive(Deserialize)]
pub struct Delete {
    workspace: String,
    #[serde(default)]
    confirm: bool,
    #[serde(default)]
    force: bool,
}

/// `dev/workspace/delete`: deletes the workspace, its trees of dev's own and
/// its stored conversation; an adopted home stays where it is. Refused without
/// `confirm`, and without `force` while it holds work a deletion would lose:
/// uncommitted or unpushed work in a tree, a turn running, an unsubmitted
/// review, a stored conversation.
pub async fn delete(daemon: &Daemon, delete: Delete) -> Result<Value, RpcError> {
    if !delete.confirm {
        return Err(RpcError::new(format!(
            "deleting the workspace {} loses its sessions and the trees dev made for it: ask the user, then send confirm: true",
            delete.workspace
        )));
    }
    let Some(workspace) = daemon.workspaces.find(&delete.workspace) else {
        let home = unnamed(daemon, &delete.workspace)?;
        return delete_unnamed(daemon, &home, delete.force).await;
    };
    let home = workspace.home.clone();
    if !delete.force {
        if store::has_conversation(daemon.sessions_dir(), &home) {
            return Err(RpcError::new(format!(
                "the workspace {} is kept: it has a stored conversation; delete it with force to lose that",
                workspace.name
            )));
        }
        let deleted = workspace
            .trees
            .iter()
            .filter(|t| t.path != home && trees::deletes(daemon, t));
        for tree in deleted {
            if let Some(why) = trees::unsafe_to_remove(daemon, &tree.path).await {
                return Err(RpcError::new(format!(
                    "the workspace {} is kept: its tree {} {why}; delete it with force to lose that",
                    workspace.name,
                    tree.path.display()
                )));
            }
        }
    }
    for isolated in crate::isolation::owned(&workspace) {
        crate::isolation::remove(daemon, &home, &isolated).await;
    }
    let shared = workspace
        .trees
        .iter()
        .filter(|t| t.path != home && t.session.is_none() && trees::deletes(daemon, t));
    for tree in shared {
        if let Err(error) = trees::drop_tree(daemon, &tree.path, true).await {
            tracing::warn!(
                "cannot remove the tree {}: {}",
                tree.path.display(),
                error.message
            );
        }
    }
    daemon
        .workspaces
        .change(|list| list.retain(|w| w.home != home));
    crate::shell::close(&home.to_string_lossy());
    if workspace.made {
        daemon.forget(&home);
        if let Err(error) = std::fs::remove_dir_all(&workspace.dir)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!("cannot remove {}: {error}", workspace.dir.display());
        }
    } else {
        daemon.forget_root(&home);
        let _ = std::fs::remove_dir(&workspace.dir);
    }
    tracing::info!("deleted the workspace {}", workspace.name);
    changed(daemon);
    Ok(json!({}))
}

async fn delete_unnamed(daemon: &Daemon, home: &Path, force: bool) -> Result<Value, RpcError> {
    if contexts::of(home).is_some_and(|c| c.path == home) {
        if !force && store::has_conversation(daemon.sessions_dir(), home) {
            return Err(RpcError::new(format!(
                "the workspace at {} is kept: it has a stored conversation; delete it with force to lose that",
                home.display()
            )));
        }
        return contexts::remove(daemon, home, force).await;
    }
    if !force {
        return Err(RpcError::new(format!(
            "the workspace at {} is kept: it has a stored conversation; delete it with force to lose that",
            home.display()
        )));
    }
    daemon.forget_root(home);
    changed(daemon);
    Ok(json!({}))
}

/// Tells the editors the workspaces changed, unless they are as last told:
/// `dev/workspaces/changed` to the watchers of `dev/roots`. Whether it told.
pub fn changed(daemon: &Daemon) -> bool {
    crate::contexts::poll::contexts_changed(daemon)
}

/// Sends `dev/workspaces/changed` unless the list is as last told, `told`;
/// whether it did.
pub fn tell(daemon: &Daemon, told: &mut Option<Value>) -> bool {
    let now = listed(daemon);
    if told.as_ref() == Some(&now) {
        return false;
    }
    daemon.tell_watchers("dev/workspaces/changed", now.clone());
    *told = Some(now);
    true
}

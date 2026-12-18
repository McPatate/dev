//! The daemon: its workspaces' conversations (see [`Root`]), its trees' reviews
//! (see [`Tree`]), and who watches them.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc, oneshot};

use crate::changes::{self, Review, Running};
use crate::compaction::Policy;
use crate::contexts::poll::GitHub;
use crate::peers::Peers;
use crate::plugins::Plugins;
use crate::registry::Registry;
use crate::remote::Remote;
use crate::root::Layout;
pub use crate::root::Root;
use crate::rules::Rules;
use crate::session;
use crate::spend::Spend;
use crate::store;
use crate::tree::Tree;
use crate::wire;
use crate::workspaces::{self, Workspaces};

pub enum Outgoing {
    Message(Value),
    /// A message framed once for all the connections it goes to.
    Frame(Arc<[u8]>),
    /// Acknowledged once every message queued before it has been written.
    Flush(oneshot::Sender<()>),
}

pub type Outbox = mpsc::UnboundedSender<Outgoing>;

/// How long a change waits for others before the reviews are counted again.
const COALESCE: Duration = Duration::from_millis(150);

pub struct Daemon {
    pub registry: Registry,
    pub compaction: Policy,
    /// Where each root's conversations are stored.
    sessions: PathBuf,
    /// Where the clones and the contexts are.
    pub data: PathBuf,
    pub github: GitHub,
    pub workspaces: Workspaces,
    pub rules: Arc<Rules>,
    spend: Arc<Spend>,
    pub plugins: Arc<Plugins>,
    pub remote: Arc<Remote>,
    pub peers: Arc<Peers>,
    pub lsp: crate::lsp::Servers,
    /// By home.
    roots: Mutex<HashMap<PathBuf, Arc<Root>>>,
    trees: Mutex<HashMap<PathBuf, Arc<Tree>>>,
    pub shutdown: Notify,
    /// Signalled by a [`Root`] when its [`Root::summary`] or its sessions may have changed.
    changed: Arc<Notify>,
    /// Signalled by [`Daemon::broadcast_summary`] and [`Daemon::wake_changed`] for the keepalive task.
    keepalive_wake: Notify,
    watchers: Mutex<HashMap<u64, Outbox>>,
    /// See [`crate::conversation::Conversation`]'s `idle_stop`.
    idle_stop: Option<Duration>,
}

impl Daemon {
    pub fn new(
        registry: Registry,
        compaction: Policy,
        sessions: PathBuf,
        data: PathBuf,
        idle_stop: Option<Duration>,
    ) -> Self {
        let state = sessions.parent().unwrap_or(&sessions);
        let workspaces = Workspaces::load(state);
        let rules = Arc::new(Rules::load(state));
        let config = dev_socket::config_path()
            .inspect_err(|error| tracing::warn!("dev's config file: {error}"))
            .ok();
        crate::options::init(state);
        let spend = Arc::new(Spend::load(state, config.as_deref()));
        let remote = Remote::load(config.clone(), state);
        let peers = Arc::new(Peers::new(config.clone(), state));
        let plugins = Arc::new(Plugins::load(config, state, registry.ids()));
        Self {
            registry,
            compaction,
            sessions,
            data,
            github: GitHub::from_env(),
            workspaces,
            rules,
            spend,
            plugins,
            remote,
            peers,
            lsp: crate::lsp::Servers::default(),
            roots: Mutex::default(),
            trees: Mutex::default(),
            shutdown: Notify::new(),
            changed: Arc::default(),
            keepalive_wake: Notify::new(),
            watchers: Mutex::default(),
            idle_stop,
        }
    }

    /// The conversations of the workspace whose home is `home`, loaded from
    /// what they stored on first use.
    pub fn root(&self, home: &Path) -> Arc<Root> {
        if let Some(root) = lock(&self.roots).get(home) {
            return root.clone();
        }
        let layout = self.layout(home);
        let mut roots = lock(&self.roots);
        roots
            .entry(home.to_path_buf())
            .or_insert_with(|| {
                Arc::new(Root::load(
                    layout,
                    self.changed.clone(),
                    &self.sessions,
                    self.idle_stop,
                    self.rules.clone(),
                    self.spend.clone(),
                    self.remote.clone(),
                ))
            })
            .clone()
    }

    /// The home of the workspace `path` is the home or a tree of: a named
    /// workspace's, else `path` itself, a workspace of its own.
    pub fn home(&self, path: &Path) -> PathBuf {
        self.workspaces
            .home_of(path)
            .unwrap_or_else(|| path.to_path_buf())
    }

    /// Where the agents of the workspace whose home is `home` work.
    pub fn layout(&self, home: &Path) -> Layout {
        self.workspaces
            .by_home(home)
            .map_or_else(|| Layout::single(home), |w| w.layout())
    }

    /// Tells the conversations of the workspace at `home`, if loaded, where
    /// their agents work now.
    pub fn relayout(&self, home: &Path) {
        let root = lock(&self.roots).get(home).cloned();
        if let Some(root) = root {
            root.set_layout(self.layout(home));
        }
    }

    /// The review of the git tree at `path`.
    pub fn tree(&self, path: &Path) -> Arc<Tree> {
        lock(&self.trees)
            .entry(path.to_path_buf())
            .or_insert_with(|| Arc::new(Tree::new(path.to_path_buf(), self.changed.clone())))
            .clone()
    }

    /// The agent turns running in the workspace the tree at `path` is in that
    /// may change it: what its changes no tool call accounts for go to.
    pub fn running_in(&self, path: &Path) -> Vec<Running> {
        let home = self.home(path);
        let root = lock(&self.roots).get(&home).cloned();
        root.map(|root| root.running_for(path)).unwrap_or_default()
    }

    /// Whether an agent turn is at work in the tree at `path`: see
    /// [`Root::at_work_in`].
    pub fn at_work_in(&self, path: &Path) -> bool {
        let home = self.home(path);
        let root = lock(&self.roots).get(&home).cloned();
        root.is_some_and(|root| root.at_work_in(path))
    }

    /// The conversations of the workspace whose home is `home`, if loaded.
    pub fn loaded(&self, home: &Path) -> Option<Arc<Root>> {
        lock(&self.roots).get(home).cloned()
    }

    /// The tree a per-tree request names with `path`: `path`, unless it is
    /// the home of a named workspace with one tree, which it then means.
    pub fn tree_path(&self, path: &Path) -> PathBuf {
        match self.workspaces.by_home(path) {
            Some(workspace) if workspace.made && workspace.trees.len() == 1 => {
                workspace.trees[0].path.clone()
            }
            _ => path.to_path_buf(),
        }
    }

    /// What waits for review in the trees of the workspace whose home is `home`.
    pub fn review_of(&self, layout: &Layout) -> Review {
        workspaces::review(self, layout)
    }

    /// What waits for review in each tree of `layout` that has change sets,
    /// as `[{path, review, review_files}]`; `None` for a workspace that is its
    /// home's one tree, whose own counts say it.
    pub fn tree_reviews(&self, layout: &Layout) -> Option<Value> {
        if layout.trees.len() == 1 && layout.trees[0] == layout.home {
            return None;
        }
        let trees: Vec<Value> = layout
            .trees
            .iter()
            .filter_map(|path| {
                let review = self.tree(path).review()?;
                Some(json!({ "path": path, "review": review.hunks, "review_files": review.files }))
            })
            .collect();
        Some(trees.into())
    }

    /// Where the conversations are stored.
    pub fn sessions_dir(&self) -> &Path {
        &self.sessions
    }

    /// `dev/workspaces`'s summary of the sessions of the workspace at `home`:
    /// how many, and how many are at work. No transcript is read.
    pub fn sessions_of(&self, home: &Path) -> Value {
        let count = store::session_count(&self.stored(home));
        let root = lock(&self.roots).get(home).cloned();
        let working = root.map_or(0, |root| {
            root.conversations()
                .iter()
                .filter(|c| c.state().busy())
                .count()
        });
        let stored = store::has_conversation(&self.sessions, home);
        json!({ "count": count, "working": working, "stored": stored })
    }

    /// Where the root at `path` keeps what it stores.
    pub fn stored(&self, path: &Path) -> PathBuf {
        store::dir(&self.sessions, &store::spelling(&self.sessions, path))
    }

    /// The path the conversation of the root at `path` is stored for.
    pub fn spelled(&self, path: &Path) -> PathBuf {
        store::spelling(&self.sessions, path)
    }

    /// The roots with a stored conversation.
    pub fn stored_roots(&self) -> Vec<store::StoredRoot> {
        store::roots(&self.sessions)
    }

    /// How many sessions the root at `path`, as resolved, has stored: one at least.
    pub fn session_count(&self, path: &Path) -> usize {
        store::session_count(&store::dir(&self.sessions, path))
    }

    /// What every session left in the archives.
    pub fn archives(&self) -> Vec<store::Archive> {
        store::archives(&self.sessions)
    }

    /// The end of what the session `session` of `root` left in the archives:
    /// see [`store::archived`].
    pub fn archived(&self, root: &Path, session: &str, limit: usize) -> store::Archived {
        store::archived(&self.sessions, root, session, limit)
    }

    /// The directories of what the roots at or under `dir` stored.
    pub fn stored_under(&self, dir: &Path) -> Vec<PathBuf> {
        store::dirs_under(&self.sessions, dir)
    }

    /// A root at or under `dir` where a turn runs, or one with a tree there
    /// that a turn is at work in (see [`Root::at_work_in`]), if any.
    pub fn running_under(&self, dir: &Path) -> Option<PathBuf> {
        self.roots()
            .into_iter()
            .find(|root| {
                if root.path.starts_with(dir) {
                    return root.busy();
                }
                let trees = root.layout().trees;
                trees
                    .iter()
                    .any(|tree| tree.starts_with(dir) && root.at_work_in(tree))
            })
            .map(|root| root.path.clone())
    }

    /// Ends what the daemon holds for `dir`, a directory that is gone, and the
    /// roots under it: their agents, the roots themselves and what they stored.
    pub fn forget(&self, dir: &Path) {
        let forgotten: Vec<Arc<Root>> = {
            let mut roots = lock(&self.roots);
            let paths: Vec<PathBuf> = roots
                .keys()
                .filter(|p| p.starts_with(dir))
                .cloned()
                .collect();
            paths.iter().filter_map(|path| roots.remove(path)).collect()
        };
        for root in forgotten {
            root.forget();
        }
        lock(&self.trees).retain(|path, _| !path.starts_with(dir));
        store::remove_under(&self.sessions, dir);
        self.changed.notify_one();
    }

    /// Ends what the daemon holds for the root `home` alone, and what it stored:
    /// for a workspace deleted whose home stays.
    pub fn forget_root(&self, home: &Path) {
        let forgotten = lock(&self.roots).remove(home);
        if let Some(root) = forgotten {
            root.forget();
        }
        lock(&self.trees).remove(home);
        store::remove_root(&self.sessions, home);
        self.changed.notify_one();
    }

    /// Whether `root` is still the daemon's: not forgotten since it was loaded.
    pub fn holds(&self, root: &Arc<Root>) -> bool {
        lock(&self.roots)
            .get(&root.path)
            .is_some_and(|held| Arc::ptr_eq(held, root))
    }

    pub fn wake_changed(&self) {
        self.keepalive_wake.notify_one();
    }

    pub async fn wait_changed(&self) {
        self.keepalive_wake.notified().await;
    }

    pub fn roots(&self) -> Vec<Arc<Root>> {
        lock(&self.roots).values().cloned().collect()
    }

    /// The `dev/roots` result: every root with something going on, sorted by path.
    pub fn summary(&self) -> Value {
        self.summary_with(true)
    }

    /// [`Daemon::summary`], without the subagents' tool counts unless `tools`.
    fn summary_with(&self, tools: bool) -> Value {
        let mut roots = self.roots();
        roots.sort_by(|a, b| a.path.cmp(&b.path));
        let roots: Vec<Value> = roots
            .iter()
            .filter_map(|root| {
                let layout = root.layout();
                root.summary(tools, self.review_of(&layout), self.tree_reviews(&layout))
            })
            .collect();
        json!({ "roots": roots })
    }

    /// Answers `id` with [`Daemon::summary`] and from then on sends `conn` a `dev/roots`
    /// notification whenever it changes.
    pub fn watch(&self, conn: u64, outbox: &Outbox, id: &Value) {
        let mut watchers = lock(&self.watchers);
        watchers.insert(conn, outbox.clone());
        let _ = outbox.send(Outgoing::Message(wire::response(id, self.summary())));
    }

    /// Sends the notification `method` to the watchers.
    pub fn tell_watchers(&self, method: &str, params: Value) {
        let frame = wire::frame(&wire::notification(method, params));
        lock(&self.watchers)
            .retain(|_, outbox| outbox.send(Outgoing::Frame(frame.clone())).is_ok());
    }

    /// Sends the notification `method` to those of `conns` that watch; returns
    /// how many were told.
    pub fn tell_watchers_among(&self, conns: &[u64], method: &str, params: Value) -> usize {
        let frame = wire::frame(&wire::notification(method, params));
        let watchers = lock(&self.watchers);
        conns
            .iter()
            .filter_map(|conn| watchers.get(conn))
            .filter(|outbox| outbox.send(Outgoing::Frame(frame.clone())).is_ok())
            .count()
    }

    /// Sends [`Daemon::summary`] to the watchers each time it changes, a change of
    /// the subagents' tool counts alone aside; never returns.
    pub async fn broadcast_summary(&self) {
        let mut last = self.summary_with(false);
        loop {
            self.changed.notified().await;
            self.keepalive_wake.notify_one();
            for root in self.roots() {
                root.tell_sessions(None);
            }
            let mut watchers = lock(&self.watchers);
            let summary = self.summary_with(false);
            if summary == last {
                continue;
            }
            let frame = wire::frame(&wire::notification("dev/roots", self.summary()));
            watchers.retain(|_, outbox| outbox.send(Outgoing::Frame(frame.clone())).is_ok());
            last = summary;
        }
    }

    /// Counts again the review of the trees marked [`changes::stale`], those
    /// marked within [`COALESCE`] of each other at once, and tells the watchers
    /// (through [`Daemon::broadcast_summary`], and `dev/workspaces/changed`)
    /// what changed; never returns.
    pub async fn recount_stale(&self) {
        loop {
            changes::staled().await;
            tokio::time::sleep(COALESCE).await;
            let stale = changes::take_stale();
            let trees: Vec<Arc<Tree>> = {
                let roots = self.roots();
                let held: Vec<PathBuf> = roots.iter().flat_map(|r| r.layout().trees).collect();
                stale
                    .iter()
                    .filter(|path| held.contains(path))
                    .map(|path| self.tree(path))
                    .collect()
            };
            for tree in &trees {
                changes::recount_now(tree).await;
            }
            // A tree rebased by hand may be on top of its base's head now.
            let based = self.workspaces.all().iter().any(|workspace| {
                let mut based = workspace.trees.iter().filter(|tree| tree.origin.is_some());
                based.any(|tree| stale.contains(&tree.path))
            });
            if based {
                self.peers.recheck.send_replace(());
            }
            workspaces::changed(self);
        }
    }

    /// The `dev/top` result: the roots of [`Daemon::summary`] with what each of
    /// their sessions is doing now, and the CPU and memory of their agents'
    /// process groups from one `ps` run.
    pub async fn top(&self) -> Value {
        let mut roots = self.roots();
        roots.sort_by(|a, b| a.path.cmp(&b.path));
        let mut roots: Vec<Value> = roots
            .iter()
            .filter_map(|root| root.top(self.review_of(&root.layout())))
            .collect();
        let measured = |entry: &Value| -> Option<u32> { entry["pid"].as_u64()?.try_into().ok() };
        let groups: Vec<u32> = roots
            .iter()
            .flat_map(|root| std::iter::once(root).chain(sessions(root)))
            .filter_map(measured)
            .collect();
        if !groups.is_empty()
            && let Some(usage) = session::group_usage(&groups).await
        {
            let fill = |entry: &mut Value| {
                if let Some(&(cpu, rss)) = measured(entry).and_then(|pid| usage.get(&pid)) {
                    entry["cpu"] = ((cpu * 10.0).round() / 10.0).into();
                    entry["rss"] = rss.into();
                }
            };
            for root in &mut roots {
                fill(root);
                if let Some(sessions) = root.get_mut("sessions").and_then(Value::as_array_mut) {
                    sessions.iter_mut().for_each(fill);
                }
            }
        }
        let mut top = json!({ "roots": roots });
        if let Some(today) = self.spend.today() {
            top["today"] = today;
        }
        top
    }

    pub fn disconnect(&self, conn: u64) {
        lock(&self.watchers).remove(&conn);
        self.github.disconnect(conn);
        self.plugins.disconnect(conn);
        self.peers.disconnect(conn);
        self.lsp.disconnect(conn);
        for root in self.roots() {
            root.disconnect(conn);
        }
    }
}

/// The entries of the sessions of a `dev/roots` or `dev/top` root entry.
fn sessions(root: &Value) -> impl Iterator<Item = &Value> {
    root["sessions"].as_array().into_iter().flatten()
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

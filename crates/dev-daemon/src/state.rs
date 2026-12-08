//! The daemon: its contexts (see [`Root`]), and who watches them.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc, oneshot};

use crate::contexts::poll::GitHub;
use crate::registry::Registry;
pub use crate::root::Root;
use crate::session;
use crate::store;
use crate::wire;

pub enum Outgoing {
    Message(Value),
    /// A message framed once for all the connections it goes to.
    Frame(Arc<[u8]>),
    /// Acknowledged once every message queued before it has been written.
    Flush(oneshot::Sender<()>),
}

pub type Outbox = mpsc::UnboundedSender<Outgoing>;

pub struct Daemon {
    pub registry: Registry,
    /// Where each root's conversations are stored.
    sessions: PathBuf,
    /// Where the clones and the contexts are.
    pub data: PathBuf,
    pub github: GitHub,
    roots: Mutex<HashMap<PathBuf, Arc<Root>>>,
    pub shutdown: Notify,
    /// Signalled by a [`Root`] when its [`Root::summary`] or its sessions may have changed.
    changed: Arc<Notify>,
    watchers: Mutex<HashMap<u64, Outbox>>,
    /// See [`crate::conversation::Conversation`]'s `idle_stop`.
    idle_stop: Option<Duration>,
}

impl Daemon {
    pub fn new(
        registry: Registry,
        sessions: PathBuf,
        data: PathBuf,
        idle_stop: Option<Duration>,
    ) -> Self {
        Self {
            registry,
            sessions,
            data,
            github: GitHub::from_env(),
            roots: Mutex::default(),
            shutdown: Notify::new(),
            changed: Arc::default(),
            watchers: Mutex::default(),
            idle_stop,
        }
    }

    /// The root at `path`, loaded from its stored conversations on first use.
    pub fn root(&self, path: &Path) -> Arc<Root> {
        let mut roots = lock(&self.roots);
        roots
            .entry(path.to_path_buf())
            .or_insert_with(|| {
                Arc::new(Root::load(
                    path.to_path_buf(),
                    self.changed.clone(),
                    &self.sessions,
                    self.idle_stop,
                ))
            })
            .clone()
    }

    /// Where the root at `path` keeps what it stores.
    pub fn stored(&self, path: &Path) -> PathBuf {
        store::dir(&self.sessions, &store::spelling(&self.sessions, path))
    }

    /// The roots with a stored conversation.
    pub fn stored_roots(&self) -> Vec<store::StoredRoot> {
        store::roots(&self.sessions)
    }

    /// How many sessions the root at `path`, as resolved, has stored: one at least.
    pub fn session_count(&self, path: &Path) -> usize {
        store::session_count(&store::dir(&self.sessions, path))
    }

    /// The directories of what the roots at or under `dir` stored.
    pub fn stored_under(&self, dir: &Path) -> Vec<PathBuf> {
        store::dirs_under(&self.sessions, dir)
    }

    /// A root at or under `dir` where a turn runs, if any.
    pub fn running_under(&self, dir: &Path) -> Option<PathBuf> {
        self.roots()
            .into_iter()
            .find(|root| root.path.starts_with(dir) && root.busy())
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
        store::remove_under(&self.sessions, dir);
        self.changed.notify_one();
    }

    /// Whether `root` is still the daemon's: not forgotten since it was loaded.
    pub fn holds(&self, root: &Arc<Root>) -> bool {
        lock(&self.roots)
            .get(&root.path)
            .is_some_and(|held| Arc::ptr_eq(held, root))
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
            .filter_map(|root| root.summary(tools))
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

    /// Sends [`Daemon::summary`] to the watchers each time it changes, a change of
    /// the subagents' tool counts alone aside; never returns.
    pub async fn broadcast_summary(&self) {
        let mut last = self.summary_with(false);
        loop {
            self.changed.notified().await;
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

    /// The `dev/top` result: the roots of [`Daemon::summary`] with what each of
    /// their sessions is doing now, and the CPU and memory of their agents'
    /// process groups from one `ps` run.
    pub async fn top(&self) -> Value {
        let mut roots = self.roots();
        roots.sort_by(|a, b| a.path.cmp(&b.path));
        let mut roots: Vec<Value> = roots.iter().filter_map(|root| root.top()).collect();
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
        json!({ "roots": roots })
    }

    pub fn disconnect(&self, conn: u64) {
        lock(&self.watchers).remove(&conn);
        self.github.disconnect(conn);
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

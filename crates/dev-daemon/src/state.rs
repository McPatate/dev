use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use agent_client_protocol::Agent;
use agent_client_protocol::v1::schema::{
    RequestPermissionOutcome, RequestPermissionResponse, SelectedPermissionOutcome, SessionId,
};
use agent_client_protocol::v1::{ConnectionTo, Responder};
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc, oneshot};

use crate::registry::Registry;
use crate::session::Session;
use crate::wire::{self, RpcError};

const LOG_LIMIT: usize = 2000;

pub enum Outgoing {
    Message(Value),
    /// Acknowledged once every message queued before it has been written.
    Flush(oneshot::Sender<()>),
}

pub type Outbox = mpsc::UnboundedSender<Outgoing>;

pub struct Daemon {
    pub registry: Registry,
    roots: Mutex<HashMap<PathBuf, Arc<Root>>>,
    pub shutdown: Notify,
    /// Signalled by a [`Root`] when its [`Root::summary`] may have changed.
    changed: Arc<Notify>,
    watchers: Mutex<HashMap<u64, Outbox>>,
}

impl Daemon {
    pub fn new(registry: Registry) -> Self {
        Self {
            registry,
            roots: Mutex::default(),
            shutdown: Notify::new(),
            changed: Arc::default(),
            watchers: Mutex::default(),
        }
    }

    pub fn root(&self, path: &Path) -> Arc<Root> {
        let mut roots = lock(&self.roots);
        roots
            .entry(path.to_path_buf())
            .or_insert_with(|| Arc::new(Root::new(path.to_path_buf(), self.changed.clone())))
            .clone()
    }

    pub fn roots(&self) -> Vec<Arc<Root>> {
        lock(&self.roots).values().cloned().collect()
    }

    /// The `dev/roots` result: every root with something going on, sorted by path.
    pub fn summary(&self) -> Value {
        let mut roots = self.roots();
        roots.sort_by(|a, b| a.path.cmp(&b.path));
        let roots: Vec<Value> = roots.iter().filter_map(|root| root.summary()).collect();
        json!({ "roots": roots })
    }

    /// Answers `id` with [`Daemon::summary`] and from then on sends `conn` a `dev/roots`
    /// notification whenever it changes.
    pub fn watch(&self, conn: u64, outbox: &Outbox, id: &Value) {
        let mut watchers = lock(&self.watchers);
        watchers.insert(conn, outbox.clone());
        let _ = outbox.send(Outgoing::Message(wire::response(id, self.summary())));
    }

    /// Sends [`Daemon::summary`] to the watchers each time it changes; never returns.
    pub async fn broadcast_summary(&self) {
        let mut last = self.summary();
        loop {
            self.changed.notified().await;
            let mut watchers = lock(&self.watchers);
            let summary = self.summary();
            if summary == last {
                continue;
            }
            let message = wire::notification("dev/roots", summary.clone());
            watchers.retain(|_, outbox| outbox.send(Outgoing::Message(message.clone())).is_ok());
            last = summary;
        }
    }

    pub fn disconnect(&self, conn: u64) {
        lock(&self.watchers).remove(&conn);
        for root in self.roots() {
            root.state().subscribers.remove(&conn);
        }
    }
}

pub struct Root {
    pub path: PathBuf,
    /// Held by a send from its steering attempt until it has entered, so sends
    /// reach the agent in the order they arrived.
    pub gate: tokio::sync::Mutex<()>,
    state: Mutex<RootState>,
    changed: Arc<Notify>,
}

#[derive(Default)]
pub struct RootState {
    seq: u64,
    log: VecDeque<Value>,
    subscribers: HashMap<u64, Outbox>,
    pub session: Option<Session>,
    pub baseline: Option<String>,
    /// Set while a [`Turn`] exists for this root, including while it is handed to a waiter.
    busy: bool,
    queue: VecDeque<Waiter>,
    next_queued: u64,
    /// Bumped by `dev/reset`, so a turn in flight can tell its session was replaced.
    pub epoch: u64,
    permissions: BTreeMap<u64, Pending>,
    next_permission: u64,
}

struct Waiter {
    id: u64,
    start: oneshot::Sender<Result<Turn, RpcError>>,
}

/// The right to run a turn on a root; at most one exists per root. Dropping it
/// hands the root to the oldest waiting send, or marks the root idle.
pub struct Turn {
    root: Option<Arc<Root>>,
}

impl Drop for Turn {
    fn drop(&mut self) {
        if let Some(root) = self.root.take() {
            root.hand_off();
        }
    }
}

pub enum Entry {
    Started(Turn),
    /// Resolves to the [`Turn`] once every send ahead of it is done, or to an
    /// error if it was unqueued or the root was reset meanwhile.
    Queued {
        id: u64,
        start: oneshot::Receiver<Result<Turn, RpcError>>,
    },
}

struct Pending {
    generation: u64,
    params: Value,
    responder: Responder<RequestPermissionResponse>,
}

impl Root {
    fn new(path: PathBuf, changed: Arc<Notify>) -> Self {
        Self {
            path,
            gate: tokio::sync::Mutex::default(),
            state: Mutex::default(),
            changed,
        }
    }

    pub fn state(&self) -> MutexGuard<'_, RootState> {
        lock(&self.state)
    }

    pub fn push(&self, update: Value) {
        let streamed = update["kind"] == "message" || update["kind"] == "thought";
        self.state().push(&self.path, update);
        if !streamed {
            self.changed.notify_one();
        }
    }

    /// Takes the root's [`Turn`] if it is free, or else joins the FIFO queue and pushes
    /// the update `queued(id)` under the same lock. Also returns the current epoch.
    pub fn enter(self: &Arc<Self>, queued: impl FnOnce(u64) -> Value) -> (u64, Entry) {
        let mut state = self.state();
        let epoch = state.epoch;
        if !state.busy {
            state.busy = true;
            let turn = Turn {
                root: Some(self.clone()),
            };
            self.changed.notify_one();
            return (epoch, Entry::Started(turn));
        }
        state.next_queued += 1;
        let id = state.next_queued;
        let (start, receiver) = oneshot::channel();
        state.queue.push_back(Waiter { id, start });
        state.push(&self.path, queued(id));
        let entry = Entry::Queued {
            id,
            start: receiver,
        };
        self.changed.notify_one();
        (epoch, entry)
    }

    /// The agent connection when a send may steer the running turn instead of
    /// queueing: a turn runs, no send waits behind it and the agent supports steering.
    pub fn steerable(&self) -> Option<(ConnectionTo<Agent>, SessionId)> {
        let state = self.state();
        let session = state.session.as_ref()?;
        if !state.busy || !state.queue.is_empty() || !session.steering {
            return None;
        }
        session.conn.clone()
    }

    /// Passes the turn on under the lock, so a waiter is either started here or
    /// removed by [`Root::unqueue`]/[`Root::reset`], never both.
    fn hand_off(self: &Arc<Self>) {
        self.changed.notify_one();
        let mut state = self.state();
        while let Some(waiter) = state.queue.pop_front() {
            let turn = Turn {
                root: Some(self.clone()),
            };
            match waiter.start.send(Ok(turn)) {
                Ok(()) => return,
                Err(rejected) => {
                    if let Ok(mut turn) = rejected {
                        turn.root = None;
                    }
                }
            }
        }
        state.busy = false;
    }

    /// Removes the waiting send `id`, failing its request; false if it is not waiting.
    pub fn unqueue(&self, id: u64) -> bool {
        let mut state = self.state();
        let Some(index) = state.queue.iter().position(|w| w.id == id) else {
            return false;
        };
        let waiter = state.queue.remove(index).expect("index from position");
        let _ = waiter
            .start
            .send(Err(RpcError::new("removed from the queue")));
        state.push(&self.path, json!({ "kind": "unqueued", "id": id }));
        self.changed.notify_one();
        true
    }

    /// Registers `conn` and enqueues the subscribe response under the same lock,
    /// so no live notification can overtake the replay.
    pub fn subscribe(&self, conn: u64, outbox: &Outbox, id: &Value) {
        let mut state = self.state();
        state.subscribers.insert(conn, outbox.clone());
        let session = state.session.as_ref().map(|session| {
            json!({
                "agent": session.agent,
                "state": if state.busy { "working" } else { "idle" },
                "turns": session.turns,
            })
        });
        let result = json!({
            "session": session,
            "events": state.log,
            "permissions": state.permissions.values().map(|p| &p.params).collect::<Vec<_>>(),
        });
        let _ = outbox.send(Outgoing::Message(wire::response(id, result)));
    }

    /// The root's `dev/roots` entry; `None` while it has no session, turn,
    /// waiting send nor retained event.
    pub fn summary(&self) -> Option<Value> {
        let state = self.state();
        if state.session.is_none() && !state.busy && state.queue.is_empty() && state.log.is_empty()
        {
            return None;
        }
        let session = state.session.as_ref();
        Some(json!({
            "root": self.path,
            "agent": session.map(|s| &s.agent),
            "state": if state.busy { "working" } else { "idle" },
            "turns": session.map_or(0, |s| s.turns),
            "queued": state.queue.len(),
        }))
    }

    pub fn subscribe_quietly(&self, conn: u64, outbox: &Outbox) {
        self.state().subscribers.insert(conn, outbox.clone());
    }

    pub fn add_permission(
        &self,
        generation: u64,
        title: String,
        tool_call_id: String,
        options: Vec<Value>,
        responder: Responder<RequestPermissionResponse>,
    ) {
        let mut state = self.state();
        if state.session.as_ref().map(|s| s.generation) != Some(generation) {
            drop(state);
            let _ = responder.respond(RequestPermissionResponse::new(
                RequestPermissionOutcome::Cancelled,
            ));
            return;
        }
        state.next_permission += 1;
        let id = state.next_permission;
        let params = json!({
            "root": self.path,
            "id": id,
            "title": title,
            "tool_call_id": tool_call_id,
            "options": options,
        });
        state.broadcast(&wire::notification("dev/permission", params.clone()));
        state.permissions.insert(
            id,
            Pending {
                generation,
                params,
                responder,
            },
        );
    }

    /// Answers a pending permission; `None` means cancelled.
    pub fn answer_permission(&self, id: u64, option_id: Option<String>) -> bool {
        let Some(pending) = self.state().permissions.remove(&id) else {
            return false;
        };
        let outcome = match option_id {
            Some(option) => {
                RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(option))
            }
            None => RequestPermissionOutcome::Cancelled,
        };
        let _ = pending
            .responder
            .respond(RequestPermissionResponse::new(outcome));
        true
    }

    pub fn cancel_permissions(&self) {
        let pending = std::mem::take(&mut self.state().permissions);
        for (_, pending) in pending {
            let _ = pending.responder.respond(RequestPermissionResponse::new(
                RequestPermissionOutcome::Cancelled,
            ));
        }
    }

    /// Drops the session if it is still `generation`, reporting `message` to subscribers.
    pub fn session_died(&self, generation: u64, message: &str) {
        let mut state = self.state();
        if state.session.as_ref().map(|s| s.generation) != Some(generation) {
            return;
        }
        state.session = None;
        state.baseline = None;
        state.permissions.retain(|_, p| p.generation != generation);
        state.push(&self.path, json!({ "kind": "error", "message": message }));
        self.changed.notify_one();
    }

    /// Kills the agent, fails every waiting send and forgets the session, baseline,
    /// pending permissions and event log. A running turn ends on its own.
    pub fn reset(&self) {
        let session = {
            let mut state = self.state();
            state.epoch += 1;
            for waiter in std::mem::take(&mut state.queue) {
                let _ = waiter
                    .start
                    .send(Err(RpcError::new("the session was reset")));
                state.push(&self.path, json!({ "kind": "unqueued", "id": waiter.id }));
            }
            state.baseline = None;
            state.log.clear();
            state.session.take()
        };
        drop(session);
        self.cancel_permissions();
        self.changed.notify_one();
    }
}

impl RootState {
    /// Broadcasts `update` and retains it for replay, with its `seq` added. A
    /// `message` or `thought` chunk is appended to the last retained entry when
    /// that entry has the same kind, which then takes the chunk's `seq`.
    fn push(&mut self, root: &Path, mut update: Value) {
        self.seq += 1;
        let params = json!({ "root": root, "seq": self.seq, "update": update });
        self.broadcast(&wire::notification("dev/update", params));
        if (update["kind"] == "message" || update["kind"] == "thought")
            && let Some(last) = self.log.back_mut()
            && last["kind"] == update["kind"]
            && let (Some(Value::String(retained)), Some(text)) =
                (last.get_mut("text"), update["text"].as_str())
        {
            retained.push_str(text);
            last["seq"] = self.seq.into();
            return;
        }
        update["seq"] = self.seq.into();
        if self.log.len() == LOG_LIMIT {
            self.log.pop_front();
        }
        self.log.push_back(update);
    }

    fn broadcast(&mut self, message: &Value) {
        self.subscribers
            .retain(|_, outbox| outbox.send(Outgoing::Message(message.clone())).is_ok());
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use agent_client_protocol::v1::Responder;
use agent_client_protocol::v1::schema::{
    RequestPermissionOutcome, RequestPermissionResponse, SelectedPermissionOutcome,
};
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc, oneshot};

use crate::registry::Registry;
use crate::session::Session;
use crate::wire;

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
}

impl Daemon {
    pub fn new(registry: Registry) -> Self {
        Self {
            registry,
            roots: Mutex::default(),
            shutdown: Notify::new(),
        }
    }

    pub fn root(&self, path: &Path) -> Arc<Root> {
        let mut roots = lock(&self.roots);
        roots
            .entry(path.to_path_buf())
            .or_insert_with(|| Arc::new(Root::new(path.to_path_buf())))
            .clone()
    }

    pub fn roots(&self) -> Vec<Arc<Root>> {
        lock(&self.roots).values().cloned().collect()
    }

    pub fn disconnect(&self, conn: u64) {
        for root in self.roots() {
            root.state().subscribers.remove(&conn);
        }
    }
}

pub struct Root {
    pub path: PathBuf,
    state: Mutex<RootState>,
}

#[derive(Default)]
pub struct RootState {
    seq: u64,
    log: VecDeque<Value>,
    subscribers: HashMap<u64, Outbox>,
    pub session: Option<Session>,
    pub baseline: Option<String>,
    pub busy: bool,
    /// Bumped by `dev/reset`, so a turn in flight can tell its session was replaced.
    pub epoch: u64,
    permissions: BTreeMap<u64, Pending>,
    next_permission: u64,
}

struct Pending {
    generation: u64,
    params: Value,
    responder: Responder<RequestPermissionResponse>,
}

impl Root {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            state: Mutex::default(),
        }
    }

    pub fn state(&self) -> MutexGuard<'_, RootState> {
        lock(&self.state)
    }

    pub fn push(&self, update: Value) {
        self.state().push(&self.path, update);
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
    }

    /// Kills the agent and forgets the session, baseline, pending permissions and event log.
    pub fn reset(&self) {
        let session = {
            let mut state = self.state();
            state.epoch += 1;
            state.baseline = None;
            state.log.clear();
            state.session.take()
        };
        drop(session);
        self.cancel_permissions();
    }
}

impl RootState {
    /// Broadcasts `update` and retains it for replay, with its `seq` added.
    fn push(&mut self, root: &Path, mut update: Value) {
        self.seq += 1;
        let params = json!({ "root": root, "seq": self.seq, "update": update });
        self.broadcast(&wire::notification("dev/update", params));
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

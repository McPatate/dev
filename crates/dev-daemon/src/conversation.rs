//! A session of a workspace, as the wire calls it: one conversation with its
//! transcript, queue, agent, permissions and subagents. The workspace's
//! sessions share its trees (see [`crate::root`]).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use agent_client_protocol::Agent;
use agent_client_protocol::v1::schema::{
    CreateElicitationResponse, ElicitationAction, PromptResponse, RequestPermissionOutcome,
    RequestPermissionResponse, SelectedPermissionOutcome, SessionId,
};
use agent_client_protocol::v1::{ConnectionTo, Responder};
use serde_json::{Value, json};
use tokio::sync::{Notify, oneshot};
use tokio::task::AbortHandle;

use crate::changes::{Review, Running};
use crate::handover::{self, Handover, How, Rendered};
use crate::notify::{self, Alert};
use crate::registry::{self, Registry, Steering};
use crate::remote::Remote;
use crate::replay::{Kept, Log};
use crate::root::Layout;
use crate::rules::{self, Rules, Subject};
use crate::session::Session;
use crate::spend::Spend;
use crate::state::{Outbox, Outgoing, lock, now};
use crate::store::{self, Saved, Store};
use crate::wire::{self, RpcError};

const INTERRUPTED: &str = "dev-daemon stopped during this turn, which did not finish";

pub const UNQUEUED: &str = "removed from the queue";
/// What fails the start of a waiting send that another one took along, see [`Merged`].
pub const MERGED: &str = "sent with the prompt queued before it";

/// The daemon's own session option of the agents with [`AgentSpec::approvals`]:
/// `all` answers every permission request with allow, `ask` (the default) asks.
///
/// [`AgentSpec::approvals`]: crate::registry::AgentSpec::approvals
pub const APPROVALS: &str = "approvals";

/// The tools whose calls run a subagent (Claude Code's).
const SUBAGENT_TOOLS: [&str; 2] = ["Agent", "Task"];

/// How a handover is to be made.
pub enum Plan {
    Ready(Handover),
    /// `agent` is to compact its native session `session_id`, which saw the
    /// transcript up to `seen`.
    Compact {
        agent: String,
        session_id: String,
        seen: u64,
    },
}

pub struct Conversation {
    /// The home of its workspace, which keys it.
    pub path: PathBuf,
    pub archive: PathBuf,
    /// Where its workspace's agents work; shared with the other sessions.
    layout: Arc<Mutex<Layout>>,
    /// Held by a send from its steering attempt until it has entered, so sends
    /// reach the agent in the order they arrived.
    pub gate: tokio::sync::Mutex<()>,
    /// Woken by `dev/cancel`: a send waiting for a handover gives its prompt back.
    pub cancel_handover: Notify,
    state: Mutex<ConversationState>,
    changed: Arc<Notify>,
    /// How long its agent may sit idle with nobody subscribed before it is
    /// stopped; `None` keeps it running.
    idle_stop: Option<Duration>,
    rules: Arc<Rules>,
    spend: Arc<Spend>,
    remote: Arc<Remote>,
}

#[derive(Default)]
pub struct ConversationState {
    /// The session's name in its context; see [`dev_socket::MAIN_SESSION`].
    pub name: String,
    /// What names it to clients across renames and restarts: `main`, or the
    /// number of the directory it is stored in.
    pub id: String,
    seq: u64,
    log: Log,
    subscribers: HashMap<u64, Outbox>,
    pub session: Option<Session>,
    /// Persisted with [`ConversationState::save`].
    pub saved: Saved,
    /// `None` while loading and once the daemon is exiting.
    store: Option<Store>,
    /// Set while a [`Turn`] exists for this root, including while it is handed to a waiter.
    busy: bool,
    queue: VecDeque<Waiter>,
    /// The sends the one that just started takes along, until it takes them.
    merged: Vec<Merged>,
    next_queued: u64,
    /// Bumped by `dev/reset`, so a turn in flight can tell its session was replaced.
    pub epoch: u64,
    permissions: BTreeMap<u64, Pending>,
    next_permission: u64,
    /// The agent turn the work tree's changes are attributed to, once it has started.
    pub running: Option<Running>,
    /// The latest `usage` update, without its `kind`.
    usage: Option<Value>,
    /// The session's options as the latest `config` update lists them.
    config: Option<Vec<Value>>,
    /// The agent whose options [`ConversationState::seed_config`] took, while
    /// it has run no agent of its own.
    seeded: Option<String>,
    /// The slash commands as the latest `commands` update lists them.
    commands: Option<Vec<Value>>,
    /// The session's latest compaction.
    compaction: Option<Compaction>,
    /// The session's subagents, finished ones too, in the order they started.
    subagents: Vec<Subagent>,
    /// The commands running in the background, in the order they started.
    shells: Vec<Shell>,
    /// When the running turn started, in unix seconds.
    since: Option<u64>,
    /// When its last turn ended, since the daemon started.
    ended: Option<u64>,
    /// Its last turn ended and no client said since that the user saw it.
    unread: bool,
    /// The tool calls the main agent made in the current or last turn.
    tools: u64,
    /// The tool calls of the turn not completed or failed yet, in the order they started.
    open: Vec<OpenCall>,
    /// The tree its agent last acted in: a file it changed there, a command
    /// that names it; where its agent runs, before any tells another.
    at: Option<PathBuf>,
    /// The last log entry is a run of chunks not stored yet: it is stored once
    /// the run ends, so a kill loses at most that run.
    unstored: bool,
    /// The task that stops the agent once it has been idle long enough.
    idle_timer: Option<AbortHandle>,
    /// The agent-to-agent hops of the running or last turn: 0 for a turn of
    /// the user's, one more than its sender's for one a message started.
    pub hops: u32,
    /// The running or last turn runs a slash command of the agent's.
    pub command: bool,
    /// The task that has the agent compact a context left idle; see
    /// [`crate::compaction`].
    pub compact_timer: Option<AbortHandle>,
    /// Set while the running turn's prompt is out and it may take another
    /// (see [`Steering::Prompt`]); taken once the turn's prompts are answered.
    pub steers: Option<Steers>,
}

/// The prompts steered into the running turn as more `session/prompt`s.
#[derive(Default)]
pub struct Steers {
    /// Of the steers not known to be taken or refused yet: each one's id, the
    /// updates telling it was steered and the hops it brings, and where to tell
    /// whether it was taken.
    pub waiting: Vec<Waiting>,
    /// Each steer's answer, once it came: the turn waits for them all.
    pub answers: Vec<oneshot::Receiver<()>>,
    /// The last successful answer to one of the turn's prompts, its own
    /// included: the one that ended the turn.
    pub last: Option<PromptResponse>,
    /// The turn's prompts not answered yet, its own included: none left, the
    /// agent is idle and a steer would start a turn of its own.
    pub open: usize,
    pub next: u64,
}

pub struct Waiting {
    pub id: u64,
    pub updates: Vec<Value>,
    pub hops: Option<u32>,
    pub taken: oneshot::Sender<bool>,
}

impl ConversationState {
    /// Settles the steer `id` if it still waits: taken (its updates pushed and
    /// its hops counted) or refused.
    pub fn settle_steer(&mut self, root: &Path, id: u64, taken: bool) {
        let Some(steers) = self.steers.as_mut() else {
            return;
        };
        let Some(at) = steers.waiting.iter().position(|w| w.id == id) else {
            return;
        };
        let waiting = steers.waiting.remove(at);
        self.settle(root, waiting, taken);
    }

    /// Takes every waiting steer but `except`: a prompt of the turn was
    /// answered while they were out, so the agent moved the turn on to them.
    pub fn take_steers(&mut self, root: &Path, except: Option<u64>) {
        let Some(steers) = self.steers.as_mut() else {
            return;
        };
        let (others, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut steers.waiting)
            .into_iter()
            .partition(|w| Some(w.id) != except);
        steers.waiting = kept;
        for waiting in others {
            self.settle(root, waiting, true);
        }
    }

    fn settle(&mut self, root: &Path, waiting: Waiting, taken: bool) {
        if taken {
            if let Some(hops) = waiting.hops {
                self.hops = self.hops.max(hops);
            }
            for update in waiting.updates {
                self.push(root, update);
            }
        }
        let _ = waiting.taken.send(taken);
    }
}

struct Waiter {
    id: u64,
    client_id: Option<String>,
    /// Its prompt, when it may go with the prompts waiting next to it as one.
    merges: Option<String>,
    start: oneshot::Sender<Result<Turn, RpcError>>,
}

/// A waiting send whose prompt goes with the one that waited before it: the
/// user's prompts that wait while the agent works are sent as one.
pub struct Merged {
    pub id: u64,
    pub client_id: Option<String>,
    pub note: String,
}

/// A subagent call: a tool call of one of [`SUBAGENT_TOOLS`].
struct Subagent {
    id: String,
    /// Its short name, unique among the live ones (see [`dev_socket::unique_name`]).
    name: String,
    /// What it was asked to do: its call's title.
    task: String,
    /// The tool calls it made.
    tools: u64,
    /// Its call returned at once while it goes on: it ends with the turn.
    background: bool,
    live: bool,
    /// When it started, in unix seconds; `None` for one known from the log
    /// alone, until it is live again.
    since: Option<u64>,
}

/// A compaction of the agent's context.
struct Compaction {
    /// Its `compaction` update with every field known so far.
    entry: Value,
    /// Its `completed` entry waits for the usage update that follows it, which
    /// tells the context size left (`after`) when the agent did not.
    held: bool,
    /// Its summary came in chunks, so a summary on its last update repeats them.
    streamed: bool,
}

/// Whether a tool call of kind `kind` may change something.
fn acts(kind: Option<&str>) -> bool {
    !matches!(
        kind,
        Some("read" | "search" | "think" | "fetch" | "switch_mode")
    )
}

/// The tree of `layout` a tool call acts in, as its update tells: that of the
/// files it names, else the one its title, a command's text, names last. None
/// when it names none: it acts where the one before did.
fn acted_in(update: &Value, layout: &Layout, cwd: &Path) -> Option<PathBuf> {
    let located = update["locations"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|location| location["path"].as_str())
        .find_map(|path| layout.tree_of(&cwd.join(path)));
    if let Some(tree) = located {
        return Some(tree.to_owned());
    }
    let title = update["title"].as_str()?;
    // A path goes on with these: `tree-6` is not `tree`.
    let goes_on = |next: Option<char>| {
        next.is_some_and(|next| next.is_alphanumeric() || matches!(next, '-' | '_' | '.'))
    };
    layout
        .trees
        .iter()
        .filter_map(|tree| {
            let path = tree.to_str()?;
            let last = title
                .rmatch_indices(path)
                .find(|(at, _)| !goes_on(title[at + path.len()..].chars().next()))?;
            Some((last.0, tree))
        })
        .max_by_key(|(at, tree)| (*at, tree.as_os_str().len()))
        .map(|(_, tree)| tree.clone())
}

/// A tool call still pending or in progress.
struct OpenCall {
    id: String,
    title: String,
    /// The subagent call it belongs to; `None` for the main agent's.
    parent: Option<String>,
    /// Its command has a terminal, which the agent tells the end of.
    terminal: bool,
    /// It may change something: no read, search, fetch or thought.
    acts: bool,
}

/// A command a call left running in the background: the call completed and its
/// terminal has not exited. It outlives the turn, and ends with the agent at the latest.
struct Shell {
    /// Its call's id.
    id: String,
    /// The command: its call's title.
    command: String,
    /// When its call returned, in unix seconds.
    since: u64,
}

/// The right to run a turn in a conversation; at most one exists per
/// conversation. Dropping it hands the conversation to the oldest waiting
/// send, or marks it idle.
pub struct Turn {
    root: Option<Arc<Conversation>>,
}

impl Drop for Turn {
    fn drop(&mut self) {
        if let Some(root) = self.root.take() {
            root.hand_off(&mut root.state());
        }
    }
}

impl Turn {
    /// Pushes `ended`, the turn's `turn_ended` update, and passes the turn on
    /// under the lock of `state`, its root's: once the update is out, the root
    /// is idle or on the next turn.
    pub fn end(mut self, state: &mut ConversationState, ended: Value) {
        if let Some(root) = self.root.take() {
            let elapsed = state.since.map_or(0, |s| now().saturating_sub(s));
            let stop_reason = ended["stop_reason"]
                .as_str()
                .unwrap_or("end_turn")
                .to_owned();
            let err_msg = ended["error"].as_str().map(str::to_owned);
            let session_name = state.name.clone();
            let agent = state.agent().map(str::to_owned);
            let has_local = state
                .subscribers
                .keys()
                .any(|c| !root.remote.is_remote_conn(*c));
            state.push(&root.path, ended);
            state.ended = Some(now());
            state.unread = true;
            root.hand_off(state);
            root.notify_turn_ended(
                &session_name,
                agent,
                &stop_reason,
                err_msg,
                elapsed,
                has_local,
            );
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

enum Reply {
    Permission(Responder<RequestPermissionResponse>),
    Question(Responder<CreateElicitationResponse>),
}

impl Reply {
    fn cancel(self) {
        match self {
            Self::Permission(r) => {
                let _ = r.respond(RequestPermissionResponse::new(
                    RequestPermissionOutcome::Cancelled,
                ));
            }
            Self::Question(r) => {
                let _ = r.respond(CreateElicitationResponse::new(ElicitationAction::Cancel));
            }
        }
    }
}

struct Pending {
    generation: u64,
    params: Value,
    responder: Reply,
    /// The rule [`rules::ALWAYS`] makes, with the request's `allow_once` option
    /// it is answered with, when the daemon added that option.
    rule: Option<(Subject, String)>,
    /// When it was asked, in unix seconds.
    asked: u64,
}

/// What a permission request tells of its tool call, for the rules and the
/// editors: what it lacks is taken from the call's updates.
#[derive(Default)]
pub struct Probe {
    pub tool_name: Option<String>,
    pub kind: Option<String>,
    /// Its raw input.
    pub input: Option<Value>,
    /// `[{path, line?}]`
    pub locations: Vec<Value>,
    /// Its content (text, diffs, terminals), as ACP has it.
    pub content: Vec<Value>,
}

/// The most characters a `dev/permission` forwards of the strings of a
/// request's input and content, in all.
const PERMISSION_TEXT: usize = 16_000;
/// The most characters of one of those strings.
const PERMISSION_STRING: usize = 4_000;
/// The most items of an array, or members of an object, of those.
const PERMISSION_ITEMS: usize = 64;
/// How deep it goes in them.
const PERMISSION_DEPTH: usize = 8;

/// `value` cut to the bounds above, what is cut replaced or followed by a
/// marker that says how much: a string ends with `…[truncated N chars]`, an
/// array gets a last item `…[truncated N items]`, an object a member `…`.
/// `budget` is what is left of [`PERMISSION_TEXT`]; `cut` tells whether
/// anything was.
fn bounded(value: &Value, depth: usize, budget: &mut usize, cut: &mut bool) -> Value {
    match value {
        Value::String(text) => {
            let room = PERMISSION_STRING.min(*budget);
            let length = text.chars().count();
            if length <= room {
                *budget -= length;
                return value.clone();
            }
            *cut = true;
            *budget -= room;
            let kept: String = text.chars().take(room).collect();
            format!("{kept}…[truncated {} chars]", length - room).into()
        }
        Value::Array(items) if depth < PERMISSION_DEPTH => {
            let mut kept: Vec<Value> = items
                .iter()
                .take(PERMISSION_ITEMS)
                .map(|item| bounded(item, depth + 1, budget, cut))
                .collect();
            if items.len() > PERMISSION_ITEMS {
                *cut = true;
                kept.push(format!("…[truncated {} items]", items.len() - PERMISSION_ITEMS).into());
            }
            kept.into()
        }
        Value::Object(members) if depth < PERMISSION_DEPTH => {
            let mut kept: serde_json::Map<String, Value> = members
                .iter()
                .take(PERMISSION_ITEMS)
                .map(|(key, member)| (key.clone(), bounded(member, depth + 1, budget, cut)))
                .collect();
            if members.len() > PERMISSION_ITEMS {
                *cut = true;
                let more = format!("[truncated {} members]", members.len() - PERMISSION_ITEMS);
                kept.insert("…".to_owned(), more.into());
            }
            kept.into()
        }
        Value::Array(_) | Value::Object(_) => {
            *cut = true;
            "…[truncated: nested too deep]".into()
        }
        other => other.clone(),
    }
}

impl Probe {
    /// The paths of its locations.
    fn paths(&self) -> Vec<String> {
        self.locations
            .iter()
            .filter_map(|l| l["path"].as_str().map(str::to_owned))
            .collect()
    }

    /// What a rule covering it would cover.
    fn subject(&self) -> Option<Subject> {
        Subject::of(
            self.tool_name.as_deref(),
            self.kind.as_deref(),
            self.input.as_ref(),
            &self.paths(),
        )
    }

    /// Adds to the `dev/permission` params `params` what an editor shows of
    /// the request besides its title, bounded: `tool_name`, `kind`,
    /// `description` (the adapter's, from the input), `command` or `path` (what
    /// `subject` narrows it to), `locations`, `content`, `input`, and
    /// `truncated` when any of it was cut.
    fn describe(&self, subject: Option<&Subject>, params: &mut Value) {
        let mut budget = PERMISSION_TEXT;
        let mut cut = false;
        if let Some(name) = &self.tool_name {
            params["tool_name"] = name.as_str().into();
        }
        if let Some(kind) = &self.kind {
            params["kind"] = kind.as_str().into();
        }
        if let Some(subject) = subject {
            for (key, value) in [("command", &subject.command), ("path", &subject.path)] {
                if let Some(value) = value {
                    params[key] = bounded(&value.as_str().into(), 0, &mut budget, &mut cut);
                }
            }
        }
        if let Some(description) = self
            .input
            .as_ref()
            .and_then(|input| input["description"].as_str())
            .filter(|d| !d.trim().is_empty())
        {
            params["description"] = bounded(&description.into(), 0, &mut budget, &mut cut);
        }
        if !self.locations.is_empty() {
            params["locations"] = bounded(&self.locations.clone().into(), 0, &mut budget, &mut cut);
        }
        if !self.content.is_empty() {
            params["content"] = bounded(&self.content.clone().into(), 0, &mut budget, &mut cut);
        }
        if let Some(input) = &self.input {
            params["input"] = bounded(input, 0, &mut budget, &mut cut);
        }
        if cut {
            params["truncated"] = true.into();
        }
    }
}

impl Conversation {
    /// The conversation `store` holds, of the context at `path`, named `name`
    /// with the id `id`.
    #[expect(clippy::too_many_arguments)]
    pub fn load(
        path: PathBuf,
        layout: Arc<Mutex<Layout>>,
        name: String,
        id: String,
        mut store: Store,
        changed: Arc<Notify>,
        idle_stop: Option<Duration>,
        rules: Arc<Rules>,
        spend: Arc<Spend>,
        remote: Arc<Remote>,
    ) -> Self {
        let archive = store.archive();
        let loaded = store.load();
        let mut state = ConversationState {
            name,
            id,
            seq: loaded.seq,
            usage: loaded.saved.usage.clone(),
            config: loaded.saved.config.clone(),
            saved: loaded.saved,
            ..ConversationState::default()
        };
        if loaded.archived {
            // The transcript stays as it is, short of its archives: what the
            // restore adds is appended to it.
            state.store = Some(store);
            state.restore(&path, loaded.transcript);
        } else {
            state.restore(&path, loaded.transcript);
            if !state.log.is_empty() || state.saved.agent.is_some() {
                store.rewrite(state.seq, &state.saved, state.log.iter());
            }
            state.store = Some(store);
        }
        Self {
            path,
            archive,
            layout,
            gate: tokio::sync::Mutex::default(),
            cancel_handover: Notify::new(),
            state: Mutex::new(state),
            changed,
            idle_stop,
            rules,
            spend,
            remote,
        }
    }

    /// Arms the timer that stops the agent once it sits idle with nobody
    /// subscribed, unless armed already, and disarms it as soon as that no
    /// longer holds; called on each change of those conditions.
    pub fn settle(self: &Arc<Self>, state: &mut ConversationState) {
        let Some(delay) = self.idle_stop else { return };
        if !state.stoppable() {
            if let Some(timer) = state.idle_timer.take() {
                timer.abort();
            }
            return;
        }
        if state.idle_timer.is_some() {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let root = self.clone();
        let timer = runtime.spawn(async move {
            tokio::time::sleep(delay).await;
            root.stop_idle(tokio::task::id());
        });
        state.idle_timer = Some(timer.abort_handle());
    }

    /// Stops the agent, if `timer` is still the armed idle timer and the agent
    /// still idle and unwatched. The session stays stored, so the next send
    /// resumes it; the transcript gets a `note` saying so.
    fn stop_idle(&self, timer: tokio::task::Id) {
        let session = {
            let mut state = self.state();
            if state.idle_timer.as_ref().map(AbortHandle::id) != Some(timer) {
                return;
            }
            state.idle_timer = None;
            if !state.stoppable() {
                return;
            }
            state.subagents.clear();
            state.shells.clear();
            state.open.clear();
            let session = state.session.take();
            if let (Some(session), Some(delay)) = (&session, self.idle_stop) {
                let seconds = delay.as_secs();
                let idle = match seconds {
                    60.. => format!("{} min", seconds / 60),
                    _ => format!("{seconds} s"),
                };
                let text = format!(
                    "{} stopped after {idle} of inactivity; the next prompt resumes it",
                    session.name
                );
                state.push(&self.path, json!({ "kind": "note", "text": text }));
            }
            session
        };
        tracing::info!(root = %self.path.display(), session = self.name(), "stopping the idle agent");
        drop(session);
        self.changed.notify_one();
    }

    pub fn state(&self) -> MutexGuard<'_, ConversationState> {
        lock(&self.state)
    }

    pub fn layout(&self) -> Layout {
        lock(&self.layout).clone()
    }

    pub fn id(&self) -> String {
        self.state().id.clone()
    }

    pub fn name(&self) -> String {
        self.state().name.clone()
    }

    /// `dev/seen`: the user saw the session as it is, so its last turn is not unread.
    pub fn seen(&self) {
        let was = std::mem::take(&mut self.state().unread);
        if was {
            self.changed.notify_one();
        }
    }

    /// Signals that the context's summary may have changed.
    pub fn changed(&self) {
        self.changed.notify_one();
    }

    pub fn push(&self, update: Value) {
        self.state().push(&self.path, update);
        self.changed.notify_one();
    }

    /// Takes in an update of the agent; `background` when it is about a tool
    /// call whose input asks to run in the background. A `usage`, `config` or
    /// `commands` update is broadcast and kept as the latest, not logged.
    pub fn agent_update(self: &Arc<Self>, mut update: Value, background: bool) {
        let mut state = self.state();
        match update["kind"].as_str() {
            Some("usage") => {
                let cost = &update["cost"];
                if let (Some(amount), Some(currency)) =
                    (cost["amount"].as_f64(), cost["currency"].as_str())
                    && let Some(spent) = state.spent(amount)
                    && let Some(text) = self.spend.add(spent, currency)
                {
                    state.push(&self.path, json!({ "kind": "note", "text": text }));
                }
                return state.usage(&self.path, update);
            }
            Some("config") => {
                if let Value::Array(options) = update["options"].take()
                    && state.agent_config(&self.path, options)
                {
                    self.changed.notify_one();
                }
                return;
            }
            Some("commands") => {
                if let Value::Array(commands) = update["commands"].take() {
                    state.commands(&self.path, commands);
                }
                return;
            }
            Some("compaction") => {
                if state.compaction(&self.path, update) {
                    self.settle(&mut state);
                    self.changed.notify_one();
                }
                return;
            }
            Some("compaction_summary") => {
                if let Some(compaction) = &mut state.compaction
                    && compaction.entry["id"] == update["id"]
                {
                    compaction.streamed = true;
                }
            }
            _ => {}
        }
        let mut changed = state.track(&mut update, background);
        let acting = match (update["kind"].as_str(), update["id"].as_str()) {
            (Some("tool_call"), _) => acts(update["tool_kind"].as_str()),
            (Some("tool_call_update"), Some(id)) => {
                state.open.iter().any(|call| call.id == id && call.acts)
            }
            _ => false,
        };
        if acting {
            let layout = self.layout();
            let cwd = state.cwd(&layout);
            let at = acted_in(&update, &layout, &cwd)
                .or_else(|| state.at.clone())
                .or_else(|| layout.tree_of(&cwd).map(Path::to_owned));
            if at != state.at {
                state.at = at;
                changed = true;
            }
        }
        let (shells, said) = state.follow_shell(&mut update);
        changed |= shells;
        if said {
            state.push(&self.path, update);
        }
        if changed {
            self.settle(&mut state);
            self.changed.notify_one();
        }
    }

    /// Takes the root's [`Turn`] if it is free, or else joins the FIFO queue and pushes
    /// the update `queued(id)` under the same lock. Also returns the current epoch.
    pub fn enter(
        self: &Arc<Self>,
        client_id: Option<String>,
        merges: Option<String>,
        queued: impl FnOnce(u64) -> Value,
    ) -> (u64, Entry) {
        self.enter_announced(client_id, merges, |_| None, queued)
    }

    /// The sends the one that just started takes along, see [`Merged`].
    pub fn take_merged(&self) -> Vec<Merged> {
        std::mem::take(&mut self.state().merged)
    }

    /// [`Conversation::enter`], pushing first under the same lock the update
    /// `announce` makes of whether the send is to wait (`true`) or start.
    pub fn enter_announced(
        self: &Arc<Self>,
        client_id: Option<String>,
        merges: Option<String>,
        announce: impl FnOnce(bool) -> Option<Value>,
        queued: impl FnOnce(u64) -> Value,
    ) -> (u64, Entry) {
        let mut state = self.state();
        if let Some(update) = announce(state.busy) {
            state.push(&self.path, update);
        }
        let epoch = state.epoch;
        if !state.busy {
            state.busy = true;
            self.settle(&mut state);
            let turn = Turn {
                root: Some(self.clone()),
            };
            self.changed.notify_one();
            return (epoch, Entry::Started(turn));
        }
        state.next_queued += 1;
        let id = state.next_queued;
        let (start, receiver) = oneshot::channel();
        state.queue.push_back(Waiter {
            id,
            client_id,
            merges,
            start,
        });
        state.push(&self.path, queued(id));
        let entry = Entry::Queued {
            id,
            start: receiver,
        };
        self.changed.notify_one();
        (epoch, entry)
    }

    /// The agent connection when a send may steer the running turn instead of
    /// queueing: a turn runs and the agent supports steering. Sends waiting in
    /// the queue do not stop it: they keep their order among themselves, while a
    /// steered one reaches the running turn at once. Nothing is steered into a
    /// slash command or a compaction, which a steer would cut short.
    pub fn steerable(&self) -> Option<(ConnectionTo<Agent>, SessionId, Steering)> {
        let state = self.state();
        if state.command || state.compacting() {
            return None;
        }
        let session = state.session.as_ref()?;
        let how = match session.steers {
            Steering::Extension if session.steering => Steering::Extension,
            Steering::Prompt if state.steers.as_ref().is_some_and(|s| s.open > 0) => {
                Steering::Prompt
            }
            _ => return None,
        };
        if !state.busy {
            return None;
        }
        let (cx, id) = session.conn.clone()?;
        Some((cx, id, how))
    }

    /// Passes the turn on under the lock, so a waiter is either started here or
    /// removed by [`Conversation::unqueue`]/[`Conversation::reset`], never both.
    fn hand_off(self: &Arc<Self>, state: &mut ConversationState) {
        self.changed.notify_one();
        while let Some(waiter) = state.queue.pop_front() {
            let turn = Turn {
                root: Some(self.clone()),
            };
            let merges = waiter.merges.is_some();
            match waiter.start.send(Ok(turn)) {
                Ok(()) => {
                    while merges && state.queue.front().is_some_and(|w| w.merges.is_some()) {
                        let Some(next) = state.queue.pop_front() else {
                            break;
                        };
                        // One whose client went away is not sent for it.
                        if next.start.send(Err(RpcError::new(MERGED))).is_ok() {
                            state.merged.push(Merged {
                                id: next.id,
                                client_id: next.client_id,
                                note: next.merges.unwrap_or_default(),
                            });
                        }
                    }
                    return;
                }
                Err(rejected) => {
                    if let Ok(mut turn) = rejected {
                        turn.root = None;
                    }
                }
            }
        }
        state.busy = false;
        self.settle(state);
    }

    /// Claims consecutive prompts under the same lock as hand_off. A stale
    /// edit must never take only part of the text shown to the user.
    pub fn unqueue(&self, ids: &[u64]) -> bool {
        let mut state = self.state();
        let Some(&first) = ids.first() else {
            return false;
        };
        let Some(index) = state.queue.iter().position(|w| w.id == first) else {
            return false;
        };
        if !ids.iter().enumerate().all(|(offset, id)| {
            state
                .queue
                .get(index + offset)
                .is_some_and(|w| w.id == *id && (ids.len() == 1 || w.merges.is_some()))
        }) {
            return false;
        }
        let removed: Vec<_> = state.queue.drain(index..index + ids.len()).collect();
        for waiter in removed {
            state.drop_waiter(&self.path, waiter, UNQUEUED);
        }
        self.changed.notify_one();
        true
    }

    /// Removes every waiting send, in queue order, as [`Conversation::unqueue`] does.
    pub fn unqueue_all(&self) {
        let mut state = self.state();
        for waiter in std::mem::take(&mut state.queue) {
            state.drop_waiter(&self.path, waiter, UNQUEUED);
        }
        self.changed.notify_one();
    }

    /// Registers `conn` and enqueues the subscribe response under the same lock,
    /// so no live notification can overtake the replay. `review` is what waits
    /// for review in the context, `sessions` its sessions.
    pub fn subscribe(
        self: &Arc<Self>,
        conn: u64,
        outbox: &Outbox,
        id: &Value,
        review: Option<Review>,
        sessions: Value,
    ) {
        let mut state = self.state();
        state.subscribers.insert(conn, outbox.clone());
        self.settle(&mut state);
        let mut session = state.agent().map(|agent| {
            let mut session = json!({
                "agent": agent,
                "state": if state.busy { "working" } else { "idle" },
                "turns": state.saved.turns,
                "subagents": state.subagents(true),
            });
            if !state.shells.is_empty() {
                session["shells"] = state.shells().into();
            }
            if let Some(usage) = &state.usage {
                session["usage"] = usage.clone();
            }
            if let Some(config) = &state.config {
                session["config"] = config.clone().into();
            }
            if let Some(commands) = &state.commands {
                session["commands"] = commands.clone().into();
            }
            if state.compacting() {
                session["compacting"] = true.into();
            }
            if let Some(since) = state.since {
                session["since"] = since.into();
            }
            session
        });
        if review.is_some() || session.is_some() {
            let review = review.unwrap_or_default();
            let session = session.get_or_insert_with(|| json!({}));
            session["review"] = review.hunks.into();
            session["review_files"] = review.files.into();
        }
        let mut result = json!({
            "session": session,
            "events": state.log,
            "permissions": state.permissions.values().map(|p| &p.params).collect::<Vec<_>>(),
            "sessions": sessions,
        });
        // A session without an agent yet has no `session.config` to carry them.
        if state.agent().is_none()
            && let Some(config) = &state.config
        {
            result["config"] = config.clone().into();
        }
        let _ = outbox.send(Outgoing::Message(wire::response(id, result)));
    }

    /// The `dev/switch` result: goes on with the conversation with `agent`
    /// unless it is the current one already or `dry_run`, telling what that
    /// hands over to it with the next prompt. Refused while the agent is at
    /// work, so that no turn is cut and no waiting send is lost.
    pub fn switch(
        self: &Arc<Self>,
        registry: &Registry,
        agent: &str,
        dry_run: bool,
    ) -> Result<Value, RpcError> {
        let name = |id: &str| {
            registry
                .get(id)
                .map_or_else(|| id.to_owned(), |s| s.name.clone())
        };
        let spec = registry
            .get(agent)
            .ok_or_else(|| RpcError::new(format!("unknown agent {agent}")))?;
        if !registry::is_available(&spec.command[0]) {
            return Err(RpcError::new(format!(
                "{} is not installed: {} is not on the daemon's PATH",
                spec.name, spec.command[0]
            )));
        }
        let session = {
            let mut state = self.state();
            let from = state.agent().map(str::to_owned);
            let handover = state.handover_estimate(agent, name);
            let mut result = json!({ "agent": agent, "from": from, "handover": handover });
            if dry_run || from.as_deref() == Some(agent) {
                result["switched"] = false.into();
                return Ok(result);
            }
            if let Some(busy) = state.at_work() {
                return Err(RpcError::new(format!(
                    "{busy}: switch once it is done, or cancel it first"
                )));
            }
            let text = match &from {
                Some(from) => format!("switched from {} to {}", name(from), spec.name),
                None => format!("switched to {}", spec.name),
            };
            let note = json!({
                "kind": "note",
                "text": text,
                "switch": { "from": from, "to": agent, "handover": result["handover"] },
            });
            let session = state.switch_agent(&self.path, agent, note);
            self.settle(&mut state);
            result["switched"] = true.into();
            (session, result)
        };
        let (session, result) = session;
        drop(session);
        self.changed.notify_one();
        Ok(result)
    }

    /// The fields of the `dev/roots` entry of its context that describe it, with
    /// its subagents' tool counts when `tools`.
    pub fn summary(&self, tools: bool) -> Value {
        self.state().summary(tools)
    }

    /// The fields of the `dev/top` entry of its context that describe it, but
    /// for its agent's CPU and memory.
    pub fn top(&self) -> Value {
        let state = self.state();
        let mut top = state.summary(false);
        if let Some(since) = state.since {
            top["since"] = since.into();
        }
        if let Some(activity) = state.activity(None) {
            top["activity"] = activity.into();
        }
        if !state.permissions.is_empty() {
            top["permission"] = true.into();
        }
        top["tools"] = state.tools.into();
        if let Some(usage) = &state.usage {
            top["usage"] = json!({ "used": usage["used"], "size": usage["size"] });
            if let Some(cost) = usage.get("cost") {
                top["cost"] = cost.clone();
            }
        }
        if let Some(pid) = state.session.as_ref().and_then(Session::pid) {
            top["pid"] = pid.into();
        }
        top["subagents"] = state
            .subagents
            .iter()
            .filter(|s| s.live)
            .map(|s| {
                let mut subagent = json!({
                    "id": s.id,
                    "name": s.name,
                    "task": s.task,
                    "tools": s.tools,
                    "since": s.since,
                });
                if s.background {
                    subagent["background"] = true.into();
                }
                if let Some(activity) = state.activity(Some(&s.id)) {
                    subagent["activity"] = activity.into();
                }
                subagent
            })
            .collect();
        top
    }

    /// Its entry in a list of the context's sessions: [`Conversation::summary`]
    /// with its name and what the list tells besides.
    pub fn entry(&self, tools: bool) -> Value {
        let state = self.state();
        let mut entry = state.summary(tools);
        state.describe(&mut entry);
        entry
    }

    /// What `dev/session/list` tells of it besides its entry: where its agent
    /// runs (`cwd`), the tool call it runs (`activity`) and its last prompt
    /// (`last_prompt`), these two cut to a line.
    pub fn status(&self, entry: &mut Value) {
        let state = self.state();
        entry["cwd"] = json!(state.cwd(&self.layout()));
        if let Some(activity) = state.activity(None) {
            entry["activity"] = short(activity).into();
        }
        let last = state.log.iter().rev().find(|update| {
            update["kind"] == "turn_started" && !update.get("parent").is_some_and(Value::is_string)
        });
        if let Some(last) = last {
            let prompt = match (last["note"].as_str(), last["from"].as_str()) {
                (Some(note), Some(from)) => format!("message from {from}: {note}"),
                (Some(note), None) => note.to_owned(),
                (None, _) => "sketch".to_owned(),
            };
            entry["last_prompt"] = short(&prompt).into();
        }
    }

    /// Its `dev/top` entry in the list of its context's sessions.
    pub fn top_entry(&self) -> Value {
        let mut entry = self.top();
        self.state().describe(&mut entry);
        entry
    }

    /// Records `value` as `agent`'s preference for option `id`, with `options`
    /// the live session's options once it took it. Without them, the value is
    /// checked against the options last known, if any.
    pub fn prefer(
        &self,
        agent: &str,
        id: String,
        value: String,
        options: Option<Vec<Value>>,
    ) -> Result<(), RpcError> {
        let mut state = self.state();
        let known = match (&options, &state.config) {
            (Some(_), _) | (None, None) => None,
            (None, Some(known)) => {
                let mut known = known.clone();
                let option = known
                    .iter_mut()
                    .find(|option| option["id"] == *id)
                    .ok_or_else(|| RpcError::new(format!("unknown option {id}")))?;
                let listed = option["options"]
                    .as_array()
                    .is_some_and(|choices| choices.iter().any(|choice| choice["value"] == *value));
                if !listed {
                    return Err(RpcError::new(format!(
                        "unknown value {value} for option {id}"
                    )));
                }
                option["value"] = value.as_str().into();
                Some(known)
            }
        };
        state
            .saved
            .preferences
            .entry(agent.to_owned())
            .or_default()
            .insert(id, value);
        if let Some(options) = options {
            state.agent_config(&self.path, options);
        } else if let Some(known) = known {
            state.config(&self.path, known);
        }
        state.save();
        self.changed.notify_one();
        Ok(())
    }

    /// Whether an editor is subscribed.
    pub fn watched(&self) -> bool {
        !self.state().subscribers.is_empty()
    }

    pub fn subscribers(&self) -> Vec<(u64, Outbox)> {
        let state = self.state();
        let subscribers = state.subscribers.iter();
        subscribers
            .map(|(conn, outbox)| (*conn, outbox.clone()))
            .collect()
    }

    /// Forgets the connection `conn`, which closed.
    pub fn disconnect(self: &Arc<Self>, conn: u64) {
        let mut state = self.state();
        if state.subscribers.remove(&conn).is_some() {
            self.settle(&mut state);
        }
    }

    /// Stops storing it, then resets it: what it stored is gone already.
    pub fn forget(self: &Arc<Self>) {
        self.state().store = None;
        self.reset();
    }

    /// Subscribes `conn` without a replay: see [`crate::turn::send`].
    pub fn subscribe_quietly(self: &Arc<Self>, conn: u64, outbox: &Outbox) {
        let mut state = self.state();
        state.subscribers.insert(conn, outbox.clone());
        self.settle(&mut state);
    }

    pub fn add_permission(
        self: &Arc<Self>,
        generation: u64,
        title: String,
        tool_call_id: String,
        mut options: Vec<Value>,
        probe: Probe,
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
        if state.approval() == Some("all")
            && let Some(option) = allowing(&options)
        {
            drop(state);
            tracing::info!(root = %self.path.display(), session = self.name(), tool_call_id, "accepted: {title}");
            let selected = SelectedPermissionOutcome::new(option);
            let _ = responder.respond(RequestPermissionResponse::new(
                RequestPermissionOutcome::Selected(selected),
            ));
            return;
        }
        // The daemon's own "always allow", for a request whose agent offers none.
        let once = options
            .iter()
            .find(|option| option["kind"] == "allow_once")
            .and_then(|option| option["id"].as_str())
            .map(str::to_owned);
        let always = options.iter().any(|o| o["kind"] == "allow_always");
        let agent = state.agent().map(str::to_owned);
        let probe = state.probe(&tool_call_id, probe);
        let subject = probe.subject();
        let mut rule = None;
        if let (Some(subject), Some(once), Some(agent), false) =
            (subject.clone(), once, agent, always)
        {
            if let Some(found) = self.rules.find(&self.path, &agent, &subject) {
                let text = format!("allowed by rule: {}", subject.describe());
                let note = json!({
                    "kind": "note",
                    "text": text,
                    "rule": found,
                    "description": subject.short(),
                });
                state.push(&self.path, note);
                drop(state);
                tracing::info!(root = %self.path.display(), session = self.name(), tool_call_id, "allowed by rule {found}: {title}");
                let selected = SelectedPermissionOutcome::new(once);
                let _ = responder.respond(RequestPermissionResponse::new(
                    RequestPermissionOutcome::Selected(selected),
                ));
                self.changed.notify_one();
                return;
            }
            options.push(subject.option(&agent));
            rule = Some((subject, once));
        }
        let mut params = json!({"title":title,"tool_call_id":tool_call_id,"options":options});
        probe.describe(subject.as_ref(), &mut params);
        self.enqueue_request(
            state,
            Pending {
                generation,
                params,
                responder: Reply::Permission(responder),
                rule,
                asked: now(),
            },
        );
    }

    pub fn add_question(
        self: &Arc<Self>,
        generation: u64,
        title: String,
        form: Value,
        responder: Responder<CreateElicitationResponse>,
    ) {
        let state = self.state();
        let responder = Reply::Question(responder);
        if state.session.as_ref().map(|s| s.generation) != Some(generation) {
            drop(state);
            responder.cancel();
            return;
        }
        let params = json!({"title":title, "form":form, "options":[]});
        self.enqueue_request(
            state,
            Pending {
                generation,
                params,
                responder,
                rule: None,
                asked: now(),
            },
        );
    }

    fn enqueue_request(
        self: &Arc<Self>,
        mut state: MutexGuard<'_, ConversationState>,
        mut pending: Pending,
    ) {
        state.next_permission += 1;
        let id = state.next_permission;
        let params = &mut pending.params;
        params["root"] = json!(self.path);
        params["session"] = json!(state.name);
        params["id"] = id.into();
        if let Some(agent) = state.agent() {
            params["agent"] = agent.into();
        }
        let alert_session = state.name.clone();
        let alert_agent = state.agent().map(str::to_owned);
        let prefix = if params.get("form").is_some() {
            "needs an answer"
        } else {
            "needs permission"
        };
        let alert_title = format!("{prefix}: {}", params["title"].as_str().unwrap_or_default());
        let alert_desc = params["description"].as_str().map(str::to_owned);
        let has_local = state
            .subscribers
            .keys()
            .any(|c| !self.remote.is_remote_conn(*c));
        state.broadcast(&wire::notification("dev/permission", params.clone()));
        state.permissions.insert(id, pending);
        self.settle(&mut state);
        drop(state);
        self.changed.notify_one();
        self.notify_permission(
            id,
            alert_session,
            alert_agent,
            alert_title,
            alert_desc,
            has_local,
        );
    }

    fn workspace_name(&self) -> Option<String> {
        lock(&self.layout).name.clone()
    }

    fn notify_permission(
        self: &Arc<Self>,
        id: u64,
        session: String,
        agent: Option<String>,
        title: String,
        detail: Option<String>,
        has_local: bool,
    ) {
        let (cfg, base) = self.remote.notify_config();
        if !cfg.is_enabled() {
            return;
        }
        let alert = Alert {
            event: "permission",
            workspace: notify::workspace_label(&self.path, self.workspace_name().as_deref()),
            root: self.path.to_string_lossy().into_owned(),
            deep_link: notify::deep_link(base.as_deref(), &self.path, &session),
            session,
            agent,
            headline: title,
            detail,
        };
        if !has_local || cfg.permission_grace_secs == 0 {
            self.remote.emit_alert(alert);
            return;
        }
        let grace = Duration::from_secs(cfg.permission_grace_secs);
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let conv = self.clone();
        handle.spawn(async move {
            tokio::time::sleep(grace).await;
            if conv.state().permissions.contains_key(&id) {
                conv.remote.emit_alert(alert);
            }
        });
    }

    fn notify_turn_ended(
        &self,
        session: &str,
        agent: Option<String>,
        stop_reason: &str,
        err_msg: Option<String>,
        elapsed: u64,
        has_local: bool,
    ) {
        if stop_reason == "cancelled" {
            return;
        }
        let (cfg, base) = self.remote.notify_config();
        if !cfg.is_enabled() {
            return;
        }
        let is_error = stop_reason == "error";
        if !is_error && ((has_local && !cfg.always_notify) || elapsed < cfg.min_turn_secs) {
            return;
        }
        let alert = Alert {
            event: if is_error { "turn_error" } else { "turn_ended" },
            workspace: notify::workspace_label(&self.path, self.workspace_name().as_deref()),
            root: self.path.to_string_lossy().into_owned(),
            deep_link: notify::deep_link(base.as_deref(), &self.path, session),
            session: session.to_owned(),
            agent,
            headline: if is_error {
                "turn ended with an error".into()
            } else {
                format!("finished ({elapsed}s)")
            },
            detail: err_msg,
        };
        self.remote.emit_alert(alert);
    }

    /// Forms require an explicit ACP response. A missing permission option cancels a tool request.
    pub fn answer_permission(
        self: &Arc<Self>,
        id: u64,
        option_id: Option<String>,
        answer: Option<CreateElicitationResponse>,
    ) -> bool {
        let pending = {
            let mut state = self.state();
            let Some(request) = state.permissions.get(&id) else {
                return false;
            };
            if matches!(request.responder, Reply::Question(_)) != answer.is_some() {
                return false;
            }
            if answer.is_some() {
                let params = json!({"root":self.path, "session":state.name, "id":id});
                state.broadcast(&wire::notification("dev/questionDone", params));
            }
            let pending = state.permissions.remove(&id);
            self.settle(&mut state);
            pending
        };
        let Some(pending) = pending else {
            return false;
        };
        self.changed.notify_one();
        let responder = match pending.responder {
            Reply::Question(r) => {
                if let Some(answer) = answer {
                    let _ = r.respond(answer);
                }
                return true;
            }
            Reply::Permission(r) => r,
        };
        let option_id = match (option_id, pending.rule) {
            (Some(option), Some((subject, once))) if option == rules::ALWAYS => {
                let agent = pending.params["agent"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                let rule = self.rules.add(&self.path, &agent, subject.clone());
                let text = format!("always allowed from now on: {}", subject.describe());
                self.push(json!({
                    "kind": "note",
                    "text": text,
                    "rule": rule,
                    "description": subject.short(),
                }));
                Some(once)
            }
            (option_id, _) => option_id,
        };
        let outcome = match option_id {
            Some(option) => {
                RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(option))
            }
            None => RequestPermissionOutcome::Cancelled,
        };
        let _ = responder.respond(RequestPermissionResponse::new(outcome));
        true
    }

    pub fn cancel_permissions(self: &Arc<Self>) {
        let pending = {
            let mut state = self.state();
            let pending = std::mem::take(&mut state.permissions);
            self.settle(&mut state);
            pending
        };
        if !pending.is_empty() {
            self.changed.notify_one();
        }
        for (_, pending) in pending {
            pending.responder.cancel();
        }
    }

    /// Drops the session if it is still `generation`, reporting `message` to subscribers.
    /// The stored agent session is kept, so the next send resumes it.
    pub fn session_died(self: &Arc<Self>, generation: u64, message: &str) {
        let mut state = self.state();
        if state.session.as_ref().map(|s| s.generation) != Some(generation) {
            return;
        }
        state.session = None;
        state.subagents.clear();
        state.shells.clear();
        state.open.clear();
        state.permissions.retain(|_, p| p.generation != generation);
        state.end_compaction(&self.path);
        self.settle(&mut state);
        state.push(&self.path, json!({ "kind": "error", "message": message }));
        self.changed.notify_one();
    }

    /// Kills the agent, fails every waiting send and forgets the session, baseline,
    /// pending permissions and event log, on disk too. A running turn ends on its own.
    /// The session keeps its name, and its place in its context.
    pub fn reset(self: &Arc<Self>) {
        let session = {
            let mut state = self.state();
            state.epoch += 1;
            for waiter in std::mem::take(&mut state.queue) {
                state.drop_waiter(&self.path, waiter, "the session was reset");
            }
            let state = &mut *state;
            // Its worktree and the messages waiting for the user are no part
            // of the conversation.
            state.saved = Saved {
                preferences: std::mem::take(&mut state.saved.preferences),
                name: state.saved.name.take(),
                created: state.saved.created,
                isolated: state.saved.isolated.take(),
                held: std::mem::take(&mut state.saved.held),
                drafts: std::mem::take(&mut state.saved.drafts),
                messages: state.saved.messages,
                ..Saved::default()
            };
            state.usage = None;
            state.config = None;
            state.commands = None;
            state.compaction = None;
            state.subagents.clear();
            state.shells.clear();
            state.since = None;
            state.tools = 0;
            state.open.clear();
            state.log.clear();
            state.unstored = false;
            if let Some(store) = &mut state.store {
                store.clear(state.seq, &mut state.saved);
            }
            state.session.take()
        };
        drop(session);
        self.cancel_permissions();
        self.changed.notify_one();
    }

    /// Stops the agent of a session that is closed or deleted, cancelling what it
    /// is at; with `deleted`, forgets the session, on disk too. Refused while it
    /// is at work, unless `force`.
    pub fn stop(self: &Arc<Self>, deleted: bool, force: bool) -> Result<(), RpcError> {
        let (session, store) = {
            let mut state = self.state();
            if !force && let Some(busy) = state.at_work() {
                return Err(RpcError::new(format!(
                    "{busy}: cancel it first, or give force: true"
                )));
            }
            let error = if deleted {
                "the session was deleted"
            } else {
                "the session was closed"
            };
            state.epoch += 1;
            for waiter in std::mem::take(&mut state.queue) {
                state.drop_waiter(&self.path, waiter, error);
            }
            state.subagents.iter_mut().for_each(|s| s.live = false);
            state.shells.clear();
            state.open.clear();
            state.end_compaction(&self.path);
            state.store_unstored();
            let store = if deleted {
                state.store.take()
            } else {
                state.saved.closed = true;
                state.save();
                None
            };
            let session = state.session.take();
            self.settle(&mut state);
            (session, store)
        };
        drop(session);
        self.cancel_handover.notify_waiters();
        self.cancel_permissions();
        if let Some(store) = store {
            let seq = self.state().seq;
            store.remove(seq);
        }
        self.changed.notify_one();
        Ok(())
    }

    /// Opens it again if it was closed; whether it was.
    pub fn reopen(&self) -> bool {
        let mut state = self.state();
        if !state.saved.closed {
            return false;
        }
        state.saved.closed = false;
        state.save();
        self.changed.notify_one();
        true
    }

    /// Renames it to `name`.
    pub fn rename(&self, name: &str) {
        let mut state = self.state();
        state.name = name.to_owned();
        state.saved.name = Some(name.to_owned());
        state.save();
        self.changed.notify_one();
    }

    /// Stops storing the conversation and kills the agent, for a daemon that is
    /// exiting: what is on disk stays as it is for the next daemon to continue.
    pub fn shutdown(&self) {
        let session = {
            let mut state = self.state();
            state.flush_compaction(&self.path);
            state.store_unstored();
            state.store = None;
            state.session.take()
        };
        drop(session);
    }
}

/// The first allow-once option of a permission request, else its first allow.
fn allowing(options: &[Value]) -> Option<String> {
    let kind = |option: &&Value| option["kind"].as_str().unwrap_or_default().to_owned();
    options
        .iter()
        .find(|option| kind(option) == "allow_once")
        .or_else(|| {
            options
                .iter()
                .find(|option| kind(option).starts_with("allow"))
        })
        .and_then(|option| option["id"].as_str())
        .map(str::to_owned)
}

/// The `approvals` option as the session's options list it.
fn approvals_option(value: &str) -> Value {
    json!({
        "id": APPROVALS,
        "name": "Approvals",
        "category": APPROVALS,
        "value": value,
        "options": [
            {
                "value": "ask",
                "name": "Ask",
                "description": "Ask before anything that is not a read",
            },
            {
                "value": "all",
                "name": "Accept all",
                "description": "Answer every permission request with allow",
            },
        ],
    })
}

/// `text` on one line of 100 characters at most.
fn short(text: &str) -> String {
    const WIDTH: usize = 100;
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= WIDTH {
        return line;
    }
    let mut cut: String = line.chars().take(WIDTH - 1).collect();
    cut.push('…');
    cut
}

/// `update` with the `client_id` of the send it is about, when it has one.
pub fn with_client_id(mut update: Value, client_id: Option<&str>) -> Value {
    if let Some(client_id) = client_id {
        update["client_id"] = client_id.into();
    }
    update
}

fn streamed(update: &Value) -> bool {
    matches!(
        update["kind"].as_str(),
        Some("message" | "thought" | "compaction_summary")
    )
}

impl ConversationState {
    /// The agent of the running or stored conversation.
    pub fn agent(&self) -> Option<&str> {
        match &self.session {
            Some(session) => Some(&session.agent),
            None => self.saved.agent.as_deref(),
        }
    }

    /// What the agent is busy with, if anything: a turn, with or without sends
    /// waiting behind it, a permission request, a compaction or subagents.
    pub fn at_work(&self) -> Option<&'static str> {
        if self.busy {
            Some("a turn is running here")
        } else if !self.permissions.is_empty() {
            Some("the agent waits for a permission answer")
        } else if self.compacting() {
            Some("the agent is compacting its context")
        } else if self.subagents.iter().any(|s| s.live) {
            Some("subagents still run here")
        } else if !self.shells.is_empty() {
            Some("commands still run here in the background")
        } else {
            None
        }
    }

    /// The transcript an agent that saw it up to `seq` has not seen, its
    /// agents named by `name`.
    pub fn render(&self, seq: u64, name: impl Fn(&str) -> String) -> Option<Rendered> {
        handover::render(self.log.iter(), seq, name)
    }

    /// The context's `(used, size)` in tokens as the agent last told them.
    pub fn context(&self) -> Option<(u64, u64)> {
        let usage = self.usage.as_ref()?;
        let size = usage["size"].as_u64().filter(|&size| size > 0)?;
        Some((usage["used"].as_u64()?, size))
    }

    /// The context's `(used, size)` in tokens as the agent last told them,
    /// when the daemon may have it compacted: the agent is up, offers
    /// `/compact`, and sits idle after a turn that ran no slash command.
    pub fn compactable(&self) -> Option<(u64, u64)> {
        let offers = self.saved.compacts.get(self.agent()?) == Some(&true);
        if self.busy || self.command || self.session.is_none() || !offers {
            return None;
        }
        self.context()
    }

    /// What the agent spent since its cost was last taken in, its cumulative
    /// cost now being `amount`; a cost under the last one is a new native
    /// session's. `None` when nothing was spent, and for the first cost of a
    /// conversation that had turns before its costs were kept: when it was
    /// spent is not known.
    fn spent(&mut self, amount: f64) -> Option<f64> {
        let agent = self.agent()?.to_owned();
        let last = match self.saved.costs.insert(agent, amount) {
            Some(last) => last,
            None if self.saved.turns > 0 && self.saved.costs.len() == 1 => {
                self.save();
                return None;
            }
            None => 0.0,
        };
        let spent = if amount < last { amount } else { amount - last };
        (spent > 0.0).then(|| {
            self.save();
            spent
        })
    }

    /// The agent whose compaction would summarize the conversation for `to`,
    /// with its native session and the `seq` it saw up to: the current agent
    /// or else the last one switched away from, if it is not `to`, has a
    /// native session and offers `/compact`.
    pub fn compactor(&self, to: &str) -> Option<(String, String, u64)> {
        let (agent, session_id, seen) = match self.agent() {
            Some(current) if current != to => (
                current.to_owned(),
                self.saved.session_id.clone()?,
                self.saved.handover.unwrap_or(self.seq),
            ),
            _ => {
                let previous = self.saved.previous.as_deref().filter(|p| *p != to)?;
                let known = self.saved.sessions.get(previous)?;
                (previous.to_owned(), known.session_id.clone(), known.seen)
            }
        };
        (self.saved.compacts.get(&agent) == Some(&true)).then_some((agent, session_id, seen))
    }

    /// How `rendered` goes to `to`: as it is when short; else summarised by
    /// the [`ConversationState::compactor`], with its stored summary when it compacted
    /// and no turn ran since; else [`Rendered::bounded`].
    pub fn plan(&self, rendered: &Rendered, to: &str, name: impl Fn(&str) -> String) -> Plan {
        let budget = handover::budget();
        if rendered.size() <= handover::as_is_chars() {
            return Plan::Ready(rendered.bounded(budget));
        }
        let Some((agent, session_id, seen)) = self.compactor(to) else {
            return Plan::Ready(rendered.bounded(budget));
        };
        if let Some((summary, seq)) = self.fresh_summary() {
            let by = name(&agent);
            let handover = rendered.with_summary(summary, &by, seq, budget, How::SummaryStored);
            return Plan::Ready(handover);
        }
        Plan::Compact {
            agent,
            session_id,
            seen,
        }
    }

    /// The text and `seq` of the latest compaction summary of the transcript,
    /// if no turn started after it.
    fn fresh_summary(&self) -> Option<(&str, u64)> {
        for entry in self.log.iter().rev() {
            if entry.get("parent").is_some_and(Value::is_string) {
                continue;
            }
            match entry["kind"].as_str() {
                Some("turn_started") => return None,
                Some("compaction_summary") => {
                    let text = entry["text"].as_str().filter(|t| !t.trim().is_empty())?;
                    return Some((text, entry["seq"].as_u64()?));
                }
                _ => {}
            }
        }
        None
    }

    /// What a switch to `to` would hand over with the next prompt, as the
    /// `dev/switch` result tells it; `None` for nothing.
    pub fn handover_estimate(&self, to: &str, name: impl Fn(&str) -> String) -> Option<Value> {
        let rendered = self.render(self.unseen_by(to), &name)?;
        match self.plan(&rendered, to, &name) {
            Plan::Ready(handover) => Some(handover.estimate()),
            Plan::Compact { agent, .. } => {
                let context = (self.agent() == Some(agent.as_str()))
                    .then(|| self.usage.as_ref()?["used"].as_u64())
                    .flatten();
                Some(handover::compaction_estimate(handover::budget(), context))
            }
        }
    }

    /// The `seq` after which `agent` has not seen the transcript, were the
    /// conversation switched to it now.
    pub fn unseen_by(&self, agent: &str) -> u64 {
        if self.agent() == Some(agent) {
            return self.saved.handover.unwrap_or(self.seq);
        }
        self.saved.sessions.get(agent).map_or(0, |known| known.seen)
    }

    /// Goes on with the conversation with `to`, an agent other than the current
    /// one, and pushes `note` saying so: the current agent's native session is
    /// kept for a return, `to`'s comes back if it had one, and what `to` has not
    /// seen is handed over with its next prompt. Returns the session of the
    /// agent switched away from, to drop once the lock is released.
    pub fn switch_agent(&mut self, root: &Path, to: &str, note: Value) -> Option<Session> {
        let seen = self.saved.handover.unwrap_or(self.seq);
        if let (Some(from), Some(session_id)) = (
            self.agent().map(str::to_owned),
            self.saved.session_id.take(),
        ) {
            self.saved.previous = Some(from.clone());
            self.saved
                .sessions
                .insert(from, store::Known { session_id, seen });
        }
        let known = self.saved.sessions.remove(to);
        self.saved.handover = Some(known.as_ref().map_or(0, |known| known.seen));
        self.saved.session_id = known.map(|known| known.session_id);
        self.saved.agent = Some(to.to_owned());
        self.usage = None;
        self.config = None;
        self.commands = None;
        self.open.clear();
        let session = self.session.take();
        self.push(root, note);
        self.save();
        session
    }

    /// `probe`, of the permission request about the tool call `id`, with what
    /// it lacks taken from the call's updates.
    fn probe(&self, id: &str, mut probe: Probe) -> Probe {
        let logged = self
            .log
            .iter()
            .rev()
            .find(|entry| entry["kind"] == "tool_call" && entry["id"] == id);
        if let Some(logged) = logged {
            let text = |key: &str| logged[key].as_str().map(str::to_owned);
            probe.tool_name = probe.tool_name.or_else(|| text("tool_name"));
            probe.kind = probe.kind.or_else(|| text("tool_kind"));
            if probe.locations.is_empty() {
                probe.locations = logged["locations"].as_array().cloned().unwrap_or_default();
            }
        }
        probe
    }

    /// The `approvals` preference of the root's agent, if it has one.
    fn approval(&self) -> Option<&str> {
        let preferences = self.saved.preferences.get(self.agent()?)?;
        preferences.get(APPROVALS).map(String::as_str)
    }

    /// [`ConversationState::config`] with `options` as the agent lists them, to which
    /// the `approvals` option is added for a live agent that has it.
    pub fn agent_config(&mut self, root: &Path, mut options: Vec<Value>) -> bool {
        if let Some(agent) = self.agent() {
            crate::options::learn(agent, &options);
        }
        if self.session.as_ref().is_some_and(|s| s.approvals) {
            options.push(approvals_option(self.approval().unwrap_or("ask")));
        }
        self.config(root, options)
    }

    /// Whether the agent runs with no turn, waiting send, pending permission, live
    /// subagent nor subscriber, and the daemon is not exiting.
    fn stoppable(&self) -> bool {
        self.session.as_ref().is_some_and(|s| s.conn.is_some())
            && !self.busy
            && self.queue.is_empty()
            && self.permissions.is_empty()
            && self.subscribers.is_empty()
            && !self.subagents.iter().any(|s| s.live)
            && self.shells.is_empty()
            && !self.compacting()
            && self.store.is_some()
    }

    pub fn save(&mut self) {
        self.saved.usage.clone_from(&self.usage);
        self.saved.config.clone_from(&self.config);
        if let Some(store) = &mut self.store {
            store.save(self.seq, &self.saved);
        }
    }

    /// Broadcasts `update`, stores it and retains it for replay, with its `seq`
    /// added, after the compaction entry held back if any. A turn's end ends a
    /// compaction the agent left running.
    pub fn push(&mut self, root: &Path, update: Value) {
        self.flush_compaction(root);
        if update["kind"] == "turn_ended" {
            self.end_compaction(root);
        }
        self.append(root, update);
    }

    fn append(&mut self, root: &Path, update: Value) {
        let mut message = self.broadcast_update(root, update);
        let mut update = message["params"]["update"].take();
        update["seq"] = self.seq.into();
        match update["kind"].as_str() {
            Some("turn_started") => {
                self.since = Some(now());
                self.tools = 0;
                self.open.clear();
            }
            Some("turn_ended") => {
                for subagent in &mut self.subagents {
                    subagent.live = false;
                }
                self.since = None;
                self.open.clear();
            }
            _ => {}
        }
        let chunk = streamed(&update);
        let kept = self.log.retain(update);
        if let Some(store) = &mut self.store {
            match kept {
                Kept::Pushed | Kept::Merged => {
                    if self.unstored
                        && matches!(kept, Kept::Pushed)
                        && let Some(run) = self.log.before_last()
                    {
                        store.append(self.seq, &self.saved, run);
                    }
                    if !chunk && let Some(last) = self.log.back() {
                        store.append(self.seq, &self.saved, last);
                    }
                    self.unstored = chunk;
                }
                // The transcript keeps it, for a restore to fold it again.
                Kept::Folded(update) => store.append(self.seq, &self.saved, &update),
                Kept::Repeated => {}
            }
            if store.bloated(self.log.len()) {
                let stored = self.log.len() - usize::from(self.unstored);
                store.rotate(self.seq, &mut self.saved, self.log.iter().take(stored));
            }
        }
        self.log.trim();
    }

    /// Broadcasts `update` under the next `seq`; returns the notification.
    fn broadcast_update(&mut self, root: &Path, update: Value) -> Value {
        self.seq += 1;
        let mut params = json!({ "root": root, "session": self.name, "seq": self.seq });
        params["update"] = update;
        let message = wire::notification("dev/update", params);
        self.broadcast(&message);
        message
    }

    /// Broadcasts a `usage` update and keeps it as the latest, unless it repeats
    /// it; one without a cost keeps the last known cost. The compaction entry
    /// held back gets its context size from it.
    fn usage(&mut self, root: &Path, mut update: Value) {
        // The cost is cumulative, and only the update ending a turn carries it.
        if update.get("cost").is_none()
            && let Some(cost) = self.usage.as_ref().and_then(|usage| usage.get("cost"))
        {
            update["cost"] = cost.clone();
        }
        if let Some(compaction) = &mut self.compaction
            && compaction.held
        {
            if let Some(used) = update["used"].as_u64().filter(|&used| used > 0) {
                compaction.entry["after"] = used.into();
            }
            self.flush_compaction(root);
        }
        let mut usage = update.clone();
        if let Some(fields) = usage.as_object_mut() {
            fields.remove("kind");
        }
        if self.usage.as_ref() != Some(&usage) {
            self.broadcast_update(root, update);
            self.usage = Some(usage);
            self.save();
        }
    }

    /// Without options of its own (its agent has not run yet), takes those
    /// its agent last listed in any session, with the values the user picked
    /// for this one. With no agent yet, that is the one a client says it will
    /// send to (`wanted`), else the one taken before, else `default`: the
    /// options shown are those of the agent the first prompt goes to.
    pub fn seed_config(&mut self, wanted: Option<&str>, default: Option<&str>) {
        let agent = self
            .agent()
            .or(wanted)
            .or(self.seeded.as_deref())
            .or(default)
            .map(str::to_owned);
        let Some(agent) = agent else {
            return;
        };
        if self.config.is_some() && self.seeded.as_ref().is_none_or(|seeded| *seeded == agent) {
            return;
        }
        let Some(mut options) = crate::options::of(&agent) else {
            // Those of another agent say nothing of this one.
            if self.seeded.is_some() {
                self.config = None;
                self.seeded = Some(agent);
            }
            return;
        };
        if let Some(picked) = self.saved.preferences.get(&agent) {
            for option in &mut options {
                let Some(value) = option["id"].as_str().and_then(|id| picked.get(id)) else {
                    continue;
                };
                let listed = option["options"]
                    .as_array()
                    .is_some_and(|choices| choices.iter().any(|choice| choice["value"] == **value));
                if listed {
                    option["value"] = value.as_str().into();
                }
            }
        }
        // Not stored, nor told: a directory only looked at keeps no conversation.
        self.config = Some(options);
        self.seeded = Some(agent);
    }

    /// The agent its options are of while it has none: see
    /// [`ConversationState::seed_config`].
    pub fn seeded(&self) -> Option<&str> {
        self.seeded.as_deref()
    }

    /// Broadcasts a `config` update and keeps its options as the latest, unless
    /// they repeat them; true if they changed.
    pub fn config(&mut self, root: &Path, options: Vec<Value>) -> bool {
        if self.config.as_ref() == Some(&options) {
            return false;
        }
        self.broadcast_update(
            root,
            json!({ "kind": "config", "options": options.clone() }),
        );
        self.config = Some(options);
        self.seeded = None;
        self.save();
        true
    }

    /// Broadcasts a `commands` update and keeps its commands as the latest,
    /// unless they repeat them.
    fn commands(&mut self, root: &Path, commands: Vec<Value>) {
        if self.commands.as_ref() == Some(&commands) {
            return;
        }
        if let Some(agent) = self.agent().map(str::to_owned) {
            let compacts = commands.iter().any(|command| command["name"] == "compact");
            if self.saved.compacts.insert(agent, compacts) != Some(compacts) {
                self.save();
            }
        }
        self.broadcast_update(
            root,
            json!({ "kind": "commands", "commands": commands.clone() }),
        );
        self.commands = Some(commands);
    }

    fn compacting(&self) -> bool {
        self.compaction
            .as_ref()
            .is_some_and(|c| c.entry["status"] == "started")
    }

    /// Takes in a `compaction` update: merged into what is known of its
    /// compaction, it is logged unless it tells nothing new. A summary it
    /// carries is logged as a `compaction_summary` before it, unless it came in
    /// chunks already. `before` defaults to the context size last reported.
    /// Returns whether [`ConversationState::compacting`] changed.
    fn compaction(&mut self, root: &Path, mut update: Value) -> bool {
        let compacting = self.compacting();
        let summary = update
            .as_object_mut()
            .and_then(|fields| fields.remove("summary"));
        let known = self
            .compaction
            .as_ref()
            .is_some_and(|c| c.entry["id"] == update["id"]);
        let compaction = match &mut self.compaction {
            Some(compaction) if known => {
                let mut entry = compaction.entry.clone();
                if let (Some(entry), Value::Object(fields)) = (entry.as_object_mut(), update) {
                    entry.extend(fields);
                }
                if entry == compaction.entry {
                    return false;
                }
                compaction.entry = entry;
                compaction
            }
            _ if update.get("status").is_none() => return false,
            _ => {
                self.flush_compaction(root);
                if update.get("before").is_none()
                    && let Some(used) = self.usage.as_ref().and_then(|u| u.get("used"))
                {
                    update["before"] = used.clone();
                }
                self.compaction.insert(Compaction {
                    entry: update,
                    held: false,
                    streamed: false,
                })
            }
        };
        let entry = compaction.entry.clone();
        let summary = summary
            .filter(|summary| summary.as_str().is_some_and(|s| !s.is_empty()))
            .filter(|_| !compaction.streamed);
        compaction.held = entry["status"] == "completed" && entry.get("after").is_none();
        let held = compaction.held;
        if let Some(text) = summary {
            let id = entry["id"].clone();
            self.append(
                root,
                json!({ "kind": "compaction_summary", "id": id, "text": text }),
            );
        }
        if !held {
            let done = entry["status"] == "completed";
            let id = entry["id"].clone();
            self.append(root, entry);
            if done {
                self.rotate(&id);
            }
        }
        compacting != self.compacting()
    }

    /// Logs the compaction entry held back, if any.
    fn flush_compaction(&mut self, root: &Path) {
        if let Some(compaction) = &mut self.compaction
            && compaction.held
        {
            compaction.held = false;
            let entry = compaction.entry.clone();
            let id = entry["id"].clone();
            self.append(root, entry);
            self.rotate(&id);
        }
    }

    /// Rotates the stored transcript now that the compaction `id` completed:
    /// it starts again where that compaction did. The log keeps what came
    /// before, as the archives do.
    fn rotate(&mut self, id: &Value) {
        let Some(store) = &mut self.store else { return };
        let of_compaction = |update: &Value| {
            matches!(
                update["kind"].as_str(),
                Some("compaction" | "compaction_summary")
            ) && update["id"] == *id
        };
        let Some(from) = self.log.iter().position(of_compaction) else {
            return;
        };
        let stored = self.log.len() - usize::from(self.unstored);
        store.rotate(
            self.seq,
            &mut self.saved,
            self.log.iter().take(stored).skip(from),
        );
    }

    /// Logs the running compaction, if any, as cancelled: nothing will end it.
    fn end_compaction(&mut self, root: &Path) {
        if let Some(compaction) = &mut self.compaction
            && compaction.entry["status"] == "started"
        {
            compaction.entry["status"] = "cancelled".into();
            let entry = compaction.entry.clone();
            self.append(root, entry);
        }
    }

    /// Whether a turn runs or is handed to a waiting send.
    pub fn busy(&self) -> bool {
        self.busy
    }

    /// The tree its agent acted in last, in a workspace of several.
    pub fn at(&self) -> Option<&Path> {
        self.at.as_deref()
    }

    /// Whether it has an agent, a turn, a waiting send or a retained event.
    pub fn active(&self) -> bool {
        self.agent().is_some() || self.busy || !self.queue.is_empty() || !self.log.is_empty()
    }

    /// See [`Conversation::summary`].
    fn summary(&self, tools: bool) -> Value {
        let mut summary = json!({
            "agent": self.agent(),
            "state": if self.busy { "working" } else { "idle" },
            "turns": self.saved.turns,
            "queued": self.queue.len(),
            "subagents": self.subagents(tools),
        });
        if !self.shells.is_empty() {
            summary["shells"] = self.shells().into();
        }
        if let Some(at) = &self.at {
            summary["tree"] = json!(at);
        }
        if self.compacting() {
            summary["compacting"] = true.into();
        }
        for (key, category) in [
            ("model", "model"),
            ("effort", "thought_level"),
            ("mode", "mode"),
        ] {
            if let Some(name) = self.picked(category) {
                summary[key] = name.into();
            }
        }
        if self.approval() == Some("all") {
            summary[APPROVALS] = "all".into();
        }
        // What a client orders the sessions by: the one that waits for the user longest
        // first, then those that ended a turn nobody saw.
        if let Some(asked) = self.permissions.values().map(|p| p.asked).min() {
            summary["asked"] = asked.into();
        }
        if let Some(ended) = self.ended {
            summary["ended"] = ended.into();
        }
        if self.unread && !self.busy {
            summary["unread"] = true.into();
        }
        summary
    }

    /// Adds to `entry` what a list of the context's sessions tells of it besides
    /// its summary: its name and id, a state that also says `waiting` for a
    /// permission request and `closed`, when its turn started, and how it was made.
    fn describe(&self, entry: &mut Value) {
        entry["name"] = self.name.as_str().into();
        entry["id"] = self.id.as_str().into();
        entry["state"] = if self.saved.closed {
            "closed"
        } else if !self.permissions.is_empty() {
            "waiting"
        } else if self.busy {
            "working"
        } else {
            "idle"
        }
        .into();
        if let Some(since) = self.since {
            entry["since"] = since.into();
        }
        describe_saved(&self.saved, entry);
    }

    /// Where its agent runs.
    fn cwd(&self, layout: &Layout) -> PathBuf {
        match (&self.saved.isolated, &self.saved.cwd) {
            (Some(isolated), _) => isolated.tree.clone(),
            (None, Some(cwd)) => cwd.clone(),
            (None, None) => layout.cwd.clone(),
        }
    }

    /// The name of the current choice of the first option in `category`.
    fn picked(&self, category: &str) -> Option<&str> {
        let option = self
            .config
            .as_ref()?
            .iter()
            .find(|option| option["category"] == category)?;
        option["options"]
            .as_array()?
            .iter()
            .find(|choice| choice["value"] == option["value"])?["name"]
            .as_str()
    }

    /// Stores the run of chunks the log ends with, if it is not yet.
    fn store_unstored(&mut self) {
        if self.unstored
            && let Some(store) = &mut self.store
            && let Some(last) = self.log.back()
        {
            store.append(self.seq, &self.saved, last);
        }
        self.unstored = false;
    }

    /// Fails a waiting send with `error` and pushes its `unqueued` update.
    fn drop_waiter(&mut self, root: &Path, waiter: Waiter, error: &str) {
        let _ = waiter.start.send(Err(RpcError::new(error)));
        let unqueued = json!({ "kind": "unqueued", "id": waiter.id });
        self.push(root, with_client_id(unqueued, waiter.client_id.as_deref()));
    }

    /// Follows the subagents through an agent update; true if the live ones or
    /// their tasks changed. A subagent ends when its call does, or with the turn
    /// for one in the background (the agent holds the turn until those end). A
    /// tool call made under a finished or unknown one makes it live, in the background.
    /// The update starting a subagent's call gets its `name`, so the log keeps it.
    fn track(&mut self, update: &mut Value, background: bool) -> bool {
        let text = |key: &str| update[key].as_str();
        let mut changed = false;
        if let Some(parent) = text("parent")
            && text("kind") == Some("tool_call")
        {
            if !self.subagents.iter().any(|s| s.id == parent) {
                self.subagents.push(Subagent {
                    id: parent.to_owned(),
                    name: self.free_name(parent),
                    task: self.logged_title(parent),
                    tools: 0,
                    background: true,
                    live: false,
                    since: None,
                });
            }
            if let Some(subagent) = self.subagents.iter_mut().find(|s| s.id == parent) {
                subagent.tools += 1;
                if !subagent.live {
                    subagent.live = true;
                    subagent.background = true;
                    subagent.since.get_or_insert_with(now);
                    changed = true;
                }
            }
        }
        let (Some(id), Some(kind)) = (text("id"), text("kind")) else {
            return changed;
        };
        let starts = kind == "tool_call"
            && text("tool_name").is_some_and(|name| SUBAGENT_TOOLS.contains(&name));
        let index = match self.subagents.iter().position(|s| s.id == id) {
            // A call the log has from before a restart, which the agent runs again.
            Some(index) if starts && !self.subagents[index].live => {
                let subagent = &mut self.subagents[index];
                subagent.live = true;
                subagent.background = false;
                subagent.since = Some(now());
                changed = true;
                index
            }
            Some(index) => index,
            None if starts => {
                self.subagents.push(Subagent {
                    id: id.to_owned(),
                    name: self.free_name(id),
                    task: String::new(),
                    tools: 0,
                    background: false,
                    live: true,
                    since: Some(now()),
                });
                changed = true;
                self.subagents.len() - 1
            }
            None => return changed,
        };
        let subagent = &mut self.subagents[index];
        let name = starts.then(|| subagent.name.clone());
        subagent.background |= background;
        if let Some(title) = text("title")
            && title != subagent.task
        {
            subagent.task = title.to_owned();
            changed |= subagent.live;
        }
        if matches!(text("status"), Some("completed" | "failed"))
            && !subagent.background
            && subagent.live
        {
            subagent.live = false;
            changed = true;
        }
        if let Some(name) = name {
            update["name"] = name.into();
        }
        changed
    }

    /// The short name for a new subagent of tool call `id`, which no live one has.
    fn free_name(&self, id: &str) -> String {
        dev_socket::unique_name(id, |name| {
            self.subagents.iter().any(|s| s.live && s.name == name)
        })
    }

    /// The name and task of the subagent of tool call `id`, if it is known.
    pub fn subagent(&self, id: &str) -> Option<(String, String)> {
        let subagent = self.subagents.iter().find(|s| s.id == id)?;
        Some((subagent.name.clone(), subagent.task.clone()))
    }

    /// The last title the log has for tool call `id`, for a subagent that works on
    /// after the daemon that saw it start is gone.
    fn logged_title(&self, id: &str) -> String {
        self.log
            .iter()
            .rev()
            .filter(|entry| entry["id"] == id)
            .find_map(|entry| entry["title"].as_str())
            .unwrap_or("subagent")
            .to_owned()
    }

    /// Follows the tool calls through an agent update: which are still open, and
    /// how many the main agent made.
    fn follow_call(&mut self, update: &Value) {
        let text = |key: &str| update[key].as_str();
        let (Some(kind @ ("tool_call" | "tool_call_update")), Some(id)) =
            (text("kind"), text("id"))
        else {
            return;
        };
        let done = matches!(text("status"), Some("completed" | "failed"));
        match self.open.iter().position(|call| call.id == id) {
            Some(index) if done => {
                self.open.remove(index);
            }
            Some(index) => {
                let call = &mut self.open[index];
                if let Some(title) = text("title")
                    && title != call.title
                {
                    title.clone_into(&mut call.title);
                }
            }
            None if kind == "tool_call" => {
                let parent = text("parent");
                if parent.is_none() {
                    self.tools += 1;
                }
                if !done {
                    self.open.push(OpenCall {
                        id: id.to_owned(),
                        title: text("title").unwrap_or_default().to_owned(),
                        parent: parent.map(str::to_owned),
                        terminal: false,
                        acts: acts(text("tool_kind")),
                    });
                }
            }
            None => {}
        }
    }

    /// The title of the most recent open tool call of the subagent `parent`, or of
    /// the main agent's for `None`.
    fn activity(&self, parent: Option<&str>) -> Option<&str> {
        self.open
            .iter()
            .rev()
            .find(|call| call.parent.as_deref() == parent)
            .map(|call| call.title.as_str())
    }

    /// The live subagents, as `dev/roots` and `dev/subscribe` show them: `since`
    /// is when each started, in unix seconds, as `dev/top` gives a turn's start.
    fn subagents(&self, tools: bool) -> Vec<Value> {
        self.subagents
            .iter()
            .filter(|s| s.live)
            .map(|s| {
                let mut subagent =
                    json!({ "id": s.id, "name": s.name, "task": s.task, "since": s.since });
                if tools {
                    subagent["tools"] = s.tools.into();
                }
                subagent
            })
            .collect()
    }

    /// The commands running in the background: `since` as for a subagent.
    fn shells(&self) -> Vec<Value> {
        self.shells
            .iter()
            .map(|s| json!({ "id": s.id, "command": s.command, "since": s.since }))
            .collect()
    }

    /// Follows the commands left running in the background through an agent
    /// update, whose `terminal` and `exited` marks it takes: a call with a
    /// terminal that completes before its terminal exited left its command
    /// running, until an update tells the exit. Returns whether the running ones
    /// changed, and whether the update says anything else than an exit. Also
    /// follows the open calls (see [`State::follow_call`]).
    fn follow_shell(&mut self, update: &mut Value) -> (bool, bool) {
        let Some(fields) = update.as_object_mut() else {
            return (false, true);
        };
        let terminal = fields.remove("terminal").is_some();
        let exited = fields.remove("exited").is_some();
        let said = !exited || fields.len() > 2;
        let Some(id) = fields.get("id").and_then(Value::as_str) else {
            return (false, said);
        };
        if exited {
            let before = self.shells.len();
            self.shells.retain(|shell| shell.id != id);
            let changed = self.shells.len() != before;
            self.follow_call(update);
            return (changed, said);
        }
        let id = id.to_owned();
        let known = self.open.iter().find(|call| call.id == id);
        let started = fields.get("status").and_then(Value::as_str) == Some("completed")
            && (terminal || known.is_some_and(|call| call.terminal))
            && !self.shells.iter().any(|shell| shell.id == id);
        if started {
            let title = fields.get("title").and_then(Value::as_str);
            self.shells.push(Shell {
                command: title
                    .or(known.map(|call| call.title.as_str()))
                    .unwrap_or_default()
                    .to_owned(),
                id: id.clone(),
                since: now(),
            });
        }
        self.follow_call(update);
        if terminal && let Some(call) = self.open.iter_mut().find(|call| call.id == id) {
            call.terminal = true;
        }
        (started, said)
    }

    /// Rebuilds the log from a stored transcript and settles what the daemon that
    /// wrote it left in flight: a send still waiting is dropped (the editor keeps
    /// its text in the prompt history), and a turn that never ended is closed.
    fn restore(&mut self, root: &Path, transcript: Vec<Value>) {
        let resolved: HashSet<u64> = transcript
            .iter()
            .filter_map(|update| match update["kind"].as_str()? {
                "unqueued" => update["id"].as_u64(),
                "turn_started" => update["queue_id"].as_u64(),
                _ => None,
            })
            .chain(transcript.iter().flat_map(|update| {
                let merged = update["merged"].as_array().into_iter().flatten();
                merged.filter_map(|merged| merged["queue_id"].as_u64())
            }))
            .collect();
        for update in transcript {
            let Some(seq) = update["seq"].as_u64() else {
                continue;
            };
            self.seq = self.seq.max(seq);
            if update["kind"] == "queued" {
                let id = update["id"].as_u64().unwrap_or_default();
                self.next_queued = self.next_queued.max(id);
                if !resolved.contains(&id) {
                    continue;
                }
            }
            self.log.retain(update);
            self.log.trim();
        }
        // Subagents keep their names, should the agent go on with them.
        let named: Vec<(String, String)> = self
            .log
            .iter()
            .filter(|update| update["kind"] == "tool_call")
            .filter_map(|update| Some((update["id"].as_str()?, update["name"].as_str()?)))
            .map(|(id, name)| (id.to_owned(), name.to_owned()))
            .collect();
        let mut calls: HashMap<String, u64> = HashMap::new();
        for update in self.log.iter().filter(|u| u["kind"] == "tool_call") {
            if let Some(parent) = update["parent"].as_str() {
                *calls.entry(parent.to_owned()).or_default() += 1;
            }
        }
        for (id, name) in named {
            match self.subagents.iter_mut().find(|s| s.id == id) {
                Some(subagent) => subagent.name = name,
                None => self.subagents.push(Subagent {
                    task: self.logged_title(&id),
                    tools: calls.get(&id).copied().unwrap_or_default(),
                    id,
                    name,
                    background: false,
                    live: false,
                    since: None,
                }),
            }
        }
        let running = self
            .log
            .iter()
            .rev()
            .find_map(|update| match update["kind"].as_str() {
                Some("turn_started") => Some(true),
                Some("turn_ended") => Some(false),
                _ => None,
            });
        if running == Some(true) {
            self.push(root, json!({ "kind": "error", "message": INTERRUPTED }));
            self.push(
                root,
                json!({ "kind": "turn_ended", "stop_reason": "error" }),
            );
        }
    }

    fn broadcast(&mut self, message: &Value) {
        if self.subscribers.is_empty() {
            return;
        }
        let frame = wire::frame(message);
        self.subscribers
            .retain(|_, outbox| outbox.send(Outgoing::Frame(frame.clone())).is_ok());
    }
}

/// Adds to the list entry of a session what `saved` tells: when it was
/// created and from what.
pub fn describe_saved(saved: &Saved, entry: &mut Value) {
    if let Some(created) = saved.created {
        entry["created"] = created.into();
    }
    if let Some(origin) = &saved.origin {
        entry["origin"] = origin.clone();
    }
    if let Some(isolated) = &saved.isolated {
        entry["isolated"] = json!({
            "tree": isolated.tree,
            "branch": isolated.branch,
            "from": {
                "tree": isolated.from.tree,
                "branch": isolated.from.branch,
                "commit": isolated.from.commit,
            },
        });
    }
    if !saved.held.is_empty() {
        entry["held"] = saved.held.len().into();
        entry["attention"] = "held".into();
    }
    if !saved.drafts.is_empty() {
        entry["drafts"] = saved.drafts.len().into();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tool_call_acts_in_the_tree_it_names() {
        let trees = ["/w/st", "/w/st-6"].map(PathBuf::from).to_vec();
        let layout = Layout {
            home: "/w".into(),
            cwd: "/w/st".into(),
            trees,
            name: None,
            owned: Vec::new(),
        };
        let at = |update: Value| {
            acted_in(&update, &layout, Path::new("/w/st"))
                .map(|tree| tree.to_str().unwrap().to_owned())
        };
        let edit = json!({ "locations": [{ "path": "/w/st-6/src/a.rs" }], "title": "cd /w/st" });
        assert_eq!(at(edit).as_deref(), Some("/w/st-6"));
        let relative = json!({ "locations": [{ "path": "src/a.rs" }] });
        assert_eq!(at(relative).as_deref(), Some("/w/st"));
        let command = |title: &str| at(json!({ "title": title }));
        assert_eq!(command("git -C /w/st-6 status").as_deref(), Some("/w/st-6"));
        assert_eq!(command("cd /w/st && cargo test").as_deref(), Some("/w/st"));
        assert_eq!(
            command("cp /w/st-6/a /w/st/a").as_deref(),
            Some("/w/st"),
            "the one named last"
        );
        assert_eq!(command("ls /w/st-7 /w/stuff"), None);
        assert_eq!(command("cargo test"), None);
    }

    fn started(id: &str) -> Value {
        json!({ "kind": "tool_call", "id": id, "tool_name": "Agent", "title": "Explore" })
    }

    #[test]
    fn live_subagents_never_share_a_name() {
        let name = dev_socket::subagent_name("a");
        let twins: Vec<String> = (0..)
            .map(|n| format!("b{n}"))
            .filter(|id| dev_socket::subagent_name(id) == name)
            .take(2)
            .collect();
        let mut state = ConversationState::default();
        state.track(&mut started("a"), false);
        state.track(&mut started(&twins[0]), false);
        let names: Vec<&str> = state.subagents.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, [name.clone(), format!("{name}-2")]);

        // Once the first is done, its name is free again.
        let mut done = json!({ "kind": "tool_call_update", "id": "a", "status": "completed" });
        state.track(&mut done, false);
        state.track(&mut started(&twins[1]), false);
        assert_eq!(state.subagents[2].name, name);
        assert_eq!(state.subagents(false)[0]["task"], "Explore");
    }
}

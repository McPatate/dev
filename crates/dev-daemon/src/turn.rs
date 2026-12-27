use std::path::PathBuf;
use std::sync::Arc;

use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{ContentBlock, PromptRequest, PromptResponse, SessionId};
use agent_client_protocol::{Agent, UntypedMessage};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::changes::{self, Running};
use crate::conversation::{
    Conversation, ConversationState, Entry, MERGED, Merged, Plan, Steers, UNQUEUED, Waiting,
    with_client_id,
};
use crate::handover::{self, How};
use crate::plugins::Plugins;
use crate::registry::{self, AgentSpec, Steering};
use crate::root::Layout;
use crate::session::{self, Place, Setup};
use crate::snapshot::Repo;
use crate::state::{Daemon, Root};
use crate::wire::RpcError;

const DIFF_LIMIT: usize = 200_000;

const INSTRUCTIONS: &str = "The user edited the working tree since your last turn. Their edits \
are the instruction: new comments addressed to you are requests, sketches and pseudo-code are to \
be turned into real code, and compile errors mark holes to fill in. Keep what they wrote where it \
is already right. Remove instruction comments once you have acted on them. Do not commit.";

#[derive(Deserialize)]
pub struct SendParams {
    note: Option<String>,
    diagnostics: Option<String>,
    agent: Option<String>,
    #[serde(default)]
    raw: bool,
    /// While a turn runs: the prompt goes into it, when the agent takes one
    /// there, in place of waiting for its end.
    #[serde(default)]
    steer: bool,
    /// The editor's name for this send, echoed on the updates about it.
    client_id: Option<String>,
    /// The message of another session this turn runs, which none sends on the wire.
    #[serde(skip)]
    message: Option<Incoming>,
}

/// A message of another session, run as a raw prompt that says whom it is from.
pub struct Incoming {
    /// Its id among the messages to its session.
    pub id: u64,
    /// The sender's name and id.
    pub from: String,
    pub from_id: String,
    /// The sender's workspace, when it is another.
    pub workspace: Option<String>,
    pub text: String,
    /// See [`ConversationState::hops`].
    pub hops: u32,
}

impl Incoming {
    /// The fields of the updates about it that tell whom it is from.
    pub fn fields(&self, update: &mut Value) {
        update["from"] = self.from.as_str().into();
        update["from_id"] = self.from_id.as_str().into();
        if let Some(workspace) = &self.workspace {
            update["from_workspace"] = workspace.as_str().into();
        }
        update["message"] = self.id.into();
    }

    /// The prompt its agent gets.
    fn prompt(&self) -> String {
        let from = match &self.workspace {
            Some(workspace) => format!(
                "{} in {workspace} (a session of another workspace)",
                self.from
            ),
            None => format!("{} (another session of this workspace)", self.from),
        };
        format!("message from {from}:\n\n{}", self.text)
    }
}

struct Prepared {
    agent: String,
    cx: ConnectionTo<Agent>,
    session_id: SessionId,
    generation: u64,
    prompt: Vec<ContentBlock>,
    started: Value,
    /// The `seq` the handover ahead of the prompt starts after, and its note.
    handover: Option<(u64, Value)>,
    /// The conversation of the session it was forked from goes ahead of the prompt.
    seeded: bool,
    /// The snapshot of each tree the prompt was built from, for the change sets.
    snapshots: Vec<(PathBuf, String)>,
    /// The trees the prompt tells the agent of, which it knows once the turn ends.
    told: Option<Vec<PathBuf>>,
}

/// The git trees of `layout` that open, each with its repository, but the
/// own worktrees of other sessions than `session`.
async fn open_trees(
    layout: &Layout,
    session: &str,
) -> (Vec<(PathBuf, Repo)>, Option<anyhow::Error>) {
    let mut repos = Vec::new();
    let mut failed = None;
    for tree in layout
        .trees
        .iter()
        .filter(|tree| layout.records(tree, session))
    {
        match Repo::open(tree).await {
            Ok(repo) => repos.push((tree.clone(), repo)),
            Err(error) => {
                failed.get_or_insert(error);
            }
        }
    }
    (repos, failed)
}

/// Runs one `dev/send` turn in `root`, a session of `context`, and
/// returns `{stop_reason}` once the agent's turn ends. While another turn runs
/// in the session, the send waits in its queue first, unless it is a raw prompt
/// sent with `steer` that the agent takes into that turn: it then returns
/// `{steered: true}` at once.
///
/// The connection that sends is subscribed to the session, without a replay,
/// for as long as it stays open: an editor sends from any buffer without
/// having subscribed, and needs the send's `queued` update (its id, to
/// unqueue it), the turn's updates and its permission requests, which go to
/// subscribers alone. A client sending to a session it does not show gets
/// that session's `dev/update`s and `dev/permission`s from then on (each
/// names its `session`), and keeps its agent from being stopped while idle.
pub async fn send(
    daemon: &Arc<Daemon>,
    context: &Arc<Root>,
    root: &Arc<Conversation>,
    params: SendParams,
) -> Result<Value, RpcError> {
    let note = params.note.clone().filter(|note| !note.trim().is_empty());
    agent(daemon, &root.state(), params.agent.as_deref())?;
    if params.raw && note.is_none() {
        return Err(RpcError::new("raw mode needs a note"));
    }
    let layout = root.layout();
    let (repos, failed) = open_trees(&layout, &root.id()).await;
    if !params.raw && repos.is_empty() {
        let error = match failed {
            Some(error) => format!("{error:#}"),
            None => format!("{} has no git tree yet", root.path.display()),
        };
        return Err(RpcError::new(error));
    }

    let gate = root.gate.lock().await;
    // A slash command waits for its own turn: steered, it would cut the running one.
    if params.raw
        && params.steer
        && let Some(note) = &note
        && !is_command(note)
        && let Some((cx, session_id, how)) = root.steerable()
    {
        let update = with_client_id(
            json!({ "kind": "steered", "note": note }),
            params.client_id.as_deref(),
        );
        let blocks = crate::images::blocks(daemon, root, note.clone(), note).await?;
        if steer(root, &cx, session_id, how, blocks, vec![update], None).await {
            return Ok(json!({ "steered": true }));
        }
    }
    let client_id = params.client_id.clone();
    // The user's prompts that wait go as one; a slash command is a turn of its own.
    let merges = note
        .clone()
        .filter(|note| params.raw && params.message.is_none() && !is_command(note));
    let (epoch, entry) = root.enter(client_id.clone(), merges, |id| {
        let mut queued = json!({
            "kind": "queued",
            "id": id,
            "mode": if params.raw { "raw" } else { "sketch" },
        });
        if let Some(note) = &note {
            queued["note"] = note.as_str().into();
        }
        with_client_id(queued, client_id.as_deref())
    });
    drop(gate);
    let result = run(daemon, context, root, params, note, &repos, epoch, entry).await;
    crate::compaction::after_turn(daemon, context, root).await;
    result
}

/// Has the agent of `root`, a session of `context`, compact its context in
/// a turn of its own, unless one runs; `why` goes before it as a `note`.
pub async fn compact(
    daemon: &Arc<Daemon>,
    context: &Arc<Root>,
    root: &Arc<Conversation>,
    why: String,
) {
    const COMPACT: &str = "/compact";
    let gate = root.gate.lock().await;
    if root.state().busy() {
        return;
    }
    let (epoch, entry) = root.enter_announced(
        None,
        None,
        |_| Some(json!({ "kind": "note", "text": why })),
        |id| json!({ "kind": "queued", "id": id, "mode": "raw", "note": COMPACT }),
    );
    drop(gate);
    let (daemon, context, root) = (daemon.clone(), context.clone(), root.clone());
    tokio::spawn(async move {
        let note = Some(COMPACT.to_owned());
        let params = SendParams {
            note: note.clone(),
            diagnostics: None,
            agent: None,
            raw: true,
            steer: false,
            client_id: None,
            message: None,
        };
        if let Err(error) = run(&daemon, &context, &root, params, note, &[], epoch, entry).await {
            tracing::warn!("the compaction did not run: {}", error.message);
        }
    });
}

/// Runs `message` in `root`, a session of `context`, as [`send`] runs a raw
/// prompt: steered into the running turn when `steer` and the agent takes it
/// (that turn's hops then count the message's), else waiting behind it with
/// the sends queued before it. Pushes `received`, the update telling it
/// arrived, if any, with its `delivery` (`steered`, `started` or `queued`),
/// just before; answers that delivery at once, a turn running on in the
/// background.
pub async fn deliver(
    daemon: &Arc<Daemon>,
    context: &Arc<Root>,
    root: &Arc<Conversation>,
    message: Incoming,
    received: Option<Value>,
    steering: bool,
) -> &'static str {
    let gate = root.gate.lock().await;
    if steering && let Some((cx, session_id, how)) = root.steerable() {
        let mut updates = Vec::new();
        if let Some(received) = &received {
            let mut received = received.clone();
            received["delivery"] = "steered".into();
            updates.push(received);
        }
        let mut steered = json!({ "kind": "steered", "note": message.text });
        message.fields(&mut steered);
        updates.push(steered);
        let prompt = message.prompt();
        if steer(
            root,
            &cx,
            session_id,
            how,
            vec![ContentBlock::from(prompt)],
            updates,
            Some(message.hops),
        )
        .await
        {
            return "steered";
        }
    }
    let mut delivery = "started";
    let mut queued = json!({ "kind": "queued", "mode": "raw", "note": message.text });
    message.fields(&mut queued);
    let (epoch, entry) = root.enter_announced(
        None,
        None,
        |busy| {
            if busy {
                delivery = "queued";
            }
            received.map(|mut received| {
                received["delivery"] = delivery.into();
                received
            })
        },
        |id| {
            queued["id"] = id.into();
            queued
        },
    );
    drop(gate);
    let (daemon, context, root) = (daemon.clone(), context.clone(), root.clone());
    tokio::spawn(async move {
        let started = matches!(entry, Entry::Started(_));
        let layout = root.layout();
        let (repos, _) = open_trees(&layout, &root.id()).await;
        let note = Some(message.text.clone());
        let params = SendParams {
            note: note.clone(),
            diagnostics: None,
            agent: None,
            raw: true,
            steer: false,
            client_id: None,
            message: Some(message),
        };
        let ran = run(&daemon, &context, &root, params, note, &repos, epoch, entry).await;
        crate::compaction::after_turn(&daemon, &context, &root).await;
        // A queued one that does not run says so with its `unqueued` update.
        if let Err(error) = ran
            && started
        {
            let text = format!("the message did not run: {}", error.message);
            root.push(json!({ "kind": "error", "message": text }));
        }
    });
    delivery
}

/// Whether the prompt `note` runs a slash command of the agent's.
fn is_command(note: &str) -> bool {
    note.trim_start().starts_with('/')
}

/// The rest of [`send`], once the send entered the session's queue.
#[expect(clippy::too_many_arguments)]
async fn run(
    daemon: &Daemon,
    context: &Arc<Root>,
    root: &Arc<Conversation>,
    params: SendParams,
    note: Option<String>,
    repos: &[(PathBuf, Repo)],
    epoch: u64,
    entry: Entry,
) -> Result<Value, RpcError> {
    let client_id = params.client_id.clone();
    let hops = params.message.as_ref().map_or(0, |message| message.hops);
    let command = params.raw && note.as_deref().is_some_and(is_command);
    let (held, queue_id) = match entry {
        Entry::Started(turn) => (turn, None),
        Entry::Queued { id, start } => {
            let started = start
                .await
                .unwrap_or_else(|_| Err(RpcError::new("the session was reset")));
            match started {
                Ok(turn) => (turn, Some(id)),
                Err(error) if error.message == MERGED => return Ok(json!({ "merged": true })),
                Err(error) => return Err(error),
            }
        }
    };
    // The prompts that waited right behind this one go with it.
    let merged = root.take_merged();
    let note = note.map(|note| {
        let notes = merged.iter().map(|merged| merged.note.as_str());
        let all: Vec<&str> = std::iter::once(note.as_str()).chain(notes).collect();
        all.join("\n\n")
    });

    let prepared = match prepare(daemon, root, params, note, repos, epoch, queue_id, &merged).await
    {
        Ok(prepared) => prepared,
        Err(error) => {
            let waited = queue_id.map(|id| (id, client_id.as_deref()));
            let along = merged.iter().map(|m| (m.id, m.client_id.as_deref()));
            for (id, client_id) in waited.into_iter().chain(along) {
                let unqueued = json!({ "kind": "unqueued", "id": id, "error": error.message });
                root.push(with_client_id(unqueued, client_id));
            }
            return Err(error);
        }
    };
    let Prepared {
        agent,
        cx,
        session_id,
        generation,
        prompt,
        started,
        handover,
        seeded,
        snapshots,
        told,
    } = prepared;
    let (turn, session) = {
        let mut state = root.state();
        state.hops = hops;
        state.command = command;
        let main = state.name == dev_socket::MAIN_SESSION;
        (state.saved.turns + 1, (!main).then(|| state.name.clone()))
    };
    if !repos.is_empty() {
        for (tree, repo) in repos {
            let others = context.running_for(tree);
            let snapshot = snapshots
                .iter()
                .find(|(path, _)| path == tree)
                .map(|(_, snapshot)| snapshot.clone());
            changes::turn_started(tree, repo, snapshot, &others).await;
        }
        root.state().running = Some(Running {
            agent,
            turn,
            session,
        });
    }
    let mut started = started;
    started["turn"] = turn.into();
    if let Some((_, note)) = &handover {
        root.push(note.clone());
    }
    root.push(started);
    let (answer, answered) = oneshot::channel();
    {
        // Under the lock, so no steer reaches the agent before the prompt.
        let mut state = root.state();
        state.steers = Some(Steers {
            open: 1,
            ..Steers::default()
        });
        let root = root.clone();
        let sent = cx
            .prepare_request(PromptRequest::new(session_id, prompt))
            .on_receiving_result(move |result| async move {
                let mut state = root.state();
                if let Some(steers) = state.steers.as_mut() {
                    steers.open -= 1;
                    if let Ok(response) = &result {
                        steers.last = Some(response.clone());
                    }
                }
                if result.is_ok() {
                    state.take_steers(&root.path, None);
                }
                drop(state);
                let _ = answer.send(result);
                Ok(())
            });
        if let Err(error) = sent {
            tracing::warn!("cannot send the prompt: {error}");
        }
    }
    let result = answered
        .await
        .unwrap_or_else(|_| Err(agent_client_protocol::Error::internal_error()));
    let result = steers_answered(root, result).await;

    let alive = {
        let state = root.state();
        state.epoch == epoch
            && state
                .session
                .as_ref()
                .is_some_and(|s| s.generation == generation)
    };
    let mut baselines = Vec::new();
    // A root forgotten meanwhile has nothing left to record in.
    if !repos.is_empty() && daemon.holds(context) {
        let ending = root.state().running.take();
        for (tree, repo) in repos {
            let running: Vec<Running> = match &ending {
                Some(ending) => std::iter::once(ending.clone())
                    .chain(context.running_for(tree))
                    .collect(),
                None => Vec::new(),
            };
            let ended = changes::turn_ended(&daemon.tree(tree), repo, &running).await;
            if let Some(snapshot) = ended
                && alive
            {
                if let Err(error) = repo.keep(&snapshot).await {
                    tracing::warn!("cannot keep baseline: {error:#}");
                }
                baselines.push((tree.clone(), snapshot));
            }
        }
    }
    if daemon.holds(context) {
        crate::workspaces::link::after_turn(daemon, &root.path).await;
    }
    let (ended, result) = match result {
        Ok(response) => {
            let stop_reason =
                serde_json::to_value(response.stop_reason).unwrap_or_else(|_| "unknown".into());
            let ended = json!({ "kind": "turn_ended", "stop_reason": stop_reason });
            (ended, Ok(json!({ "stop_reason": stop_reason })))
        }
        Err(error) => {
            let ended = json!({ "kind": "turn_ended", "stop_reason": "error" });
            (ended, Err(RpcError::new(format!("prompt failed: {error}"))))
        }
    };
    // The turn's count, its error and its end are seen at once.
    let mut state = root.state();
    if alive && state.epoch == epoch {
        for (tree, snapshot) in baselines {
            if tree == root.path {
                state.saved.baseline = Some(snapshot);
            } else {
                state.saved.baselines.insert(tree, snapshot);
            }
        }
        if told.is_some() && result.is_ok() {
            state.saved.told = told;
        }
        state.saved.turns += 1;
        if let Some((seq, _)) = handover
            && result.is_ok()
            && state.saved.handover == Some(seq)
        {
            state.saved.handover = None;
        }
        if seeded && result.is_ok() {
            state.saved.seed = None;
        }
        state.save();
        if let Err(error) = &result {
            let error = json!({ "kind": "error", "message": error.message });
            state.push(&root.path, error);
        }
    }
    held.end(&mut state, ended);
    result
}

/// The answer of the turn whose own prompt was answered `result`, once
/// the prompts steered into it are answered too: an error stays, else the
/// last successful answer to come, whichever prompt it was for (the one
/// that ended the turn). Steering closes then; the turn ends once, with that
/// stop reason.
async fn steers_answered(
    root: &Arc<Conversation>,
    result: Result<PromptResponse, agent_client_protocol::Error>,
) -> Result<PromptResponse, agent_client_protocol::Error> {
    loop {
        let answers = {
            let mut state = root.state();
            match state.steers.as_mut() {
                Some(steers) if !steers.answers.is_empty() => std::mem::take(&mut steers.answers),
                _ => {
                    let last = state.steers.take().and_then(|steers| steers.last);
                    return match (result, last) {
                        (Ok(_), Some(last)) => Ok(last),
                        (result, _) => result,
                    };
                }
            }
        };
        for answer in answers {
            let _ = answer.await;
        }
    }
}

/// Asks the agent to take `prompt` into its running turn, `how` it does;
/// true if it did, in which case `updates` are pushed before any output the
/// prompt causes, and the running turn's hops become at least `hops`.
async fn steer(
    root: &Arc<Conversation>,
    cx: &ConnectionTo<Agent>,
    session_id: SessionId,
    how: Steering,
    prompt: Vec<ContentBlock>,
    updates: Vec<Value>,
    hops: Option<u32>,
) -> bool {
    match how {
        Steering::Extension => steer_extension(root, cx, session_id, prompt, updates, hops).await,
        Steering::Prompt => steer_prompt(root, cx, session_id, prompt, updates, hops).await,
        Steering::None => false,
    }
}

/// [`Steering::Prompt`]: sends `prompt` as another `session/prompt`. The
/// agent refuses it at once (while a permission or question waits, say), or
/// takes it, answering the prompt it replaces at once; the steer's own answer
/// then ends the turn (see [`steers_answered`]). It counts as taken once
/// another prompt of the turn is answered while it is out, or once it is
/// answered itself.
async fn steer_prompt(
    root: &Arc<Conversation>,
    cx: &ConnectionTo<Agent>,
    session_id: SessionId,
    prompt: Vec<ContentBlock>,
    updates: Vec<Value>,
    hops: Option<u32>,
) -> bool {
    let (taken, verdict) = oneshot::channel();
    let (answer, answered) = oneshot::channel();
    {
        // Under the lock, as the turn's own prompt is sent.
        let mut state = root.state();
        let Some(steers) = state.steers.as_mut().filter(|steers| steers.open > 0) else {
            return false;
        };
        let id = steers.next;
        steers.next += 1;
        steers.open += 1;
        steers.waiting.push(Waiting {
            id,
            updates,
            hops,
            taken,
        });
        steers.answers.push(answered);
        let inner = root.clone();
        let sent = cx
            .prepare_request(PromptRequest::new(session_id, prompt))
            .on_receiving_result(move |result| async move {
                let root = inner;
                let mut state = root.state();
                if let Some(steers) = state.steers.as_mut() {
                    steers.open -= 1;
                    if let Ok(response) = &result {
                        steers.last = Some(response.clone());
                    }
                }
                match result {
                    Ok(_) => {
                        state.settle_steer(&root.path, id, true);
                        state.take_steers(&root.path, None);
                    }
                    Err(error) => {
                        tracing::info!("not steered: {error}");
                        state.settle_steer(&root.path, id, false);
                    }
                }
                drop(state);
                let _ = answer.send(());
                Ok(())
            });
        if let Err(error) = sent {
            tracing::warn!("cannot steer: {error}");
            if let Some(steers) = state.steers.as_mut() {
                steers.open -= 1;
            }
            state.settle_steer(&root.path, id, false);
        }
    }
    verdict.await.unwrap_or(false)
}

/// [`Steering::Extension`]: `_session/steering`.
async fn steer_extension(
    root: &Arc<Conversation>,
    cx: &ConnectionTo<Agent>,
    session_id: SessionId,
    prompt: Vec<ContentBlock>,
    updates: Vec<Value>,
    hops: Option<u32>,
) -> bool {
    let request = UntypedMessage::new(
        "_session/steering",
        json!({
            "sessionId": session_id,
            "prompt": prompt,
            "_meta": { "steering": { "idleBehavior": "promptRequired" } },
        }),
    );
    let Ok(request) = request else {
        return false;
    };
    let (injected, receiver) = oneshot::channel();
    let root = root.clone();
    let sent = cx
        .prepare_request(request)
        .on_receiving_result(move |result| async move {
            let steered = match result {
                Ok(response) => response["outcome"] == "injected",
                Err(error) => {
                    tracing::warn!("steering failed: {error}");
                    false
                }
            };
            if steered {
                if let Some(hops) = hops {
                    let mut state = root.state();
                    state.hops = state.hops.max(hops);
                }
                for update in updates {
                    root.push(update);
                }
            }
            let _ = injected.send(steered);
            Ok(())
        });
    sent.is_ok() && receiver.await.unwrap_or(false)
}

/// The agent of the stored conversation of `state` when it cannot go on: none
/// runs and the agent is no longer known or installed.
fn unavailable(daemon: &Daemon, state: &ConversationState) -> Option<String> {
    if state.session.is_some() {
        return None;
    }
    let id = state.saved.agent.as_deref()?;
    match daemon.registry.get(id) {
        Some(spec) if registry::is_available(&spec.command[0]) => None,
        _ => Some(id.to_owned()),
    }
}

/// The agent a send runs with: the requested one, else the session's, else the
/// default. A stored conversation with an agent that is [`unavailable`] counts
/// as none, and so does asking for that agent.
fn agent<'a>(
    daemon: &'a Daemon,
    state: &ConversationState,
    wanted: Option<&str>,
) -> Result<&'a AgentSpec, RpcError> {
    let gone = unavailable(daemon, state);
    let wanted = wanted.filter(|wanted| gone.as_deref() != Some(*wanted));
    let current = if gone.is_some() { None } else { state.agent() };
    let id = match (wanted, current) {
        (Some(wanted), Some(current)) if wanted != current => {
            return Err(RpcError::new(format!(
                "the conversation here is with {current}: switch it to {wanted} first (dev/switch)"
            )));
        }
        (Some(wanted), _) => wanted,
        (None, Some(current)) => current,
        (None, None) => daemon
            .registry
            .default_id()
            .ok_or_else(|| RpcError::new("no agent available on the daemon's PATH"))?,
    };
    daemon
        .registry
        .get(id)
        .ok_or_else(|| RpcError::new(format!("unknown agent {id}")))
}

/// Builds the prompt against the working tree as it is now and makes sure a
/// session is up; fails if the conversation was reset since `epoch`.
#[expect(clippy::too_many_arguments)]
async fn prepare(
    daemon: &Daemon,
    root: &Arc<Conversation>,
    params: SendParams,
    note: Option<String>,
    repos: &[(PathBuf, Repo)],
    epoch: u64,
    queue_id: Option<u64>,
    merged: &[Merged],
) -> Result<Prepared, RpcError> {
    let spec = {
        let mut state = root.state();
        if state.epoch != epoch {
            return Err(RpcError::new("the session was reset"));
        }
        let spec = agent(daemon, &state, params.agent.as_deref())?;
        if let Some(gone) = unavailable(daemon, &state) {
            let name = daemon
                .registry
                .get(&gone)
                .map_or(gone.as_str(), |s| s.name.as_str());
            let text = format!(
                "{name} is no longer available: a new conversation starts with {}",
                spec.name
            );
            tracing::warn!(root = %root.path.display(), session = state.name, "{text}");
            // Its session id means nothing to another agent.
            state.saved.agent = None;
            state.saved.session_id = None;
            state.saved.baseline = None;
            state.save();
            state.push(&root.path, json!({ "kind": "note", "text": text }));
        }
        spec
    };
    let diagnostics = params.diagnostics.filter(|d| !d.trim().is_empty());
    let (prompt, mut started, snapshots) = match note {
        Some(note) if params.raw => {
            let mut started = json!({ "kind": "turn_started", "mode": "raw", "note": note });
            let prompt = match &params.message {
                Some(message) => {
                    message.fields(&mut started);
                    message.prompt()
                }
                None => note,
            };
            (prompt, started, Vec::new())
        }
        note => {
            // Each tree's diff says which tree it is, unless the root is the only one.
            let labelled = repos.len() > 1 || repos.iter().any(|(tree, _)| *tree != root.path);
            let mut diffs = String::new();
            let mut stats = String::new();
            let mut snapshots = Vec::new();
            for (tree, repo) in repos {
                let baseline = {
                    let state = root.state();
                    if *tree == root.path {
                        state.saved.baseline.clone()
                    } else {
                        state.saved.baselines.get(tree).cloned()
                    }
                };
                let baseline = match baseline {
                    Some(baseline) => baseline,
                    None => repo.head_tree().await?,
                };
                let current = repo.snapshot().await?;
                let diff = repo.diff(&baseline, &current).await?;
                if !diff.is_empty() {
                    let stat = repo.diff_stat(&baseline, &current).await?;
                    if labelled {
                        diffs.push_str(&format!("# in {}\n", tree.display()));
                        stats.push_str(&format!("{}:\n", tree.display()));
                    }
                    diffs.push_str(&diff);
                    stats.push_str(&stat);
                }
                snapshots.push((tree.clone(), current));
            }
            if diffs.is_empty() && note.is_none() {
                return Err(RpcError::new(
                    "nothing to send: no edits since the agent's last turn",
                ));
            }
            let mut started = json!({ "kind": "turn_started", "mode": "sketch" });
            if let Some(note) = &note {
                started["note"] = note.as_str().into();
            }
            if !diffs.is_empty() {
                started["diff_stat"] = stats.into();
            }
            (
                sketch_prompt(&diffs, diagnostics.as_deref(), note.as_deref()),
                started,
                snapshots,
            )
        }
    };
    if let Some(id) = queue_id {
        started["queue_id"] = id.into();
    }
    if !merged.is_empty() {
        let along = |merged: &Merged| {
            with_client_id(
                json!({ "queue_id": merged.id }),
                merged.client_id.as_deref(),
            )
        };
        started["merged"] = merged.iter().map(along).collect::<Vec<_>>().into();
    }
    started["agent"] = spec.id.as_str().into();
    let started = with_client_id(started, params.client_id.as_deref());
    let live = start(&daemon.plugins, root, spec, epoch, None).await?;
    let (prompt, handover) = hand_over(daemon, root, spec, prompt).await?;
    let (prompt, seeded) = seed(root, prompt);
    let (prompt, told) = tell(daemon, root, prompt);
    let prompt = if params.raw && params.message.is_none() {
        crate::images::blocks(
            daemon,
            root,
            prompt,
            started["note"].as_str().unwrap_or_default(),
        )
        .await?
    } else {
        vec![ContentBlock::from(prompt)]
    };
    Ok(Prepared {
        agent: spec.id.clone(),
        cx: live.cx,
        session_id: live.session_id,
        generation: live.generation,
        prompt,
        started,
        handover,
        seeded,
        snapshots,
        told,
    })
}

/// Instruction files a harness reads in its cwd, which it does not for the
/// other directories of its workspace.
const INSTRUCTIONS_FILES: [&str; 4] = [
    "AGENTS.md",
    "CLAUDE.md",
    "GEMINI.md",
    ".github/copilot-instructions.md",
];

/// `prompt` with what the agent was not told yet of its workspace ahead of it,
/// unless it is a slash command or the workspace is its one directory; and the
/// trees it then tells.
fn tell(
    daemon: &Daemon,
    conversation: &Conversation,
    prompt: String,
) -> (String, Option<Vec<PathBuf>>) {
    let layout = conversation.layout();
    if !layout.told() || prompt.trim_start().starts_with('/') {
        return (prompt, None);
    }
    let (cwd, id, isolated) = {
        let state = conversation.state();
        if state.saved.told.as_ref() == Some(&layout.trees) {
            return (prompt, None);
        }
        let cwd = state
            .saved
            .cwd
            .clone()
            .unwrap_or_else(|| conversation.path.clone());
        (cwd, state.id.clone(), state.saved.isolated.clone())
    };
    let named = daemon.workspaces.by_home(&layout.home);
    let mut note = format!(
        "<workspace>\nYou work in the workspace {}, whose home is {}; you run in {}. Its git trees:\n",
        layout.name.as_deref().unwrap_or("(unnamed)"),
        layout.home.display(),
        cwd.display()
    );
    if layout.trees.is_empty() {
        note.push_str("- none yet\n");
    }
    for tree in &layout.trees {
        note.push_str(&format!("- {}", tree.display()));
        let meta = named.as_ref().and_then(|w| w.tree(tree));
        if let Some(repo) = meta.and_then(|meta| meta.repo.clone()) {
            note.push_str(&format!(" ({repo})"));
        }
        let held: Vec<String> = meta
            .into_iter()
            .flat_map(|meta| meta.stack.iter())
            .map(|link| match link.pr {
                Some(number) => format!("{} (PR #{number})", link.branch),
                None => link.branch.clone(),
            })
            .collect();
        if !held.is_empty() {
            note.push_str(&format!("; holds {}", held.join(", ")));
        }
        let files: Vec<String> = INSTRUCTIONS_FILES
            .iter()
            .map(|file| tree.join(file))
            .filter(|file| file.is_file())
            .map(|file| file.display().to_string())
            .collect();
        if !files.is_empty() && *tree != cwd {
            note.push_str(&format!("; its instructions: {}", files.join(", ")));
        }
        match layout.owner(tree) {
            Some(owner) if owner == id => note.push_str("; your own worktree"),
            Some(_) => note.push_str("; another session's own worktree: leave it to that session"),
            None => {}
        }
        note.push('\n');
    }
    if let Some(isolated) = &isolated {
        note.push_str(&format!(
            "You work on the branch {} of your own worktree, made from {} of {}: the other sessions do not see your edits there until the user lands your commits into it or opens a PR of your branch.\n",
            isolated.branch,
            isolated.from.branch.as_deref().unwrap_or("a detached HEAD"),
            isolated.from.tree.display()
        ));
    }
    note.push_str(&format!(
        "Before working in a tree, read its instructions. The trees of one repository share its branches, and the user sees each tree's in their review: make no local branch that is not work of yours for a tree (to read a pull request that has no tree, fetch its head and use FETCH_HEAD). A repository you clone for this work goes in {}.\n</workspace>",
        layout.home.display()
    ));
    (format!("{note}\n\n{prompt}"), Some(layout.trees))
}

/// Where the agent of `conversation` is to run: its own worktree for an
/// isolated session, else where its native session was made while that
/// directory is still the workspace's (and no other session's own), else
/// where the workspace's agents start now.
fn wanted_cwd(conversation: &Conversation, state: &ConversationState, layout: &Layout) -> PathBuf {
    if let Some(isolated) = &state.saved.isolated
        && isolated.tree.is_dir()
        && layout.trees.contains(&isolated.tree)
    {
        return isolated.tree.clone();
    }
    let before = state.saved.cwd.clone().or_else(|| {
        state
            .saved
            .session_id
            .as_ref()
            .map(|_| conversation.path.clone())
    });
    let kept = |dir: &PathBuf| {
        dir.is_dir()
            && (*dir == layout.home || layout.trees.contains(dir))
            && layout.records(dir, &state.id)
    };
    match before {
        Some(before) if state.saved.session_id.is_some() && kept(&before) => before,
        _ => layout.cwd.clone(),
    }
}

/// Where the agent of `conversation` runs (see [`wanted_cwd`]), and whether
/// its native session moves there from another directory: it is then resumed
/// there if the agent can, else the conversation is handed over to a new one
/// (see [`start`]).
fn place(conversation: &Conversation, state: &mut ConversationState) -> (Place, bool) {
    let layout = conversation.layout();
    let cwd = wanted_cwd(conversation, state, &layout);
    let before = state
        .saved
        .cwd
        .clone()
        .unwrap_or_else(|| conversation.path.clone());
    let moved = state.saved.session_id.is_some() && before != cwd;
    if moved {
        // The other agents' native sessions were made in the old directory.
        state.saved.sessions.clear();
        state.saved.previous = None;
        state.saved.told = None;
        let text = format!(
            "the agent runs in {} from now on, no longer in {}: its session is resumed there if it can be, else the conversation is handed over with the next prompt",
            cwd.display(),
            before.display()
        );
        state.push(&conversation.path, json!({ "kind": "note", "text": text }));
    }
    let stored = (cwd != conversation.path).then(|| cwd.clone());
    if state.saved.cwd != stored {
        state.saved.cwd = stored;
        state.save();
    }
    let place = Place {
        additional: layout.additional(&cwd),
        mcp: crate::mcp::servers(&layout.home, &state.id),
        cwd,
    };
    (place, moved)
}

/// `prompt` with the conversation of the session it was forked from ahead of
/// it, if it is the first and not a slash command; and whether it has it.
fn seed(conversation: &Conversation, prompt: String) -> (String, bool) {
    if prompt.trim_start().starts_with('/') {
        return (prompt, false);
    }
    match &conversation.state().saved.seed {
        Some(seed) => (format!("{seed}\n\n{prompt}"), true),
        None => (prompt, false),
    }
}

/// The display name of agent `id`.
pub fn name(daemon: &Daemon, id: &str) -> String {
    daemon
        .registry
        .get(id)
        .map_or_else(|| id.to_owned(), |spec| spec.name.clone())
}

/// `prompt` with what `spec`'s agent has not seen of the conversation ahead of
/// it, and the `seq` that starts after with the note telling how it went. A
/// slash command goes alone: the handover waits for the next prompt. Over the
/// budget without a stored summary, the previous agent compacts its session
/// first, while the prompt waits; `dev/cancel` then gives the prompt back.
async fn hand_over(
    daemon: &Daemon,
    root: &Arc<Conversation>,
    spec: &AgentSpec,
    prompt: String,
) -> Result<(String, Option<(u64, Value)>), RpcError> {
    let budget = handover::budget();
    let (seq, rendered, plan) = {
        let mut state = root.state();
        let Some(seq) = state.saved.handover else {
            return Ok((prompt, None));
        };
        if prompt.trim_start().starts_with('/') {
            return Ok((prompt, None));
        }
        let Some(rendered) = state.render(seq, |id| name(daemon, id)) else {
            state.saved.handover = None;
            state.save();
            return Ok((prompt, None));
        };
        let plan = state.plan(&rendered, &spec.id, |id| name(daemon, id));
        (seq, rendered, plan)
    };
    let mut failure = None;
    let handover = match plan {
        Plan::Ready(handover) => handover,
        Plan::Compact {
            agent,
            session_id,
            seen,
        } => {
            let by = name(daemon, &agent);
            root.push(json!({
                "kind": "note",
                "text": format!(
                    "{by} summarises the conversation for {}; the prompt waits",
                    spec.name
                ),
                "handover": { "agent": spec.id, "how": "summary_by_compaction", "by": agent },
            }));
            let cancelled = root.cancel_handover.notified();
            tokio::select! {
                summary = summarize(daemon, root, &agent, session_id) => match summary {
                    Ok(summary) => rendered.with_summary(
                        &summary,
                        &by,
                        seen,
                        budget,
                        How::SummaryByCompaction,
                    ),
                    Err(error) => {
                        tracing::warn!(root = %root.path.display(), "{error}");
                        failure = Some(format!("{by} could not summarise it ({error})"));
                        rendered.bounded(budget)
                    }
                },
                () = cancelled => {
                    root.push(json!({
                        "kind": "note",
                        "text": "the summary was cancelled: the prompt is given back",
                    }));
                    return Err(RpcError::new(UNQUEUED));
                }
            }
        }
    };
    let mut text = format!(
        "handed over ~{} tokens of the conversation to {}",
        handover.tokens(),
        spec.name
    );
    match handover.how {
        How::SummaryStored => {
            text.push_str(": a stored compaction summary stands for the earlier part");
        }
        How::SummaryByCompaction => {
            text.push_str(": a summary by the previous agent stands for the earlier part");
        }
        How::Cut => text.push_str(": earlier parts were left out"),
        How::AsIs => {}
    }
    if let Some(failure) = &failure {
        text.push_str(&format!(" ({failure})"));
    }
    let mut estimate = handover.estimate();
    estimate["agent"] = spec.id.as_str().into();
    if let Some(failure) = failure {
        estimate["error"] = failure.into();
    }
    let note = json!({ "kind": "note", "text": text, "handover": estimate });
    Ok((handover.prefix(&prompt), Some((seq, note))))
}

/// Has `agent` compact its native session `session_id`, run apart from the
/// conversation's, and returns the summary it made.
async fn summarize(
    daemon: &Daemon,
    root: &Arc<Conversation>,
    agent: &str,
    session_id: String,
) -> Result<String, String> {
    let spec = daemon
        .registry
        .get(agent)
        .filter(|spec| registry::is_available(&spec.command[0]))
        .ok_or_else(|| format!("{agent} is not installed"))?;
    let (side, mut updates) = mpsc::unbounded_channel();
    let restore = Setup::Restore(SessionId::new(session_id));
    let generation = session::next_generation();
    let place = {
        let state = root.state();
        let cwd = state.saved.cwd.clone().unwrap_or_else(|| root.path.clone());
        Place {
            additional: root.layout().additional(&cwd),
            mcp: Vec::new(),
            cwd,
        }
    };
    let (session, ready) = session::spawn(root, spec, generation, restore, Some(side), place)
        .map_err(|error| format!("{error:#}"))?;
    let started = ready
        .await
        .unwrap_or_else(|_| Err("agent stopped while starting".into()))?;
    if let Some(lost) = started.lost {
        return Err(lost);
    }
    let compact = PromptRequest::new(started.session_id, vec![ContentBlock::from("/compact")]);
    let response = started.cx.send_request(compact).block_task().await;
    let mut summary = String::new();
    let mut error = response.err().map(|error| error.to_string());
    // Updates sent before the response may still be on their way.
    while let Ok(Some(update)) =
        tokio::time::timeout(std::time::Duration::from_millis(200), updates.recv()).await
    {
        match update["kind"].as_str() {
            Some("compaction_summary") => {
                summary.push_str(update["text"].as_str().unwrap_or_default());
            }
            Some("compaction") => {
                if let Some(whole) = update["summary"].as_str().filter(|s| !s.is_empty()) {
                    whole.clone_into(&mut summary);
                }
                if matches!(update["status"].as_str(), Some("failed" | "cancelled")) {
                    let reason = update["error"].as_str().unwrap_or("it failed");
                    error.get_or_insert_with(|| reason.to_owned());
                }
            }
            _ => {}
        }
    }
    drop(session);
    match error {
        Some(error) => Err(error),
        None if summary.trim().is_empty() => Err("its compaction gave no summary".into()),
        None => Ok(summary),
    }
}

/// The agent session of a conversation, up.
pub struct Live {
    pub cx: ConnectionTo<Agent>,
    pub session_id: SessionId,
    pub generation: u64,
    /// It was forked from the session asked for.
    pub forked: bool,
}

/// Starts `spec`'s agent for `root` unless one runs: as a fork of `fork`, a
/// native session of that agent, if given and the agent can, else continuing
/// the stored session; fails if the conversation was reset since `epoch`.
pub async fn start(
    plugins: &Arc<Plugins>,
    root: &Arc<Conversation>,
    spec: &AgentSpec,
    epoch: u64,
    fork: Option<SessionId>,
) -> Result<Live, RpcError> {
    let forking = fork.is_some();
    let ready = {
        let mut state = root.state();
        if let Some(session) = &state.session
            && let Some((cx, id)) = &session.conn
        {
            let layout = root.layout();
            let cwd = wanted_cwd(root, &state, &layout);
            let wanted = layout.additional(&cwd);
            let moved = session.cwd != cwd
                || session
                    .additional
                    .as_ref()
                    .is_some_and(|given| *given != wanted);
            let connected = plugins.connected_since(&session.agent, session.plugins);
            if !moved && connected.is_empty() {
                return Ok(Live {
                    cx: cx.clone(),
                    session_id: id.clone(),
                    generation: session.generation,
                    forked: false,
                });
            }
            if moved {
                // The workspace's directories changed: its session goes on with them.
                tracing::info!(root = %root.path.display(), session = state.name, "restarting the agent for the workspace's directories");
            }
            if !connected.is_empty() {
                // A harness loads its plugins when it starts.
                let text = format!(
                    "{} restarted to load {}",
                    session.name,
                    connected.join(", ")
                );
                tracing::info!(root = %root.path.display(), session = state.name, "{text}");
                state.push(&root.path, json!({ "kind": "note", "text": text }));
            }
            state.session = None;
        }
        let connects = plugins.connects();
        let generation = session::next_generation();
        let (place, moved) = place(root, &mut state);
        let setup = match fork {
            Some(id) => Setup::Fork(id),
            None => match state.saved.session_id.clone() {
                Some(id) => Setup::Restore(SessionId::new(id)),
                None => Setup::New,
            },
        };
        let (mut session, ready) = session::spawn(root, spec, generation, setup, None, place)?;
        session.plugins = connects;
        state.session = Some(session);
        plugins.agent_started(&spec.id, root);
        (ready, generation, moved)
    };
    let (ready, generation, moved) = ready;
    let started = ready
        .await
        .unwrap_or_else(|_| Err("agent stopped while starting".into()));
    let mut state = root.state();
    let current = state.epoch == epoch
        && state
            .session
            .as_ref()
            .is_some_and(|s| s.generation == generation);
    match started {
        Ok(started) if current => {
            let (cx, id) = (started.cx, started.session_id);
            if let Some(session) = state.session.as_mut() {
                session.conn = Some((cx.clone(), id.clone()));
                session.steering = started.steering;
                session.images = started.images;
                session.additional = started.additional;
            }
            let forked = forking && started.lost.is_none();
            if forking && let Some(reason) = &started.lost {
                tracing::info!(root = %root.path.display(), session = state.name, "not forked: {reason}");
            } else if moved && let Some(reason) = started.lost {
                tracing::info!(root = %root.path.display(), session = state.name, "not resumed where it moved: {reason}");
                state.saved.baseline = None;
                state.saved.baselines.clear();
                state.saved.handover = Some(0);
                let text = format!(
                    "{} could not resume its session in its new directory ({reason}): the conversation is handed over to a new one with the next prompt",
                    spec.name
                );
                state.push(&root.path, json!({ "kind": "note", "text": text }));
            } else if let Some(reason) = started.lost {
                tracing::warn!(root = %root.path.display(), session = state.name, "{reason}");
                state.saved.baseline = None;
                // Switched to, it gets the whole conversation instead.
                if state.saved.handover.is_some() {
                    state.saved.handover = Some(0);
                }
                state.push(
                    &root.path,
                    json!({ "kind": "error", "message": format!(
                        "the agent could not resume this conversation ({reason}): it starts \
                         a new one without memory of what is above"
                    ) }),
                );
            }
            if let Some(preferences) = state.saved.preferences.get_mut(&spec.id) {
                for (option, value) in started.refused {
                    if preferences.get(&option) == Some(&value) {
                        preferences.remove(&option);
                    }
                }
            }
            let options = started.config.or_else(|| spec.approvals.then(Vec::new));
            if let Some(options) = options
                && state.agent_config(&root.path, options)
            {
                root.changed();
            }
            state.saved.agent = Some(spec.id.clone());
            state.saved.session_id = Some(id.0.to_string());
            state.save();
            root.settle(&mut state);
            Ok(Live {
                cx,
                session_id: id,
                generation,
                forked,
            })
        }
        Ok(_) => Err(RpcError::new(
            "the session was reset while the agent was starting",
        )),
        Err(message) => {
            if current {
                state.session = None;
            }
            Err(RpcError::new(message))
        }
    }
}

fn sketch_prompt(diff: &str, diagnostics: Option<&str>, note: Option<&str>) -> String {
    let mut prompt = String::new();
    if diff.is_empty() {
        prompt.push_str(note.unwrap_or_default());
    } else {
        prompt.push_str(INSTRUCTIONS);
        prompt.push_str("\n\n<user_edits>\n");
        prompt.push_str(&truncate(diff));
        prompt.push_str("</user_edits>");
    }
    if let Some(diagnostics) = diagnostics {
        prompt.push_str(&format!(
            "\n\n<diagnostics>\n{}\n</diagnostics>",
            diagnostics.trim_end()
        ));
    }
    if !diff.is_empty()
        && let Some(note) = note
    {
        prompt.push_str(&format!("\n\n<note>\n{}\n</note>", note.trim_end()));
    }
    prompt
}

fn truncate(diff: &str) -> String {
    if diff.len() <= DIFF_LIMIT {
        return diff.to_owned();
    }
    let mut end = DIFF_LIMIT;
    while !diff.is_char_boundary(end) {
        end -= 1;
    }
    let cut = diff[..end].rfind('\n').map_or(end, |i| i + 1);
    format!(
        "{}[diff truncated: {} more bytes not shown]\n",
        &diff[..cut],
        diff.len() - cut
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_blocks() {
        let prompt = sketch_prompt("diff\n", Some("E1"), Some("hi"));
        assert!(prompt.starts_with(INSTRUCTIONS));
        assert!(prompt.contains("<user_edits>\ndiff\n</user_edits>"));
        assert!(prompt.contains("<diagnostics>\nE1\n</diagnostics>"));
        assert!(prompt.ends_with("<note>\nhi\n</note>"));
        assert_eq!(sketch_prompt("", None, Some("just this")), "just this");
    }

    #[test]
    fn truncates_on_line_boundary() {
        let diff = "x".repeat(100) + "\n";
        let big = diff.repeat(DIFF_LIMIT / 100 + 10);
        let out = truncate(&big);
        assert!(out.len() < DIFF_LIMIT + 100);
        assert!(out.ends_with("not shown]\n"));
    }
}

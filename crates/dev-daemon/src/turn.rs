use std::sync::Arc;

use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{ContentBlock, PromptRequest, SessionId};
use agent_client_protocol::{Agent, UntypedMessage};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::changes::{self, Running};
use crate::conversation::{Conversation, ConversationState, Entry, Plan, UNQUEUED, with_client_id};
use crate::handover::{self, How};
use crate::registry::{self, AgentSpec};
use crate::session::{self, Setup};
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
    /// The editor's name for this send, echoed on the updates about it.
    client_id: Option<String>,
}

struct Prepared {
    agent: String,
    cx: ConnectionTo<Agent>,
    session_id: SessionId,
    generation: u64,
    prompt: String,
    started: Value,
    /// The `seq` the handover ahead of the prompt starts after, and its note.
    handover: Option<(u64, Value)>,
    /// The conversation of the session it was forked from goes ahead of the prompt.
    seeded: bool,
    /// The work tree the prompt was built from, for the change sets.
    snapshot: Option<String>,
}

/// Runs one `dev/send` turn in `conversation`, a session of `context`, and
/// returns `{stop_reason}` once the agent's turn ends. While another turn runs
/// in the session, the send waits in its queue first, unless it is a raw prompt
/// the agent steers into that turn: it then returns `{steered: true}` at once.
pub async fn send(
    daemon: &Daemon,
    context: &Arc<Root>,
    root: &Arc<Conversation>,
    params: SendParams,
) -> Result<Value, RpcError> {
    let note = params.note.clone().filter(|note| !note.trim().is_empty());
    agent(daemon, &root.state(), params.agent.as_deref())?;
    if params.raw && note.is_none() {
        return Err(RpcError::new("raw mode needs a note"));
    }
    let repo = Repo::open(&root.path).await;
    if !params.raw
        && let Err(error) = &repo
    {
        return Err(RpcError::new(format!("{error:#}")));
    }

    let gate = root.gate.lock().await;
    // A slash command waits for its own turn: steered, it would cut the running one.
    if params.raw
        && let Some(note) = &note
        && !note.trim_start().starts_with('/')
        && let Some((cx, session_id)) = root.steerable()
        && steer(root, &cx, session_id, note, params.client_id.as_deref()).await
    {
        return Ok(json!({ "steered": true }));
    }
    let client_id = params.client_id.clone();
    let (epoch, entry) = root.enter(client_id.clone(), |id| {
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
    let (held, queue_id) = match entry {
        Entry::Started(turn) => (turn, None),
        Entry::Queued { id, start } => {
            let turn = start
                .await
                .unwrap_or_else(|_| Err(RpcError::new("the session was reset")))?;
            (turn, Some(id))
        }
    };

    let prepared = match prepare(daemon, root, params, note, &repo, epoch, queue_id).await {
        Ok(prepared) => prepared,
        Err(error) => {
            if let Some(id) = queue_id {
                let unqueued = json!({ "kind": "unqueued", "id": id, "error": error.message });
                root.push(with_client_id(unqueued, client_id.as_deref()));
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
        snapshot,
    } = prepared;
    let (turn, session) = {
        let state = root.state();
        let main = state.name == dev_socket::MAIN_SESSION;
        (state.saved.turns + 1, (!main).then(|| state.name.clone()))
    };
    if let Ok(repo) = &repo {
        let running = Running {
            agent,
            turn,
            session,
        };
        changes::turn_started(root, repo, running, snapshot).await;
    }
    let mut started = started;
    started["turn"] = turn.into();
    if let Some((_, note)) = &handover {
        root.push(note.clone());
    }
    root.push(started);
    let result = cx
        .send_request(PromptRequest::new(
            session_id,
            vec![ContentBlock::from(prompt)],
        ))
        .block_task()
        .await;

    let alive = {
        let state = root.state();
        state.epoch == epoch
            && state
                .session
                .as_ref()
                .is_some_and(|s| s.generation == generation)
    };
    let mut baseline = None;
    // A root forgotten meanwhile has nothing left to record in.
    if let Ok(repo) = &repo
        && daemon.holds(context)
        && let Some(tree) = changes::turn_ended(context, root, repo).await
        && alive
    {
        if let Err(error) = repo.keep(&tree).await {
            tracing::warn!("cannot keep baseline: {error:#}");
        }
        baseline = Some(tree);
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
        if baseline.is_some() {
            state.saved.baseline = baseline;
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

/// Asks the agent to take `note` into its running turn; true if it did, in which
/// case the `steered` update is pushed before any output the note causes.
async fn steer(
    root: &Arc<Conversation>,
    cx: &ConnectionTo<Agent>,
    session_id: SessionId,
    note: &str,
    client_id: Option<&str>,
) -> bool {
    let request = UntypedMessage::new(
        "_session/steering",
        json!({
            "sessionId": session_id,
            "prompt": [ContentBlock::from(note.to_owned())],
            "_meta": { "steering": { "idleBehavior": "promptRequired" } },
        }),
    );
    let Ok(request) = request else {
        return false;
    };
    let (injected, receiver) = oneshot::channel();
    let root = root.clone();
    let update = with_client_id(json!({ "kind": "steered", "note": note }), client_id);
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
                root.push(update);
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
async fn prepare(
    daemon: &Daemon,
    root: &Arc<Conversation>,
    params: SendParams,
    note: Option<String>,
    repo: &anyhow::Result<Repo>,
    epoch: u64,
    queue_id: Option<u64>,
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
    let (prompt, mut started, snapshot) = match note {
        Some(note) if params.raw => {
            let started = json!({ "kind": "turn_started", "mode": "raw", "note": note });
            (note, started, None)
        }
        note => {
            let repo = repo.as_ref().map_err(|e| RpcError::new(format!("{e:#}")))?;
            let baseline = root.state().saved.baseline.clone();
            let baseline = match baseline {
                Some(tree) => tree,
                None => repo.head_tree().await?,
            };
            let current = repo.snapshot().await?;
            let diff = repo.diff(&baseline, &current).await?;
            if diff.is_empty() && note.is_none() {
                return Err(RpcError::new(
                    "nothing to send: no edits since the agent's last turn",
                ));
            }
            let mut started = json!({ "kind": "turn_started", "mode": "sketch" });
            if let Some(note) = &note {
                started["note"] = note.as_str().into();
            }
            if !diff.is_empty() {
                started["diff_stat"] = repo.diff_stat(&baseline, &current).await?.into();
            }
            (
                sketch_prompt(&diff, diagnostics.as_deref(), note.as_deref()),
                started,
                Some(current),
            )
        }
    };
    if let Some(id) = queue_id {
        started["queue_id"] = id.into();
    }
    started["agent"] = spec.id.as_str().into();
    let started = with_client_id(started, params.client_id.as_deref());
    let live = start(root, spec, epoch, None).await?;
    let (prompt, handover) = hand_over(daemon, root, spec, prompt).await?;
    let (prompt, seeded) = seed(root, prompt);
    Ok(Prepared {
        agent: spec.id.clone(),
        cx: live.cx,
        session_id: live.session_id,
        generation: live.generation,
        prompt,
        started,
        handover,
        seeded,
        snapshot,
    })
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
    let (session, ready) = session::spawn(root, spec, generation, restore, Some(side))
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
            return Ok(Live {
                cx: cx.clone(),
                session_id: id.clone(),
                generation: session.generation,
                forked: false,
            });
        }
        let generation = session::next_generation();
        let setup = match fork {
            Some(id) => Setup::Fork(id),
            None => match state.saved.session_id.clone() {
                Some(id) => Setup::Restore(SessionId::new(id)),
                None => Setup::New,
            },
        };
        let (session, ready) = session::spawn(root, spec, generation, setup, None)?;
        state.session = Some(session);
        (ready, generation)
    };
    let (ready, generation) = ready;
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
            }
            let forked = forking && started.lost.is_none();
            if forking && let Some(reason) = &started.lost {
                tracing::info!(root = %root.path.display(), session = state.name, "not forked: {reason}");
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

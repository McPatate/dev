use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{ContentBlock, PromptRequest, SessionId};
use agent_client_protocol::{Agent, UntypedMessage};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::oneshot;

use crate::changes::{self, Running};
use crate::registry::{self, AgentSpec};
use crate::session;
use crate::snapshot::Repo;
use crate::state::{Daemon, Entry, Root, RootState, with_client_id};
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
    /// The work tree the prompt was built from, for the change sets.
    snapshot: Option<String>,
}

/// Runs one `dev/send` turn and returns `{stop_reason}` once the agent's turn ends.
/// While another turn runs on the root, the send waits in the root's queue first,
/// unless it is a raw prompt the agent steers into that turn: it then returns
/// `{steered: true}` at once.
pub async fn send(
    daemon: &Daemon,
    root: &Arc<Root>,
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
        snapshot,
    } = prepared;
    let turn = root.state().saved.turns + 1;
    if let Ok(repo) = &repo {
        let running = Running { agent, turn };
        changes::turn_started(root, repo, running, snapshot).await;
    }
    let mut started = started;
    started["turn"] = turn.into();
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
        && daemon.holds(root)
        && let Some(tree) = changes::turn_ended(root, repo).await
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
    root: &Arc<Root>,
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
fn unavailable(daemon: &Daemon, state: &RootState) -> Option<String> {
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
    state: &RootState,
    wanted: Option<&str>,
) -> Result<&'a AgentSpec, RpcError> {
    let gone = unavailable(daemon, state);
    let wanted = wanted.filter(|wanted| gone.as_deref() != Some(*wanted));
    let current = if gone.is_some() { None } else { state.agent() };
    let id = match (wanted, current) {
        (Some(wanted), Some(current)) if wanted != current => {
            return Err(RpcError::new(format!(
                "this root has a session with {current}; reset it to switch to {wanted}"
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
/// session is up; fails if the root was reset since `epoch`.
async fn prepare(
    daemon: &Daemon,
    root: &Arc<Root>,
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
            tracing::warn!(root = %root.path.display(), "{text}");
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
    let started = with_client_id(started, params.client_id.as_deref());
    let (cx, session_id, generation) = ensure_session(root, spec, epoch).await?;
    Ok(Prepared {
        agent: spec.id.clone(),
        cx,
        session_id,
        generation,
        prompt,
        started,
        snapshot,
    })
}

async fn ensure_session(
    root: &Arc<Root>,
    spec: &AgentSpec,
    epoch: u64,
) -> Result<(ConnectionTo<Agent>, SessionId, u64), RpcError> {
    static GENERATION: AtomicU64 = AtomicU64::new(0);
    let ready = {
        let mut state = root.state();
        if let Some(session) = &state.session
            && let Some((cx, id)) = &session.conn
        {
            return Ok((cx.clone(), id.clone(), session.generation));
        }
        let generation = GENERATION.fetch_add(1, Ordering::Relaxed);
        let restore = state.saved.session_id.clone().map(SessionId::new);
        let (session, ready) = session::spawn(root, spec, generation, restore)?;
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
            if let Some(reason) = started.lost {
                tracing::warn!(root = %root.path.display(), "{reason}");
                state.saved.baseline = None;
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
            Ok((cx, id, generation))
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

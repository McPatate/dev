use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use agent_client_protocol::Agent;
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{ContentBlock, PromptRequest, SessionId};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::session;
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
}

/// Clears the root's busy flag when the turn ends, however it ends.
struct Busy<'a>(&'a Root);

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.state().busy = false;
    }
}

/// Runs one `dev/send` turn and returns `{stop_reason}` once the agent's turn ends.
pub async fn send(
    daemon: &Daemon,
    root: &Arc<Root>,
    params: SendParams,
) -> Result<Value, RpcError> {
    let (agent, epoch) = {
        let mut state = root.state();
        let agent = match (&params.agent, &state.session) {
            (Some(wanted), Some(session)) if *wanted != session.agent => {
                return Err(RpcError::new(format!(
                    "this root has a session with {}; reset it to switch to {wanted}",
                    session.agent
                )));
            }
            (Some(wanted), _) => wanted.clone(),
            (None, Some(session)) => session.agent.clone(),
            (None, None) => daemon
                .registry
                .default_id()
                .ok_or_else(|| RpcError::new("no agent available on the daemon's PATH"))?
                .to_owned(),
        };
        if state.busy {
            return Err(RpcError::new(
                "busy: the agent is already working on a turn",
            ));
        }
        state.busy = true;
        (agent, state.epoch)
    };
    let _busy = Busy(root);
    let spec = daemon
        .registry
        .get(&agent)
        .ok_or_else(|| RpcError::new(format!("unknown agent {agent}")))?;

    let note = params.note.filter(|note| !note.trim().is_empty());
    let diagnostics = params.diagnostics.filter(|d| !d.trim().is_empty());
    let repo = Repo::open(&root.path).await;
    let (prompt, started) = if params.raw {
        let note = note.ok_or_else(|| RpcError::new("raw mode needs a note"))?;
        let started = json!({ "kind": "turn_started", "mode": "raw", "note": note });
        (note, started)
    } else {
        let repo = repo.as_ref().map_err(|e| RpcError::new(format!("{e:#}")))?;
        let baseline = root.state().baseline.clone();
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
        )
    };

    let (cx, session_id, generation) = ensure_session(root, spec, epoch).await?;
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
    if alive && let Ok(repo) = &repo {
        match repo.snapshot().await {
            Ok(tree) => {
                if let Err(error) = repo.keep(&tree).await {
                    tracing::warn!("cannot keep baseline: {error:#}");
                }
                let mut state = root.state();
                if state.epoch == epoch {
                    state.baseline = Some(tree);
                }
            }
            Err(error) => tracing::warn!("cannot snapshot after turn: {error:#}"),
        }
    }
    if alive && let Some(session) = root.state().session.as_mut() {
        session.turns += 1;
    }

    match result {
        Ok(response) => {
            let stop_reason =
                serde_json::to_value(response.stop_reason).unwrap_or_else(|_| "unknown".into());
            root.push(json!({ "kind": "turn_ended", "stop_reason": stop_reason }));
            Ok(json!({ "stop_reason": stop_reason }))
        }
        Err(error) => {
            let message = format!("prompt failed: {error}");
            if alive {
                root.push(json!({ "kind": "error", "message": message }));
            }
            root.push(json!({ "kind": "turn_ended", "stop_reason": "error" }));
            Err(RpcError::new(message))
        }
    }
}

async fn ensure_session(
    root: &Arc<Root>,
    spec: &crate::registry::AgentSpec,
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
        let (session, ready) = session::spawn(root, spec, generation)?;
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
        Ok((cx, id)) if current => {
            if let Some(session) = state.session.as_mut() {
                session.conn = Some((cx.clone(), id.clone()));
            }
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

use std::collections::VecDeque;
use std::io;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema::{
    AgentCapabilities, ContentBlock, ContentChunk, InitializeRequest, LoadSessionRequest, Meta,
    NewSessionRequest, RequestPermissionRequest, ResumeSessionRequest, SessionId,
    SessionNotification, SessionUpdate, ToolCallLocation,
};
use agent_client_protocol::v1::{ConnectionTo, schema::Implementation};
use agent_client_protocol::{Agent, Client, Lines};
use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::oneshot;

use crate::registry::AgentSpec;
use crate::state::Root;

const STDERR_TAIL: usize = 20;

/// A live agent process for one root. Dropping it kills the agent's process group.
pub struct Session {
    pub agent: String,
    pub generation: u64,
    /// Set once `initialize` and the session setup succeeded.
    pub conn: Option<(ConnectionTo<Agent>, SessionId)>,
    /// The agent accepts `_session/steering` into a running turn.
    pub steering: bool,
    pid: Option<u32>,
    kill: Option<oneshot::Sender<()>>,
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(kill) = self.kill.take() {
            let _ = kill.send(());
        }
        if let Some(pid) = self.pid {
            kill_group(pid);
        }
    }
}

fn kill_group(pid: u32) {
    let _ = std::process::Command::new("kill")
        .args(["-s", "KILL", "--", &format!("-{pid}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// An agent whose ACP session is set up.
pub struct Started {
    pub cx: ConnectionTo<Agent>,
    pub session_id: SessionId,
    pub steering: bool,
    /// Why the session to restore could not be continued; this one is then new.
    pub lost: Option<String>,
}

pub type Ready = oneshot::Receiver<Result<Started, String>>;

/// Spawns `spec` in its own process group with cwd = root and drives the ACP
/// connection in the background. `Ready` resolves once the ACP session exists:
/// `restore` continued if the agent can, else a new one.
pub fn spawn(
    root: &Arc<Root>,
    spec: &AgentSpec,
    generation: u64,
    restore: Option<SessionId>,
) -> Result<(Session, Ready)> {
    let mut child = Command::new(&spec.command[0])
        .args(&spec.command[1..])
        .current_dir(&root.path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("failed to start {}", spec.command.join(" ")))?;
    let pid = child.id();
    let stdin = child.stdin.take().context("agent stdin")?;
    let stdout = child.stdout.take().context("agent stdout")?;
    let stderr = child.stderr.take().context("agent stderr")?;

    let tail = Arc::new(Mutex::new(VecDeque::new()));
    tokio::spawn(log_stderr(spec.id.clone(), stderr, tail.clone()));

    let outgoing = futures::sink::unfold(stdin, async |mut stdin, line: String| {
        stdin.write_all(line.as_bytes()).await?;
        stdin.write_all(b"\n").await?;
        stdin.flush().await?;
        Ok::<_, io::Error>(stdin)
    });
    let incoming =
        futures::stream::unfold(
            BufReader::new(stdout).lines(),
            async |mut lines| match lines.next_line().await {
                Ok(Some(line)) => Some((Ok(line), lines)),
                Ok(None) => None,
                Err(error) => Some((Err(error), lines)),
            },
        );
    let transport = Lines::new(Box::pin(outgoing), Box::pin(incoming));

    let (ready_tx, ready_rx) = oneshot::channel();
    let (kill_tx, kill_rx) = oneshot::channel();
    tokio::spawn(drive(
        root.clone(),
        generation,
        restore,
        transport,
        child,
        ready_tx,
        kill_rx,
        tail,
    ));

    let session = Session {
        agent: spec.id.clone(),
        generation,
        conn: None,
        steering: false,
        pid,
        kill: Some(kill_tx),
    };
    Ok((session, ready_rx))
}

async fn log_stderr(
    agent: String,
    stderr: tokio::process::ChildStderr,
    tail: Arc<Mutex<VecDeque<String>>>,
) {
    let mut lines = BufReader::new(stderr).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        tracing::info!(agent, "stderr: {line}");
        let mut tail = tail
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if tail.len() == STDERR_TAIL {
            tail.pop_front();
        }
        tail.push_back(line);
    }
}

type ReadySender = oneshot::Sender<Result<Started, String>>;

#[expect(clippy::too_many_arguments)]
async fn drive(
    root: Arc<Root>,
    generation: u64,
    restore: Option<SessionId>,
    transport: Lines<
        impl futures::Sink<String, Error = io::Error> + Send + 'static,
        impl futures::Stream<Item = io::Result<String>> + Send + 'static,
    >,
    mut child: tokio::process::Child,
    ready: ReadySender,
    kill: oneshot::Receiver<()>,
    tail: Arc<Mutex<VecDeque<String>>>,
) {
    let ready = Arc::new(Mutex::new(Some(ready)));
    let cwd = root.path.clone();
    let replaying = Arc::new(AtomicBool::new(false));
    let connection = Client
        .v1()
        .name("dev")
        .on_receive_notification(
            {
                let root = root.clone();
                let replaying = replaying.clone();
                async move |notification: SessionNotification, _cx| {
                    if replaying.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                    let background = launches_in_background(&notification.update);
                    if let Some(update) = map_update(notification.update) {
                        root.agent_update(update, background);
                    }
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            {
                let root = root.clone();
                async move |request: RequestPermissionRequest, responder, _cx| {
                    let fields = &request.tool_call.fields;
                    let title = fields
                        .title
                        .clone()
                        .unwrap_or_else(|| "Permission requested".into());
                    let options = request
                        .options
                        .iter()
                        .map(|option| {
                            json!({
                                "id": option.option_id.0,
                                "name": option.name,
                                "kind": snake(&option.kind),
                            })
                        })
                        .collect();
                    let tool_call_id = request.tool_call.tool_call_id.0.to_string();
                    root.add_permission(generation, title, tool_call_id, options, responder);
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(transport, {
            let ready = ready.clone();
            async move |cx: ConnectionTo<Agent>| {
                let initialize = InitializeRequest::new(ProtocolVersion::V1)
                    .client_info(Implementation::new("dev", env!("CARGO_PKG_VERSION")));
                let initialized = cx.send_request(initialize).block_task().await?;
                let steering = initialized
                    .meta
                    .as_ref()
                    .and_then(|meta| meta.get("steering")?.get("supported"))
                    == Some(&Value::Bool(true));
                let capabilities = &initialized.agent_capabilities;
                let (restored, lost) = match restore {
                    Some(id) => {
                        match continue_session(&cx, capabilities, &id, &cwd, &replaying).await {
                            Ok(method) => {
                                tracing::info!(root = %cwd.display(), session = %id, "{method} succeeded");
                                (Some(id), None)
                            }
                            Err(error) => (None, Some(error)),
                        }
                    }
                    None => (None, None),
                };
                let session_id = match restored {
                    Some(id) => id,
                    None => {
                        cx.send_request(NewSessionRequest::new(cwd))
                            .block_task()
                            .await?
                            .session_id
                    }
                };
                if let Some(ready) = take(&ready) {
                    let _ = ready.send(Ok(Started {
                        cx: cx.clone(),
                        session_id,
                        steering,
                        lost,
                    }));
                }
                cx.incoming_closed().await;
                Ok(())
            }
        });

    let outcome = tokio::select! {
        result = connection => Some(result),
        _ = kill => None,
    };
    if let Some(pid) = child.id() {
        kill_group(pid);
    }
    let _ = child.kill().await;
    let Some(result) = outcome else { return };

    let status = child
        .wait()
        .await
        .map(|s| s.to_string())
        .unwrap_or_default();
    let tail: Vec<String> = tail
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .cloned()
        .collect();
    let mut message = match result {
        Ok(()) => format!("agent exited ({status})"),
        Err(error) => format!("agent connection failed: {error}"),
    };
    if !tail.is_empty() {
        message.push('\n');
        message.push_str(&tail.join("\n"));
    }
    tracing::warn!(root = %root.path.display(), "{message}");
    if let Some(ready) = take(&ready) {
        let _ = ready.send(Err(message.clone()));
    }
    root.session_died(generation, &message);
}

/// Resumes session `id`, or loads it while dropping the history the agent replays
/// (the root's transcript already has it).
async fn continue_session(
    cx: &ConnectionTo<Agent>,
    capabilities: &AgentCapabilities,
    id: &SessionId,
    cwd: &Path,
    replaying: &AtomicBool,
) -> Result<&'static str, String> {
    if capabilities.session_capabilities.resume.is_some() {
        return cx
            .send_request(ResumeSessionRequest::new(id.clone(), cwd))
            .block_task()
            .await
            .map(|_| "session/resume")
            .map_err(|error| format!("session/resume failed: {error}"));
    }
    if !capabilities.load_session {
        return Err("the agent cannot resume sessions".into());
    }
    replaying.store(true, Ordering::Relaxed);
    let loaded = cx
        .send_request(LoadSessionRequest::new(id.clone(), cwd))
        .block_task()
        .await;
    replaying.store(false, Ordering::Relaxed);
    loaded
        .map(|_| "session/load")
        .map_err(|error| format!("session/load failed: {error}"))
}

fn take(ready: &Mutex<Option<ReadySender>>) -> Option<ReadySender> {
    ready
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
}

fn snake(value: &impl Serialize) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

fn text(content: &ContentBlock) -> Option<String> {
    match content {
        ContentBlock::Text(text) => Some(text.text.clone()),
        _ => None,
    }
}

fn locations(locations: &[ToolCallLocation]) -> Value {
    locations
        .iter()
        .map(|location| match location.line {
            Some(line) => json!({ "path": location.path, "line": line }),
            None => json!({ "path": location.path }),
        })
        .collect()
}

/// Whether `update` is about a tool call whose input asks to run in the background.
fn launches_in_background(update: &SessionUpdate) -> bool {
    let input = match update {
        SessionUpdate::ToolCall(call) => call.raw_input.as_ref(),
        SessionUpdate::ToolCallUpdate(update) => update.fields.raw_input.as_ref(),
        _ => None,
    };
    input.is_some_and(|input| input["run_in_background"] == true)
}

/// Adds what Claude Code's adapter tells in `_meta.claudeCode`: the tool's name
/// and the subagent call the update belongs to.
fn claude_code(value: &mut Value, meta: Option<&Meta>) {
    let Some(claude_code) = meta.and_then(|meta| meta.get("claudeCode")) else {
        return;
    };
    if let Some(name) = claude_code["toolName"].as_str() {
        value["tool_name"] = name.into();
    }
    if let Some(parent) = claude_code["parentToolUseId"].as_str() {
        value["parent"] = parent.into();
    }
}

fn chunk(kind: &str, chunk: &ContentChunk) -> Option<Value> {
    let mut value = json!({ "kind": kind, "text": text(&chunk.content)? });
    claude_code(&mut value, chunk.meta.as_ref());
    Some(value)
}

/// Maps an ACP `session/update` onto a `dev/update` payload; `None` for variants dev does not show.
pub fn map_update(update: SessionUpdate) -> Option<Value> {
    Some(match update {
        SessionUpdate::AgentMessageChunk(content) => chunk("message", &content)?,
        SessionUpdate::AgentThoughtChunk(content) => chunk("thought", &content)?,
        SessionUpdate::ToolCall(call) => {
            let mut value = json!({
                "kind": "tool_call",
                "id": call.tool_call_id.0,
                "title": call.title,
                "tool_kind": snake(&call.kind),
                "status": snake(&call.status),
                "locations": locations(&call.locations),
            });
            claude_code(&mut value, call.meta.as_ref());
            value
        }
        SessionUpdate::ToolCallUpdate(update) => {
            let mut value = json!({ "kind": "tool_call_update", "id": update.tool_call_id.0 });
            let fields = update.fields;
            if let Some(status) = fields.status {
                value["status"] = snake(&status);
            }
            if let Some(title) = fields.title {
                value["title"] = title.into();
            }
            if let Some(found) = fields.locations {
                value["locations"] = locations(&found);
            }
            claude_code(&mut value, update.meta.as_ref());
            value
        }
        SessionUpdate::UsageUpdate(usage) => {
            let mut value = json!({ "kind": "usage", "used": usage.used, "size": usage.size });
            if let Some(cost) = usage.cost {
                value["cost"] = json!({ "amount": cost.amount, "currency": cost.currency });
            }
            value
        }
        SessionUpdate::Plan(plan) => json!({
            "kind": "plan",
            "entries": plan
                .entries
                .iter()
                .map(|entry| json!({ "content": entry.content, "status": snake(&entry.status) }))
                .collect::<Vec<_>>(),
        }),
        _ => return None,
    })
}

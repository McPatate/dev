use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use agent_client_protocol::schema::{MaybeUndefined, ProtocolVersion};
use agent_client_protocol::v1::schema::{
    AgentCapabilities, AvailableCommandInput, ClientCapabilities, ClientSessionCapabilities,
    CompactionCapabilities, CompactionStatus, ContentBlock, ContentChunk, CreateElicitationRequest,
    CreateElicitationResponse, ElicitationAction, ElicitationCapabilities,
    ElicitationFormCapabilities, ElicitationMode, ForkSessionRequest, InitializeRequest,
    LoadSessionRequest, McpServer, Meta, NewSessionRequest, RequestPermissionOutcome,
    RequestPermissionRequest, RequestPermissionResponse, ResumeSessionRequest, SessionConfigKind,
    SessionConfigOption, SessionConfigOptionCategory, SessionConfigSelectOptions, SessionId,
    SessionNotification, SessionUpdate, SetSessionConfigOptionRequest, ToolCallLocation,
    ToolCallStatus,
};
use agent_client_protocol::v1::{ConnectionTo, schema::Implementation};
use agent_client_protocol::{Agent, Client, Lines};
use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot};

use crate::changes::{self, Calls};
use crate::conversation::{APPROVALS, Conversation, Probe};
use crate::registry::{AgentSpec, Steering};
use crate::state::Daemon;
use crate::wire::RpcError;

const STDERR_TAIL: usize = 20;

/// A live agent process for one session. Dropping it kills the agent's process group.
pub struct Session {
    pub agent: String,
    /// The agent's display name, as the registry has it.
    pub name: String,
    pub generation: u64,
    /// Set once `initialize` and the session setup succeeded.
    pub conn: Option<(ConnectionTo<Agent>, SessionId)>,
    /// The agent accepts `_session/steering` into a running turn.
    pub steering: bool,
    pub images: bool,
    /// See [`AgentSpec::steering`].
    pub steers: Steering,
    /// See [`AgentSpec::approvals`].
    pub approvals: bool,
    /// The additional directories it was given, if it takes them.
    pub additional: Option<Vec<PathBuf>>,
    /// Where it runs.
    pub cwd: PathBuf,
    /// [`crate::plugins::Plugins::connects`] when it started.
    pub plugins: u64,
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

impl Session {
    /// The agent's process id, which is also its process group's.
    pub fn pid(&self) -> Option<u32> {
        self.pid
    }
}

/// The CPU percent and resident bytes of each process group of `groups`, summed
/// over its processes, from one `ps` run; `None` if `ps` fails.
pub async fn group_usage(groups: &[u32]) -> Option<HashMap<u32, (f64, u64)>> {
    let output = Command::new("ps")
        .args(["-A", "-o", "pgid=,pcpu=,rss="])
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .await
        .ok()
        .filter(|output| output.status.success())?;
    let mut usage = HashMap::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let mut fields = line.split_whitespace();
        let (Some(Ok(group)), Some(Ok(cpu)), Some(Ok(rss))) = (
            fields.next().map(str::parse::<u32>),
            fields.next().map(str::parse::<f64>),
            fields.next().map(str::parse::<u64>),
        ) else {
            continue;
        };
        if groups.contains(&group) {
            let (total_cpu, total_rss) = usage.entry(group).or_insert((0.0, 0));
            *total_cpu += cpu;
            *total_rss += rss * 1024;
        }
    }
    Some(usage)
}

pub fn kill_group(pid: u32) {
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
    pub images: bool,
    /// Why the session to restore or fork could not be; this one is then new.
    pub lost: Option<String>,
    /// The session's options as [`config`] lists them, once the agent's preferences are applied.
    pub config: Option<Vec<Value>>,
    /// The agent's preferences (option id, value) it refused.
    pub refused: Vec<(String, String)>,
    /// The additional directories it was given, if it takes them.
    pub additional: Option<Vec<PathBuf>>,
}

pub type Ready = oneshot::Receiver<Result<Started, String>>;

/// The ACP session an agent starts with.
pub enum Setup {
    New,
    /// Continues this session, if the agent can.
    Restore(SessionId),
    /// A fork of this session (`session/fork`), if the agent can.
    Fork(SessionId),
}

/// Where an agent runs: its cwd, and the other directories of its workspace,
/// given as ACP additional directories to an agent that takes them; and the
/// MCP servers its sessions are given.
#[derive(Clone)]
pub struct Place {
    pub cwd: PathBuf,
    pub additional: Vec<PathBuf>,
    pub mcp: Vec<McpServer>,
}

/// A generation no session had yet.
pub fn next_generation() -> u64 {
    static GENERATION: AtomicU64 = AtomicU64::new(0);
    GENERATION.fetch_add(1, Ordering::Relaxed)
}

/// Spawns `spec` in its own process group in `place` and drives the ACP
/// connection in the background. `Ready` resolves once the ACP session exists,
/// as `setup` asks if the agent can, else a new one. With `side`, the session
/// is not the conversation's: its updates go to `side` alone, and its
/// permission requests are cancelled.
pub fn spawn(
    root: &Arc<Conversation>,
    spec: &AgentSpec,
    generation: u64,
    setup: Setup,
    side: Option<mpsc::UnboundedSender<Value>>,
    place: Place,
) -> Result<(Session, Ready)> {
    let mut child = Command::new(&spec.command[0])
        .args(&spec.command[1..])
        .envs(spec.env.iter().map(|(key, value)| (key, value)))
        .current_dir(&place.cwd)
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
    let cwd = place.cwd.clone();
    tokio::spawn(drive(
        root.clone(),
        spec.id.clone(),
        generation,
        setup,
        side,
        place,
        transport,
        child,
        ready_tx,
        kill_rx,
        tail,
    ));

    let session = Session {
        agent: spec.id.clone(),
        name: spec.name.clone(),
        generation,
        conn: None,
        steering: false,
        images: false,
        steers: spec.steering,
        approvals: spec.approvals,
        additional: None,
        cwd,
        plugins: 0,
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
    root: Arc<Conversation>,
    agent: String,
    generation: u64,
    setup: Setup,
    side: Option<mpsc::UnboundedSender<Value>>,
    place: Place,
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
    let Place {
        cwd,
        additional,
        mcp,
    } = place;
    let replaying = Arc::new(AtomicBool::new(false));
    let interactive = side.is_none();
    let connection = Client
        .v1()
        .name("dev")
        .on_receive_notification(
            {
                let root = root.clone();
                let replaying = replaying.clone();
                let agent = agent.clone();
                let side = side.clone();
                let calls = Arc::new(Mutex::new(Calls::default()));
                let cwd = cwd.clone();
                async move |notification: SessionNotification, _cx| {
                    if replaying.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                    if let Some(side) = &side {
                        if let Some(update) = map_update(notification.update) {
                            let _ = side.send(update);
                        }
                        return Ok(());
                    }
                    crate::images::capture(&root, &notification.update, &cwd).await;
                    let background = launches_in_background(&notification.update);
                    if let Some(update) = map_update(notification.update) {
                        let tool = matches!(
                            update["kind"].as_str(),
                            Some("tool_call" | "tool_call_update")
                        );
                        let completed = tool
                            .then(|| {
                                calls
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .follow(&update, &cwd)
                            })
                            .flatten();
                        root.agent_update(update, background);
                        if let Some(completed) = completed {
                            changes::edited(&root, &agent, completed);
                        }
                    }
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            {
                let root = root.clone();
                async move |request: CreateElicitationRequest, responder, _cx| {
                    if interactive && let ElicitationMode::Form(form) = request.mode {
                        root.add_question(generation, request.message, json!(form.requested_schema), responder);
                        return Ok(());
                    }
                    responder.respond(CreateElicitationResponse::new(ElicitationAction::Decline))
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let root = root.clone();
                let side = side.is_some();
                async move |request: RequestPermissionRequest, responder, _cx| {
                    if side {
                        return responder.respond(RequestPermissionResponse::new(
                            RequestPermissionOutcome::Cancelled,
                        ));
                    }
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
                    let tool_name = request
                        .tool_call
                        .meta
                        .as_ref()
                        .and_then(|meta| meta.get("claudeCode")?.get("toolName")?.as_str())
                        .map(str::to_owned);
                    let probe = Probe {
                        tool_name,
                        kind: fields.kind.as_ref().and_then(|kind| snake(kind).as_str().map(str::to_owned)),
                        input: fields.raw_input.clone(),
                        locations: fields
                            .locations
                            .as_deref()
                            .map(locations)
                            .and_then(|found| found.as_array().cloned())
                            .unwrap_or_default(),
                        content: fields.content.iter().flatten().map(snake).collect(),
                    };
                    root.add_permission(generation, title, tool_call_id, options, probe, responder);
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(transport, {
            let ready = ready.clone();
            let root = root.clone();
            async move |cx: ConnectionTo<Agent>| {
                let session =
                    ClientSessionCapabilities::new().compaction(CompactionCapabilities::new());
                // Claude Code's adapter then tells when a command it left running
                // in the background ends (see `terminal`).
                let terminals = json!({ "terminal_output": true }).as_object().cloned();
                let initialize = InitializeRequest::new(ProtocolVersion::V1)
                    .client_capabilities(
                        ClientCapabilities::new().session(session).meta(terminals)
                            .elicitation(interactive.then(|| ElicitationCapabilities::new().form(ElicitationFormCapabilities::new()))),
                    )
                    .client_info(Implementation::new("dev", env!("CARGO_PKG_VERSION")));
                let initialized = cx.send_request(initialize).block_task().await?;
                let steering = initialized
                    .meta
                    .as_ref()
                    .and_then(|meta| meta.get("steering")?.get("supported"))
                    == Some(&Value::Bool(true));
                let capabilities = &initialized.agent_capabilities;
                let takes_dirs = capabilities
                    .session_capabilities
                    .additional_directories
                    .is_some();
                let additional = if takes_dirs { additional } else { Vec::new() };
                let given = takes_dirs.then(|| additional.clone());
                let (restored, lost) = match setup {
                    Setup::Restore(id) => {
                        let place = (cwd.as_path(), additional.as_slice(), mcp.as_slice());
                        match continue_session(&cx, capabilities, &id, place, &replaying).await {
                            Ok((method, options)) => {
                                tracing::info!(root = %cwd.display(), session = %id, "{method} succeeded");
                                (Some((id, options)), None)
                            }
                            Err(error) => (None, Some(error)),
                        }
                    }
                    Setup::Fork(id) => match fork(&cx, capabilities, &id, (&cwd, &additional, &mcp)).await {
                        Ok((forked, options)) => {
                            tracing::info!(root = %cwd.display(), session = %id, "session/fork made {forked}");
                            (Some((forked, options)), None)
                        }
                        Err(error) => (None, Some(error)),
                    },
                    Setup::New => (None, None),
                };
                let (session_id, options) = match restored {
                    Some(restored) => restored,
                    None => {
                        let created = cx
                            .send_request(
                                NewSessionRequest::new(cwd)
                                    .additional_directories(additional)
                                    .mcp_servers(mcp),
                            )
                            .block_task()
                            .await?;
                        (created.session_id, created.config_options)
                    }
                };
                let preferences = root
                    .state()
                    .saved
                    .preferences
                    .get(&agent)
                    .cloned()
                    .unwrap_or_default();
                let (options, refused) =
                    apply_preferences(&cx, &session_id, options, preferences).await;
                if let Some(ready) = take(&ready) {
                    let _ = ready.send(Ok(Started {
                        cx: cx.clone(),
                        session_id,
                        steering,
                        images: capabilities.prompt_capabilities.image,
                        lost,
                        config: options.as_deref().map(config),
                        refused,
                        additional: given,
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
        Err(error) => {
            tracing::warn!(root = %root.path.display(), "agent connection failed: {error}");
            format!("agent connection failed: {}", readable(&error))
        }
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

/// Longest `data` of an error shown with its message.
const ERROR_DATA: usize = 200;

/// A JSON-RPC error from the agent as one would say it: its message, then its
/// `data` when that is a short string (the rest only goes to the daemon's log).
fn readable(error: &agent_client_protocol::Error) -> String {
    let mut text = if error.message.is_empty() {
        format!("error {}", i32::from(error.code))
    } else {
        error.message.clone()
    };
    if let Some(Value::String(data)) = &error.data
        && !data.trim().is_empty()
        && data.len() <= ERROR_DATA
        && !data.contains('\n')
    {
        text.push_str(": ");
        text.push_str(data.trim());
    }
    text
}

type Options = Option<Vec<SessionConfigOption>>;

/// Resumes session `id`, or loads it while dropping the history the agent replays
/// (the root's transcript already has it). Returns the method and the session's options.
async fn continue_session(
    cx: &ConnectionTo<Agent>,
    capabilities: &AgentCapabilities,
    id: &SessionId,
    (cwd, additional, mcp): (&Path, &[PathBuf], &[McpServer]),
    replaying: &AtomicBool,
) -> Result<(&'static str, Options), String> {
    if capabilities.session_capabilities.resume.is_some() {
        let request = ResumeSessionRequest::new(id.clone(), cwd)
            .additional_directories(additional.to_vec())
            .mcp_servers(mcp.to_vec());
        return cx
            .send_request(request)
            .block_task()
            .await
            .map(|resumed| ("session/resume", resumed.config_options))
            .map_err(|error| format!("session/resume failed: {}", readable(&error)));
    }
    if !capabilities.load_session {
        return Err("the agent cannot resume sessions".into());
    }
    replaying.store(true, Ordering::Relaxed);
    let loaded = cx
        .send_request(
            LoadSessionRequest::new(id.clone(), cwd)
                .additional_directories(additional.to_vec())
                .mcp_servers(mcp.to_vec()),
        )
        .block_task()
        .await;
    replaying.store(false, Ordering::Relaxed);
    loaded
        .map(|loaded| ("session/load", loaded.config_options))
        .map_err(|error| format!("session/load failed: {}", readable(&error)))
}

/// Forks session `id` into a new one, if the agent can; returns the new
/// session and its options.
async fn fork(
    cx: &ConnectionTo<Agent>,
    capabilities: &AgentCapabilities,
    id: &SessionId,
    (cwd, additional, mcp): (&Path, &[PathBuf], &[McpServer]),
) -> Result<(SessionId, Options), String> {
    if capabilities.session_capabilities.fork.is_none() {
        return Err("the agent cannot fork sessions".into());
    }
    let request = ForkSessionRequest::new(id.clone(), cwd)
        .additional_directories(additional.to_vec())
        .mcp_servers(mcp.to_vec());
    cx.send_request(request)
        .block_task()
        .await
        .map(|forked| (forked.session_id, forked.config_options))
        .map_err(|error| format!("session/fork failed: {}", readable(&error)))
}

fn find<'a>(
    options: Option<&'a [SessionConfigOption]>,
    id: &str,
) -> Option<&'a SessionConfigOption> {
    options?.iter().find(|option| *option.id.0 == *id)
}

/// Sets each of the agent's `preferences` the session has another value for,
/// the model first since it decides which efforts are valid. A preference for
/// an option the session lacks is left alone. Returns the session's options
/// then, and the preferences the agent refused.
async fn apply_preferences(
    cx: &ConnectionTo<Agent>,
    session_id: &SessionId,
    mut options: Options,
    preferences: BTreeMap<String, String>,
) -> (Options, Vec<(String, String)>) {
    let mut preferences: Vec<_> = preferences.into_iter().collect();
    preferences.sort_by_key(|(id, _)| {
        find(options.as_deref(), id).and_then(|option| option.category.as_ref())
            != Some(&SessionConfigOptionCategory::Model)
    });
    let mut refused = Vec::new();
    for (id, value) in preferences {
        match find(options.as_deref(), &id).map(|option| &option.kind) {
            Some(SessionConfigKind::Select(select)) if *select.current_value.0 != *value => {}
            _ => continue,
        }
        let request =
            SetSessionConfigOptionRequest::new(session_id.clone(), id.clone(), value.as_str());
        match cx.send_request(request).block_task().await {
            Ok(response) => options = Some(response.config_options),
            Err(error) => {
                tracing::warn!(
                    option = id,
                    value,
                    "the agent refused the preference: {error}"
                );
                refused.push((id, value));
            }
        }
    }
    (options, refused)
}

/// Sets option `id` of the conversation's live session to `value` and records it
/// as the preference of its agent (the live session's, else the stored one, else
/// the default); without a live session it only records it. The daemon's own
/// `approvals` option is never sent to the agent.
pub async fn set_config(
    daemon: &Daemon,
    root: &Conversation,
    id: String,
    value: String,
) -> Result<(), RpcError> {
    let (agent, conn) = {
        let state = root.state();
        let agent = state
            .agent()
            .or(state.seeded())
            .or_else(|| daemon.registry.default_id())
            .ok_or_else(|| RpcError::new("no agent available on the daemon's PATH"))?
            .to_owned();
        (agent, state.session.as_ref().and_then(|s| s.conn.clone()))
    };
    if id == APPROVALS {
        if !daemon
            .registry
            .get(&agent)
            .is_some_and(|spec| spec.approvals)
        {
            return Err(RpcError::new(format!("unknown option {id}")));
        }
        if !matches!(value.as_str(), "ask" | "all") {
            return Err(RpcError::new(format!(
                "unknown value {value} for option {id}"
            )));
        }
        return root.prefer(&agent, id, value, None);
    }
    let options = match conn {
        Some((cx, session_id)) => {
            let request =
                SetSessionConfigOptionRequest::new(session_id, id.clone(), value.as_str());
            let response = cx
                .send_request(request)
                .block_task()
                .await
                .map_err(|error| RpcError::new(error.to_string()))?;
            Some(config(&response.config_options))
        }
        None => None,
    };
    root.prefer(&agent, id, value, options)
}

/// The select options of a session as `dev/update` `config` lists them, the
/// choices of grouped ones in one list.
fn config(options: &[SessionConfigOption]) -> Vec<Value> {
    options
        .iter()
        .filter_map(|option| {
            let SessionConfigKind::Select(select) = &option.kind else {
                return None;
            };
            let choices: Vec<_> = match &select.options {
                SessionConfigSelectOptions::Ungrouped(choices) => choices.iter().collect(),
                SessionConfigSelectOptions::Grouped(groups) => {
                    groups.iter().flat_map(|group| &group.options).collect()
                }
                _ => return None,
            };
            let choices: Vec<Value> = choices
                .into_iter()
                .map(|choice| {
                    let mut value = json!({ "value": choice.value.0, "name": choice.name });
                    if let Some(description) = &choice.description {
                        value["description"] = description.as_str().into();
                    }
                    value
                })
                .collect();
            let mut value = json!({
                "id": option.id.0,
                "name": option.name,
                "value": select.current_value.0,
                "options": choices,
            });
            if let Some(category) = &option.category {
                value["category"] = snake(category);
            }
            Some(value)
        })
        .collect()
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

/// Adds what Claude Code's adapter tells in `_meta`: of the terminal of a command
/// (`terminal` on a call that has one, `exited` once its command ended, which for
/// one left running in the background comes after the call completed), and in
/// `claudeCode` the tool's name and the subagent call the update belongs to.
fn claude_code(value: &mut Value, meta: Option<&Meta>) {
    let Some(meta) = meta else {
        return;
    };
    if meta.contains_key("terminal_info") {
        value["terminal"] = true.into();
    }
    if meta.contains_key("terminal_exit") {
        value["exited"] = true.into();
    }
    let Some(claude_code) = meta.get("claudeCode") else {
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

/// The `compaction` update of a compaction that Claude Code's adapter reports as
/// a `compact` tool call, as it does to a client without the compaction updates:
/// its facts are in `rawOutput`. `None` for any other tool call.
fn compact_call(
    id: &str,
    status: Option<&ToolCallStatus>,
    facts: Option<&Value>,
    meta: Option<&Meta>,
) -> Option<Value> {
    if meta?.get("claudeCode")?.get("toolName")? != "compact" {
        return None;
    }
    let mut value = json!({ "kind": "compaction", "id": id });
    if let Some(status) = status {
        value["status"] = match status {
            ToolCallStatus::Completed => "completed",
            ToolCallStatus::Failed => "failed",
            _ => "started",
        }
        .into();
    }
    let Some(facts) = facts else {
        return Some(value);
    };
    for (key, fact) in [("before", "preTokens"), ("after", "postTokens")] {
        if let Some(tokens) = facts[fact].as_u64() {
            value[key] = tokens.into();
        }
    }
    if let Some(trigger) = facts["trigger"].as_str() {
        let trigger = if trigger == "automatic" {
            "auto"
        } else {
            trigger
        };
        value["trigger"] = trigger.into();
    }
    if let Some(error) = facts["error"].as_str() {
        value["error"] = error.into();
    }
    Some(value)
}

fn texts(blocks: &[ContentBlock]) -> String {
    blocks.iter().filter_map(text).collect()
}

/// Maps an ACP `session/update` onto a `dev/update` payload; `None` for variants dev does not show.
pub fn map_update(update: SessionUpdate) -> Option<Value> {
    Some(match update {
        SessionUpdate::AgentMessageChunk(content) => chunk("message", &content)?,
        SessionUpdate::AgentThoughtChunk(content) => chunk("thought", &content)?,
        SessionUpdate::ToolCall(call)
            if let Some(compaction) = compact_call(
                &call.tool_call_id.0,
                Some(&call.status),
                call.raw_output.as_ref(),
                call.meta.as_ref(),
            ) =>
        {
            compaction
        }
        SessionUpdate::ToolCallUpdate(update)
            if let Some(compaction) = compact_call(
                &update.tool_call_id.0,
                update.fields.status.as_ref(),
                update.fields.raw_output.as_ref(),
                update.meta.as_ref(),
            ) =>
        {
            compaction
        }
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
        SessionUpdate::ConfigOptionUpdate(update) => {
            json!({ "kind": "config", "options": config(&update.config_options) })
        }
        SessionUpdate::CompactionUpdate(update) => {
            let status = match update.status {
                CompactionStatus::InProgress => "started",
                CompactionStatus::Completed => "completed",
                CompactionStatus::Failed => "failed",
                CompactionStatus::Cancelled => "cancelled",
                _ => return None,
            };
            let mut value =
                json!({ "kind": "compaction", "id": update.compaction_id.0, "status": status });
            if let MaybeUndefined::Value(summary) = &update.summary {
                value["summary"] = texts(summary).into();
            }
            if let MaybeUndefined::Value(error) = update.error {
                value["error"] = error.into();
            }
            value
        }
        SessionUpdate::CompactionSummaryChunk(chunk) => json!({
            "kind": "compaction_summary",
            "id": chunk.compaction_id.0,
            "text": text(&chunk.content)?,
        }),
        SessionUpdate::AvailableCommandsUpdate(update) => {
            let commands: Vec<Value> = update
                .available_commands
                .into_iter()
                .map(|command| {
                    let mut value = json!({ "name": command.name.trim_start_matches('/') });
                    if !command.description.is_empty() {
                        value["description"] = command.description.into();
                    }
                    if let Some(AvailableCommandInput::Unstructured(input)) = command.input {
                        value["hint"] = input.hint.into();
                    }
                    value
                })
                .collect();
            json!({ "kind": "commands", "commands": commands })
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_read_as_their_message() {
        let error =
            |data: Value| agent_client_protocol::Error::new(-32603, "Internal error").data(data);
        assert_eq!(
            readable(&error(json!("token expired"))),
            "Internal error: token expired"
        );
        assert_eq!(
            readable(&error(json!({ "details": "x" }))),
            "Internal error"
        );
        assert_eq!(readable(&error(json!("a\nb"))), "Internal error");
        assert_eq!(readable(&error(json!("x".repeat(500)))), "Internal error");
        assert_eq!(
            readable(&agent_client_protocol::Error::new(-32000, "")),
            "error -32000"
        );
    }
}

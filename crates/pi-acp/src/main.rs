//! An ACP agent on stdio that runs pi (`pi --mode rpc`), one pi per session.
//!
//! Tools other than read/grep/find/ls ask for permission through a gate
//! extension loaded into pi, unless the session's `mode` option bypasses it.
//! Sessions resume from pi's own session files; the model and thinking level
//! are session config options; a prompt sent while a turn runs can steer it
//! (`_session/steering`).

mod pi;
mod translate;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    AgentCapabilities, AvailableCommand, AvailableCommandInput, AvailableCommandsUpdate,
    CancelNotification, ContentBlock, Cost, Implementation, InitializeRequest, InitializeResponse,
    NewSessionRequest, NewSessionResponse, PermissionOption, PermissionOptionKind,
    PromptCapabilities, PromptRequest, PromptResponse, RequestPermissionOutcome,
    RequestPermissionRequest, ResumeSessionRequest, ResumeSessionResponse, SessionCapabilities,
    SessionConfigOption, SessionConfigOptionCategory, SessionConfigSelectOption, SessionId,
    SessionNotification, SessionResumeCapabilities, SessionUpdate, SetSessionConfigOptionRequest,
    SetSessionConfigOptionResponse, StopReason, ToolCallLocation, ToolCallUpdate,
    ToolCallUpdateFields, UnstructuredCommandInput, UsageUpdate,
};
use agent_client_protocol::{Agent, Client, ErrorCode, JsonRpcRequest, JsonRpcResponse, Stdio};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::pi::Pi;
use crate::translate::Translator;

const PERMISSION: &str = "pi-acp:permission ";
/// The `mode` values; they mean what Claude Code's modes of the same id mean,
/// since a client may carry a mode preference from one agent to another.
const ASK: &str = "default";
const BYPASS: &str = "bypassPermissions";

struct Session {
    pi: Arc<Pi>,
    cwd: PathBuf,
    /// The gate's questions are answered "allow" without asking the client.
    bypass: AtomicBool,
    /// A turn is running: a steer goes into it.
    running: AtomicBool,
    cancelled: AtomicBool,
    /// Told whether the running turn was aborted once pi settles.
    settled: Mutex<Option<oneshot::Sender<bool>>>,
    translator: Mutex<Translator>,
}

#[derive(Default)]
struct State {
    sessions: HashMap<SessionId, Arc<Session>>,
    /// The client takes `compaction_update`s.
    compaction: bool,
}

type Shared = Arc<Mutex<State>>;

#[derive(Debug, Clone, Serialize, Deserialize, JsonRpcRequest)]
#[request(method = "_session/steering", response = SteerResponse)]
#[serde(rename_all = "camelCase")]
struct SteerRequest {
    session_id: SessionId,
    prompt: Vec<ContentBlock>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonRpcResponse)]
struct SteerResponse {
    outcome: String,
}

fn internal(error: impl std::fmt::Display) -> agent_client_protocol::Error {
    agent_client_protocol::Error::new(ErrorCode::INTERNAL_ERROR, error.to_string())
}

fn session(state: &Shared, id: &SessionId) -> agent_client_protocol::Result<Arc<Session>> {
    state
        .lock()
        .unwrap()
        .sessions
        .get(id)
        .cloned()
        .ok_or_else(|| {
            agent_client_protocol::Error::new(ErrorCode::INVALID_PARAMS, "no such session")
        })
}

/// Starts pi for a session in `cwd` (`resume`d if given) and registers it.
async fn open(
    state: &Shared,
    cx: &ConnectionTo<Client>,
    cwd: PathBuf,
    resume: Option<&SessionId>,
) -> anyhow::Result<(SessionId, Vec<SessionConfigOption>)> {
    let (pi, events) = Pi::spawn(&cwd, resume.map(|id| &*id.0)).await?;
    let pi_state = pi.call(json!({ "type": "get_state" })).await?;
    let id = SessionId::new(pi_state["sessionId"].as_str().unwrap_or_default());
    if let Some(wanted) = resume
        && *wanted != id
    {
        anyhow::bail!("pi has no session {wanted}");
    }
    let compaction = state.lock().unwrap().compaction;
    let session = Arc::new(Session {
        pi: pi.clone(),
        cwd: cwd.clone(),
        bypass: AtomicBool::new(false),
        running: AtomicBool::new(false),
        cancelled: AtomicBool::new(false),
        settled: Mutex::new(None),
        translator: Mutex::new(Translator::new(cwd, compaction)),
    });
    state
        .lock()
        .unwrap()
        .sessions
        .insert(id.clone(), session.clone());
    tokio::spawn(pump(session.clone(), cx.clone(), id.clone(), events));
    Ok((id, options(&session).await?))
}

/// Forwards one session's pi events to the client until pi exits.
async fn pump(
    session: Arc<Session>,
    cx: ConnectionTo<Client>,
    id: SessionId,
    mut events: mpsc::UnboundedReceiver<Value>,
) {
    while let Some(event) = events.recv().await {
        match event["type"].as_str().unwrap_or_default() {
            "extension_ui_request" => dialog(&session, &cx, &id, event),
            "agent_settled" => {
                if let Some(settled) = session.settled.lock().unwrap().take() {
                    let _ = settled.send(event["aborted"] == true);
                }
            }
            _ => {
                let updates = session.translator.lock().unwrap().event(&event);
                for update in updates {
                    let _ = cx.send_notification(SessionNotification::new(id.clone(), update));
                }
            }
        }
    }
    // Wakes a prompt still waiting: pi is gone.
    session.settled.lock().unwrap().take();
}

/// Answers an extension dialog: the gate's through `session/request_permission`,
/// any other as cancelled, since there is nobody to show it to.
fn dialog(session: &Arc<Session>, cx: &ConnectionTo<Client>, id: &SessionId, request: Value) {
    let method = request["method"].as_str().unwrap_or_default().to_owned();
    if !["select", "confirm", "input", "editor"].contains(&method.as_str()) {
        return;
    }
    let (session, cx, id) = (session.clone(), cx.clone(), id.clone());
    tokio::spawn(async move {
        let dialog = request["id"].as_str().unwrap_or_default();
        let asked = request["title"]
            .as_str()
            .and_then(|title| title.strip_prefix(PERMISSION))
            .and_then(|asked| serde_json::from_str::<Value>(asked).ok());
        let answer = match asked {
            Some(_) if method == "select" && session.bypass.load(Ordering::Relaxed) => {
                json!({ "value": "allow_once" })
            }
            Some(asked) if method == "select" => match ask(&cx, &id, &session.cwd, &asked).await {
                Some(option) => json!({ "value": option }),
                None => json!({ "cancelled": true }),
            },
            _ => json!({ "cancelled": true }),
        };
        let _ = session.pi.answer(dialog, answer).await;
    });
}

/// Asks the client about tool call `asked`; the chosen option, or None if cancelled.
async fn ask(
    cx: &ConnectionTo<Client>,
    id: &SessionId,
    cwd: &std::path::Path,
    asked: &Value,
) -> Option<String> {
    let tool = asked["toolName"].as_str().unwrap_or_default();
    let input = &asked["input"];
    let mut fields = ToolCallUpdateFields::new()
        .title(translate::title(tool, input))
        .kind(translate::kind(tool))
        .raw_input(input.clone());
    if let Some(path) = translate::location(cwd, input) {
        fields = fields.locations(vec![ToolCallLocation::new(path)]);
    }
    let call = ToolCallUpdate::new(
        asked["toolCallId"].as_str().unwrap_or_default().to_owned(),
        fields,
    );
    let options = vec![
        PermissionOption::new("allow_once", "Allow once", PermissionOptionKind::AllowOnce),
        PermissionOption::new(
            "allow_always",
            "Always allow",
            PermissionOptionKind::AllowAlways,
        ),
        PermissionOption::new("reject_once", "Reject", PermissionOptionKind::RejectOnce),
    ];
    let response = cx
        .send_request(RequestPermissionRequest::new(id.clone(), call, options))
        .block_task()
        .await
        .ok()?;
    match response.outcome {
        RequestPermissionOutcome::Selected(selected) => Some(selected.option_id.0.to_string()),
        _ => None,
    }
}

/// The model, thinking level and permission mode as config options.
async fn options(session: &Session) -> anyhow::Result<Vec<SessionConfigOption>> {
    let pi = &session.pi;
    let state = pi.call(json!({ "type": "get_state" })).await?;
    let models = pi.call(json!({ "type": "get_available_models" })).await?;
    let levels = pi
        .call(json!({ "type": "get_available_thinking_levels" }))
        .await?;
    let model_id = |model: &Value| {
        format!(
            "{}/{}",
            model["provider"].as_str().unwrap_or_default(),
            model["id"].as_str().unwrap_or_default()
        )
    };
    let choices: Vec<_> = models["models"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|model| {
            let name = model["name"].as_str().unwrap_or_default();
            SessionConfigSelectOption::new(model_id(model), name)
        })
        .collect();
    let mut options = vec![
        SessionConfigOption::select("model", "Model", model_id(&state["model"]), choices)
            .category(SessionConfigOptionCategory::Model),
    ];
    let levels: Vec<_> = levels["levels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if levels.iter().any(|level| *level != "off") {
        let current = state["thinkingLevel"].as_str().unwrap_or("off").to_owned();
        let choices: Vec<_> = levels
            .iter()
            .map(|level| SessionConfigSelectOption::new(level.to_string(), capitalized(level)))
            .collect();
        options.push(
            SessionConfigOption::select("effort", "Effort", current, choices)
                .category(SessionConfigOptionCategory::ThoughtLevel),
        );
    }
    let mode = if session.bypass.load(Ordering::Relaxed) {
        BYPASS
    } else {
        ASK
    };
    let modes = vec![
        SessionConfigSelectOption::new(ASK, "Ask")
            .description("Ask before any tool that is not a read"),
        SessionConfigSelectOption::new(BYPASS, "Bypass permissions")
            .description("Run every tool without asking"),
    ];
    options.push(
        SessionConfigOption::select("mode", "Mode", mode, modes)
            .category(SessionConfigOptionCategory::Mode),
    );
    Ok(options)
}

fn capitalized(word: &str) -> String {
    let mut chars = word.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

async fn commands(pi: &Pi) -> anyhow::Result<SessionUpdate> {
    let listed = pi.call(json!({ "type": "get_commands" })).await?;
    let mut commands = vec![
        AvailableCommand::new("compact", "Summarize the conversation to free context").input(
            AvailableCommandInput::Unstructured(UnstructuredCommandInput::new(
                "<optional instructions for the summary>",
            )),
        ),
    ];
    for command in listed["commands"].as_array().into_iter().flatten() {
        let name = command["name"].as_str().unwrap_or_default();
        let description = command["description"].as_str().unwrap_or_default();
        commands.push(AvailableCommand::new(name, description));
    }
    Ok(SessionUpdate::AvailableCommandsUpdate(
        AvailableCommandsUpdate::new(commands),
    ))
}

async fn usage(pi: &Pi) -> anyhow::Result<Option<SessionUpdate>> {
    let stats = pi.call(json!({ "type": "get_session_stats" })).await?;
    let context = &stats["contextUsage"];
    let (Some(used), Some(size)) = (
        context["tokens"].as_u64(),
        context["contextWindow"].as_u64(),
    ) else {
        return Ok(None);
    };
    let mut update = UsageUpdate::new(used, size);
    if let Some(cost) = stats["cost"].as_f64() {
        update = update.cost(Cost::new(cost, "USD"));
    }
    Ok(Some(SessionUpdate::UsageUpdate(update)))
}

async fn prompt(
    session: &Session,
    cx: &ConnectionTo<Client>,
    id: &SessionId,
    blocks: Vec<ContentBlock>,
) -> anyhow::Result<StopReason> {
    let mut message = String::new();
    let mut images = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text(text) => message.push_str(&text.text),
            ContentBlock::Image(image) => images
                .push(json!({ "type": "image", "data": image.data, "mimeType": image.mime_type })),
            _ => {}
        }
    }
    let pi = &session.pi;
    if let Some(instructions) = message.trim_start().strip_prefix("/compact") {
        let mut command = json!({ "type": "compact" });
        if !instructions.trim().is_empty() {
            command["customInstructions"] = instructions.trim().into();
        }
        pi.call(command).await?;
    } else {
        session.cancelled.store(false, Ordering::Relaxed);
        session.translator.lock().unwrap().stop = None;
        let (settled, aborted) = oneshot::channel();
        *session.settled.lock().unwrap() = Some(settled);
        session.running.store(true, Ordering::Relaxed);
        let started = pi
            .call(json!({ "type": "prompt", "message": message, "images": images }))
            .await;
        let aborted = match started {
            Ok(data) if data["disposition"] == "handled" => Ok(false),
            Ok(_) => aborted.await.map_err(|_| anyhow::anyhow!("pi exited")),
            Err(error) => Err(error),
        };
        session.running.store(false, Ordering::Relaxed);
        session.settled.lock().unwrap().take();
        if aborted? || session.cancelled.load(Ordering::Relaxed) {
            return Ok(StopReason::Cancelled);
        }
    }
    if let Some(update) = usage(pi).await? {
        cx.send_notification(SessionNotification::new(id.clone(), update))?;
    }
    let stop = session.translator.lock().unwrap().stop.take();
    Ok(match stop {
        Some((reason, error)) => match reason.as_str() {
            "length" => StopReason::MaxTokens,
            "aborted" => StopReason::Cancelled,
            "error" => anyhow::bail!(error.unwrap_or_else(|| "pi failed".into())),
            _ => StopReason::EndTurn,
        },
        None => StopReason::EndTurn,
    })
}

async fn set_option(
    session: &Session,
    id: &str,
    value: &str,
) -> anyhow::Result<Vec<SessionConfigOption>> {
    let pi = &session.pi;
    match id {
        "model" => {
            let (provider, model) = value
                .split_once('/')
                .ok_or_else(|| anyhow::anyhow!("no such model: {value}"))?;
            pi.call(json!({ "type": "set_model", "provider": provider, "modelId": model }))
                .await?;
        }
        "effort" => {
            pi.call(json!({ "type": "set_thinking_level", "level": value }))
                .await?;
        }
        "mode" => match value {
            ASK => session.bypass.store(false, Ordering::Relaxed),
            BYPASS => session.bypass.store(true, Ordering::Relaxed),
            _ => anyhow::bail!("no such mode: {value}"),
        },
        _ => anyhow::bail!("unknown config option: {id}"),
    }
    options(session).await
}

#[tokio::main]
async fn main() {
    let state = Shared::default();
    let connected = Agent
        .v1()
        .name("pi-acp")
        .on_receive_request(
            {
                let state = state.clone();
                async move |request: InitializeRequest, responder, _cx| {
                    let session = request.client_capabilities.session.as_ref();
                    state.lock().unwrap().compaction =
                        session.is_some_and(|session| session.compaction.is_some());
                    let capabilities = AgentCapabilities::new()
                        .prompt_capabilities(PromptCapabilities::new().image(true))
                        .session_capabilities(
                            SessionCapabilities::new().resume(SessionResumeCapabilities::new()),
                        );
                    responder.respond(
                        InitializeResponse::new(request.protocol_version)
                            .agent_capabilities(capabilities)
                            .agent_info(Implementation::new("pi-acp", env!("CARGO_PKG_VERSION")))
                            .meta(
                                json!({ "steering": { "supported": true } })
                                    .as_object()
                                    .cloned(),
                            ),
                    )
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = state.clone();
                async move |request: NewSessionRequest, responder, cx: ConnectionTo<Client>| {
                    let state = state.clone();
                    cx.clone().spawn(async move {
                        match open(&state, &cx, request.cwd, None).await {
                            Ok((id, options)) => {
                                responder.respond(
                                    NewSessionResponse::new(id.clone()).config_options(options),
                                )?;
                                announce_commands(&state, &cx, id).await
                            }
                            Err(error) => responder.respond_with_error(internal(error)),
                        }
                    })
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = state.clone();
                async move |request: ResumeSessionRequest, responder, cx: ConnectionTo<Client>| {
                    let state = state.clone();
                    cx.clone().spawn(async move {
                        let id = request.session_id;
                        match open(&state, &cx, request.cwd, Some(&id)).await {
                            Ok((_, options)) => {
                                responder.respond(
                                    ResumeSessionResponse::new().config_options(options),
                                )?;
                                announce_commands(&state, &cx, id).await
                            }
                            Err(error) => responder.respond_with_error(internal(error)),
                        }
                    })
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = state.clone();
                async move |request: PromptRequest, responder, cx: ConnectionTo<Client>| {
                    let session = session(&state, &request.session_id)?;
                    cx.clone().spawn(async move {
                        let id = request.session_id;
                        match prompt(&session, &cx, &id, request.prompt).await {
                            Ok(stop) => responder.respond(PromptResponse::new(stop)),
                            Err(error) => responder.respond_with_error(internal(error)),
                        }
                    })
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = state.clone();
                async move |request: SteerRequest, responder, cx: ConnectionTo<Client>| {
                    let session = session(&state, &request.session_id)?;
                    cx.spawn(async move {
                        let message: String = request
                            .prompt
                            .iter()
                            .filter_map(|block| match block {
                                ContentBlock::Text(text) => Some(text.text.as_str()),
                                _ => None,
                            })
                            .collect();
                        let steered = session.running.load(Ordering::Relaxed)
                            && session
                                .pi
                                .call(json!({ "type": "steer", "message": message }))
                                .await
                                .is_ok_and(|data| data["disposition"] == "queued");
                        let outcome = if steered {
                            "injected"
                        } else {
                            "promptRequired"
                        };
                        responder.respond(SteerResponse {
                            outcome: outcome.into(),
                        })
                    })
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = state.clone();
                async move |request: SetSessionConfigOptionRequest,
                            responder,
                            cx: ConnectionTo<Client>| {
                    let session = session(&state, &request.session_id)?;
                    cx.spawn(async move {
                        let value = request.value.as_value_id().map(|value| value.0.to_string());
                        let set = match value {
                            Some(value) => set_option(&session, &request.config_id.0, &value).await,
                            None => Err(anyhow::anyhow!(
                                "{} takes a string value",
                                request.config_id.0
                            )),
                        };
                        match set {
                            Ok(options) => {
                                responder.respond(SetSessionConfigOptionResponse::new(options))
                            }
                            Err(error) => {
                                responder.respond_with_error(agent_client_protocol::Error::new(
                                    ErrorCode::INVALID_PARAMS,
                                    error.to_string(),
                                ))
                            }
                        }
                    })
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            {
                let state = state.clone();
                async move |notification: CancelNotification, _cx| {
                    let session = session(&state, &notification.session_id)?;
                    session.cancelled.store(true, Ordering::Relaxed);
                    tokio::spawn(async move {
                        let _ = session.pi.call(json!({ "type": "abort" })).await;
                    });
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_to(Stdio::new())
        .await;
    std::process::exit(i32::from(connected.is_err()))
}

async fn announce_commands(
    state: &Shared,
    cx: &ConnectionTo<Client>,
    id: SessionId,
) -> agent_client_protocol::Result<()> {
    let session = session(state, &id)?;
    match commands(&session.pi).await {
        Ok(update) => cx.send_notification(SessionNotification::new(id, update)),
        Err(_) => Ok(()),
    }
}

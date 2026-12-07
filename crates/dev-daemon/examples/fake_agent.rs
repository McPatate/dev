//! A scripted ACP agent for the daemon's integration tests.
//!
//! On each prompt it echoes the prompt back (`ECHO:` chunk), reports a tool
//! call on `agent_output.txt`, asks for permission, writes that file in the
//! session cwd, and ends the turn. It advertises `_session/steering` unless run with
//! `--no-steering`; a steer during a prompt is echoed as a `STEERED:` chunk, other
//! steers (and those containing `[idle]`) are answered `promptRequired`.
//!
//! `--resume` advertises `session/resume`, `--load` advertises `session/load`
//! (which replays a `REPLAYED:` chunk), and `--fail-restore` refuses both. With
//! either, its thought chunk names its session and how it got it (`new`,
//! `resumed` or `loaded`).
//!
//! `--draft` also writes `agent_draft.txt` before asking for permission, so the
//! turn has edited the root while it waits.
//!
//! A prompt containing `[subagent]` runs a subagent as Claude Code's adapter
//! reports one (an `Agent` call `task-<turn>`, its inner calls `sub-<turn>-<n>`
//! and its text stamped with `parentToolUseId`): one inner call before the
//! permission, one after, and its call completes at the end. With `[background]` the call completes at once and
//! the subagent keeps working until the turn ends. Each turn ends with a usage update.
//!
//! It exits once its stdin closes or its parent goes away.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    AgentCapabilities, CancelNotification, ContentBlock, ContentChunk, Cost, InitializeRequest,
    InitializeResponse, LoadSessionRequest, LoadSessionResponse, Meta, NewSessionRequest,
    NewSessionResponse, PermissionOption, PermissionOptionKind, Plan, PlanEntry, PlanEntryPriority,
    PlanEntryStatus, PromptRequest, PromptResponse, RequestPermissionOutcome,
    RequestPermissionRequest, ResumeSessionRequest, ResumeSessionResponse, SessionCapabilities,
    SessionId, SessionNotification, SessionResumeCapabilities, SessionUpdate, StopReason, ToolCall,
    ToolCallLocation, ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields, ToolKind, UsageUpdate,
};
use agent_client_protocol::{Agent, Client, JsonRpcRequest, JsonRpcResponse, Result, Stdio};
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Default)]
struct State {
    cwd: Option<PathBuf>,
    /// The session and how it was set up, when it can be restored.
    session: Option<(SessionId, &'static str)>,
    turns: u32,
    prompting: u32,
    draft: bool,
}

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

fn text(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect()
}

fn chunk(text: impl Into<String>) -> SessionUpdate {
    SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::from(text.into())))
}

/// `_meta.claudeCode` as Claude Code's adapter sets it.
fn claude_code(tool: Option<&str>, parent: Option<&str>) -> Option<Meta> {
    let mut fields = serde_json::Map::new();
    if let Some(tool) = tool {
        fields.insert("toolName".into(), tool.into());
    }
    if let Some(parent) = parent {
        fields.insert("parentToolUseId".into(), parent.into());
    }
    json!({ "claudeCode": fields }).as_object().cloned()
}

/// The `n`th tool call of the subagent of turn `turn`, started and completed.
fn inner_call(turn: u32, n: u32) -> [SessionUpdate; 2] {
    let id = format!("sub-{turn}-{n}");
    let meta = claude_code(Some("Read"), Some(&format!("task-{turn}")));
    [
        SessionUpdate::ToolCall(
            ToolCall::new(id.clone(), format!("Read {id}.rs"))
                .kind(ToolKind::Read)
                .status(ToolCallStatus::InProgress)
                .meta(meta.clone()),
        ),
        SessionUpdate::ToolCallUpdate(
            ToolCallUpdate::new(
                id,
                ToolCallUpdateFields::new().status(ToolCallStatus::Completed),
            )
            .meta(meta),
        ),
    ]
}

/// A chunk of the subagent of turn `turn`.
fn sub_chunk(turn: u32, text: &str) -> ContentChunk {
    ContentChunk::new(text.into()).meta(claude_code(None, Some(&format!("task-{turn}"))))
}

/// The updates that start the subagent of turn `turn`, up to its first inner call.
fn subagent_started(turn: u32, background: bool) -> Vec<SessionUpdate> {
    let id = format!("task-{turn}");
    let mut input = json!({ "description": "Explore the code", "prompt": "look around" });
    if background {
        input["run_in_background"] = true.into();
    }
    let mut updates = vec![
        SessionUpdate::ToolCall(
            ToolCall::new(id.clone(), "Agent")
                .kind(ToolKind::Think)
                .status(ToolCallStatus::Pending)
                .meta(claude_code(Some("Agent"), None)),
        ),
        SessionUpdate::ToolCallUpdate(
            ToolCallUpdate::new(
                id,
                ToolCallUpdateFields::new()
                    .title("Explore the code")
                    .raw_input(input),
            )
            .meta(claude_code(Some("Agent"), None)),
        ),
    ];
    if background {
        updates.push(subagent_done(turn));
    }
    updates.push(SessionUpdate::AgentThoughtChunk(sub_chunk(
        turn,
        "sub thinking",
    )));
    updates.push(SessionUpdate::AgentMessageChunk(sub_chunk(
        turn,
        "SUB:looking",
    )));
    updates.extend(inner_call(turn, 1));
    updates
}

fn subagent_done(turn: u32) -> SessionUpdate {
    SessionUpdate::ToolCallUpdate(
        ToolCallUpdate::new(
            format!("task-{turn}"),
            ToolCallUpdateFields::new().status(ToolCallStatus::Completed),
        )
        .meta(claude_code(Some("Agent"), None)),
    )
}

async fn run_turn(
    cx: ConnectionTo<Client>,
    state: Arc<Mutex<State>>,
    request: PromptRequest,
) -> Result<StopReason> {
    let session = request.session_id.clone();
    let send = |update| cx.send_notification(SessionNotification::new(session.clone(), update));
    let prompt = text(&request.prompt);
    let (cwd, turn, thought, draft) = {
        let mut state = state.lock().unwrap();
        state.turns += 1;
        let thought = match &state.session {
            Some((id, how)) => format!("thinking in {id} ({how})"),
            None => "thinking".to_owned(),
        };
        let cwd = state.cwd.clone().unwrap_or_default();
        (cwd, state.turns, thought, state.draft)
    };
    let file = cwd.join("agent_output.txt");

    send(SessionUpdate::AgentThoughtChunk(ContentChunk::new(
        thought.into(),
    )))?;
    send(chunk(format!("ECHO:{prompt}")))?;
    send(chunk("\nworking on it"))?;
    let background = prompt.contains("[background]");
    let subagent = background || prompt.contains("[subagent]");
    if subagent {
        for update in subagent_started(turn, background) {
            send(update)?;
        }
    }
    send(SessionUpdate::Plan(Plan::new(vec![PlanEntry::new(
        "write the file",
        PlanEntryPriority::High,
        PlanEntryStatus::InProgress,
    )])))?;
    send(SessionUpdate::ToolCall(
        ToolCall::new("call-1", "Write agent_output.txt")
            .kind(ToolKind::Edit)
            .status(ToolCallStatus::Pending)
            .locations(vec![ToolCallLocation::new(file.clone()).line(1)]),
    ))?;

    if draft {
        std::fs::write(
            cwd.join("agent_draft.txt"),
            format!("draft on turn {turn}\n"),
        )
        .map_err(agent_client_protocol::Error::into_internal_error)?;
    }
    let permission = cx
        .send_request(RequestPermissionRequest::new(
            session.clone(),
            ToolCallUpdate::new(
                "call-1",
                ToolCallUpdateFields::new().title("Write agent_output.txt"),
            ),
            vec![
                PermissionOption::new("allow", "Allow", PermissionOptionKind::AllowOnce),
                PermissionOption::new("reject", "Reject", PermissionOptionKind::RejectOnce),
            ],
        ))
        .block_task()
        .await?;
    let outcome = match permission.outcome {
        RequestPermissionOutcome::Selected(selected) => selected.option_id.0.to_string(),
        _ => "cancelled".to_owned(),
    };
    send(chunk(format!("\nPERMISSION:{outcome}")))?;
    if subagent {
        for update in inner_call(turn, 2) {
            send(update)?;
        }
        send(SessionUpdate::AgentMessageChunk(sub_chunk(
            turn, "SUB:done",
        )))?;
        if !background {
            send(subagent_done(turn))?;
        }
        send(chunk("\nsubagent reported"))?;
    }

    std::fs::write(&file, format!("written by the agent on turn {turn}\n"))
        .map_err(agent_client_protocol::Error::into_internal_error)?;
    send(SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
        "call-1",
        ToolCallUpdateFields::new().status(ToolCallStatus::Completed),
    )))?;
    send(SessionUpdate::UsageUpdate(
        UsageUpdate::new(1000 * u64::from(turn), 200_000)
            .cost(Cost::new(0.25 * f64::from(turn), "USD")),
    ))?;
    Ok(StopReason::EndTurn)
}

#[tokio::main]
async fn main() {
    let parent = std::os::unix::process::parent_id();
    std::thread::spawn(move || {
        while std::os::unix::process::parent_id() == parent {
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        std::process::exit(0);
    });
    let flag = |name: &str| std::env::args().any(|arg| arg == name);
    let state = Arc::new(Mutex::new(State {
        draft: flag("--draft"),
        ..State::default()
    }));
    let steering = !flag("--no-steering");
    let (resume, load, fail_restore) = (flag("--resume"), flag("--load"), flag("--fail-restore"));
    let connected = Agent
        .v1()
        .name("fake-agent")
        .on_receive_request(
            async move |request: InitializeRequest, responder, _cx| {
                let mut sessions = SessionCapabilities::new();
                if resume {
                    sessions = sessions.resume(SessionResumeCapabilities::new());
                }
                let capabilities = AgentCapabilities::new()
                    .load_session(load)
                    .session_capabilities(sessions);
                let mut response = InitializeResponse::new(request.protocol_version)
                    .agent_capabilities(capabilities);
                if steering {
                    response = response.meta(
                        json!({ "steering": { "supported": true } })
                            .as_object()
                            .cloned(),
                    );
                }
                responder.respond(response)
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = state.clone();
                async move |request: NewSessionRequest, responder, _cx| {
                    let id = SessionId::new(format!("fake-session-{}", std::process::id()));
                    let mut state = state.lock().unwrap();
                    state.cwd = Some(request.cwd);
                    if resume || load {
                        state.session = Some((id.clone(), "new"));
                    }
                    responder.respond(NewSessionResponse::new(id))
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = state.clone();
                async move |request: ResumeSessionRequest, responder, _cx| {
                    if fail_restore {
                        return responder.respond_with_internal_error("no such session");
                    }
                    let mut state = state.lock().unwrap();
                    state.cwd = Some(request.cwd);
                    state.session = Some((request.session_id, "resumed"));
                    responder.respond(ResumeSessionResponse::new())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = state.clone();
                async move |request: LoadSessionRequest, responder, cx: ConnectionTo<Client>| {
                    if fail_restore {
                        return responder.respond_with_internal_error("no such session");
                    }
                    let id = request.session_id;
                    cx.send_notification(SessionNotification::new(
                        id.clone(),
                        chunk(format!("REPLAYED:{id}")),
                    ))?;
                    let mut state = state.lock().unwrap();
                    state.cwd = Some(request.cwd);
                    state.session = Some((id, "loaded"));
                    responder.respond(LoadSessionResponse::new())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = state.clone();
                async move |request: PromptRequest, responder, cx: ConnectionTo<Client>| {
                    let state = state.clone();
                    state.lock().unwrap().prompting += 1;
                    cx.clone().spawn(async move {
                        let stop = run_turn(cx, state.clone(), request).await;
                        state.lock().unwrap().prompting -= 1;
                        responder.respond(PromptResponse::new(stop?))
                    })
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = state.clone();
                async move |request: SteerRequest, responder, cx: ConnectionTo<Client>| {
                    let steered = text(&request.prompt);
                    if state.lock().unwrap().prompting == 0 || steered.contains("[idle]") {
                        return responder.respond(SteerResponse {
                            outcome: "promptRequired".into(),
                        });
                    }
                    responder.respond(SteerResponse {
                        outcome: "injected".into(),
                    })?;
                    cx.send_notification(SessionNotification::new(
                        request.session_id,
                        chunk(format!("\nSTEERED:{steered}")),
                    ))
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            async |_: CancelNotification, _cx| Ok(()),
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_to(Stdio::new())
        .await;
    std::process::exit(i32::from(connected.is_err()))
}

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

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    AgentCapabilities, CancelNotification, ContentBlock, ContentChunk, InitializeRequest,
    InitializeResponse, LoadSessionRequest, LoadSessionResponse, NewSessionRequest,
    NewSessionResponse, PermissionOption, PermissionOptionKind, Plan, PlanEntry, PlanEntryPriority,
    PlanEntryStatus, PromptRequest, PromptResponse, RequestPermissionOutcome,
    RequestPermissionRequest, ResumeSessionRequest, ResumeSessionResponse, SessionCapabilities,
    SessionId, SessionNotification, SessionResumeCapabilities, SessionUpdate, StopReason, ToolCall,
    ToolCallLocation, ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields, ToolKind,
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

    std::fs::write(&file, format!("written by the agent on turn {turn}\n"))
        .map_err(agent_client_protocol::Error::into_internal_error)?;
    send(SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
        "call-1",
        ToolCallUpdateFields::new().status(ToolCallStatus::Completed),
    )))?;
    Ok(StopReason::EndTurn)
}

#[tokio::main]
async fn main() -> Result<()> {
    let flag = |name: &str| std::env::args().any(|arg| arg == name);
    let state = Arc::new(Mutex::new(State {
        draft: flag("--draft"),
        ..State::default()
    }));
    let steering = !flag("--no-steering");
    let (resume, load, fail_restore) = (flag("--resume"), flag("--load"), flag("--fail-restore"));
    Agent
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
        .await
}

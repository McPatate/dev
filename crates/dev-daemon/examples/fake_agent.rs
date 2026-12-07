//! A scripted ACP agent for the daemon's integration tests.
//!
//! On each prompt it echoes the prompt back (`ECHO:` chunk), reports a tool
//! call on `agent_output.txt`, asks for permission, writes that file in the
//! session cwd, and ends the turn. It advertises `_session/steering` unless run with
//! `--no-steering`; a steer during a prompt is echoed as a `STEERED:` chunk, other
//! steers (and those containing `[idle]`) are answered `promptRequired`.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    AgentCapabilities, CancelNotification, ContentBlock, ContentChunk, InitializeRequest,
    InitializeResponse, NewSessionRequest, NewSessionResponse, PermissionOption,
    PermissionOptionKind, Plan, PlanEntry, PlanEntryPriority, PlanEntryStatus, PromptRequest,
    PromptResponse, RequestPermissionOutcome, RequestPermissionRequest, SessionId,
    SessionNotification, SessionUpdate, StopReason, ToolCall, ToolCallLocation, ToolCallStatus,
    ToolCallUpdate, ToolCallUpdateFields, ToolKind,
};
use agent_client_protocol::{Agent, Client, JsonRpcRequest, JsonRpcResponse, Result, Stdio};
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Default)]
struct State {
    cwd: Option<PathBuf>,
    turns: u32,
    prompting: u32,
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
    let (cwd, turn) = {
        let mut state = state.lock().unwrap();
        state.turns += 1;
        (state.cwd.clone().unwrap_or_default(), state.turns)
    };
    let file = cwd.join("agent_output.txt");

    send(SessionUpdate::AgentThoughtChunk(ContentChunk::new(
        "thinking".into(),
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
    let state = Arc::new(Mutex::new(State::default()));
    let steering = !std::env::args().any(|arg| arg == "--no-steering");
    Agent
        .v1()
        .name("fake-agent")
        .on_receive_request(
            async move |request: InitializeRequest, responder, _cx| {
                let mut response = InitializeResponse::new(request.protocol_version)
                    .agent_capabilities(AgentCapabilities::new());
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
                    state.lock().unwrap().cwd = Some(request.cwd);
                    responder.respond(NewSessionResponse::new(SessionId::new("fake-session")))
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

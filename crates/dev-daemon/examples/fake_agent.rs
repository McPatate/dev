//! A scripted ACP agent for the daemon's integration tests.
//!
//! On each prompt it echoes the prompt back (`ECHO:` chunk), reports a tool
//! call on `agent_output.txt`, asks for permission, writes that file in the
//! session cwd, and ends the turn. It advertises `_session/steering` unless run with
//! `--no-steering`; a steer during a prompt is echoed as a `STEERED:` chunk, and
//! then its `[tell …]` lines make their MCP calls as a prompt's do (see below);
//! other steers (and those containing `[idle]`) are answered `promptRequired`.
//!
//! `--prompt-steering` steers as agy does instead (it then does not advertise
//! `_session/steering`): a `session/prompt` while a prompt runs is refused at
//! once with agy's `-32603` error while the turn's permission waits; else it is
//! echoed as a `STEERED:` chunk and takes the turn over, the prompt it replaces
//! being answered `end_turn` at once and the turn's end answering it. One
//! containing `[early]` is answered `end_turn` at once instead, the turn going
//! on under the prompt it steered. A prompt containing `[linger]` waits up to
//! ten seconds for such a steer before it asks for its permission.
//!
//! `--resume` advertises `session/resume`, `--load` advertises `session/load`
//! (which replays a `REPLAYED:` chunk), and `--fail-restore` refuses both. With
//! either, its thought chunk names its session and how it got it (`new`,
//! `resumed` or `loaded`). `--fork` advertises `session/fork`, which makes a
//! session `fake-fork-<pid>` whose thought chunk says `forked from <source>`.
//!
//! `--fail-compact` makes its `/compact` fail, `--slow-compact` makes it take a
//! minute first.
//!
//! `--draft` also writes `agent_draft.txt` before asking for permission, so the
//! turn has edited the root while it waits.
//!
//! Once allowed, each prompt line `[write <path>] <text>` writes `<text>` to
//! `<path>` in the session cwd, `\n` standing for a newline, and each line
//! `[remove <path>]` removes that file, without a tool call (as a shell command
//! would). A line `[edit <path>] <text>` writes it with an `Edit` tool call
//! `edit-<turn>-<n>` of the main agent, `[subedit <path>] <text>` with one
//! `subedit-<turn>-<n>` of the subagent (see below), `n` counting both in order;
//! a line `[ask]` among them asks for a permission (`ask-<turn>`) and waits for it,
//! and a line `[perm <json>]` asks for the permission it describes (see [`ask`]),
//! answering a `PERM:<id>:<option>` chunk.
//!
//! A prompt containing `[subagent]` runs a subagent as Claude Code's adapter
//! reports one (an `Agent` call `task-<turn>`, its inner calls `sub-<turn>-<n>`
//! and its text stamped with `parentToolUseId`): one inner call before the
//! permission, one after, and its call completes at the end. With `[background]` the call completes at once and
//! the subagent keeps working until the turn ends. With `[pending]` the subagent's
//! first inner call stays in progress until the permission is answered, and the
//! main agent runs a `call-0` that completes while `call-1` waits for it. Each
//! turn ends with a usage update. A line `[start <id>]` starts an `Agent` call
//! `<id>` left running, a line `[under <id>]` makes a completed call `in-<id>`
//! of that subagent, before the permission.
//!
//! `--config` reports session options in its session responses: a `model`
//! (grouped choices haiku, sonnet, opus), an `effort` whose levels depend on
//! the model (none for haiku, `max` only for opus), a `mode` (default, plan)
//! and a boolean `fast`. It
//! takes `session/set_config_option` for listed values and refuses others;
//! each turn then starts with a `CONFIG:model=<m> effort=<e> sets=<n>` chunk,
//! `n` counting the options set so far, and a prompt containing `[switch]`
//! sets the effort to `high` itself, sending `config_option_update`.
//!
//! A prompt starting with `/compact` only compacts, as Claude Code's adapter
//! reports it: with `compaction_update`s and `compaction_summary_chunk`s to a
//! client that declares `session.compaction` (unless run with
//! `--legacy-compaction`), else as a `compact` tool call with the facts in
//! `rawOutput`; then a usage update with the size left. `[fail]` makes it fail,
//! `[whole]` sends the summary on the last update instead of in chunks, `[hold]`
//! asks for a permission once started, and `[dangle]` leaves it running.
//!
//! `--dirs` advertises `additionalDirectories`; each turn then starts with a
//! `PLACE:<cwd> <dir>,<dir>…` chunk naming the session's cwd and additional
//! directories.
//!
//! `--commands` sends `available_commands_update` after each session setup,
//! and again with one more command on a prompt containing `[commands]`.
//!
//! It keeps the MCP servers its last session request gave it: a prompt
//! containing `[mcp-servers]` gets them back as an `MCP_SERVERS:<json>` chunk.
//! It is also a client of the first stdio one: each prompt line
//! `[tell <to>] <text>` (with no mode, `[queue <to>] <text>` for queue mode,
//! `[draft <to>] <text>` for draft mode) calls its
//! `send_message`, `[list]` or `[list <workspace>]` its `list_sessions`, each
//! through a fresh server process (initialize, `tools/list`, `tools/call`),
//! before the permission; each answers a chunk `MCP_TOOLS:<names>` then
//! `MCP:<tool>:<text>` (`MCP_ERROR:<tool>:<text>` for a tool error).
//!
//! Its flags are also read from `$FAKE_AGENT_FLAGS`, split on spaces. It exits
//! once its stdin closes or its parent goes away.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use agent_client_protocol::v1::schema::{
    AgentCapabilities, AvailableCommand, AvailableCommandInput, AvailableCommandsUpdate,
    CancelNotification, CompactionStatus, CompactionSummaryChunk, CompactionUpdate,
    ConfigOptionUpdate, ContentBlock, ContentChunk, Cost, ForkSessionRequest, ForkSessionResponse,
    InitializeRequest, InitializeResponse, LoadSessionRequest, LoadSessionResponse, McpServer,
    Meta, NewSessionRequest, NewSessionResponse, PermissionOption, PermissionOptionKind, Plan,
    PlanEntry, PlanEntryPriority, PlanEntryStatus, PromptRequest, PromptResponse,
    RequestPermissionOutcome, RequestPermissionRequest, ResumeSessionRequest,
    ResumeSessionResponse, SessionAdditionalDirectoriesCapabilities, SessionCapabilities,
    SessionConfigOption, SessionConfigOptionCategory, SessionConfigSelectGroup,
    SessionConfigSelectOption, SessionForkCapabilities, SessionId, SessionNotification,
    SessionResumeCapabilities, SessionUpdate, SetSessionConfigOptionRequest,
    SetSessionConfigOptionResponse, StopReason, ToolCall, ToolCallContent, ToolCallLocation,
    ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields, ToolKind, UnstructuredCommandInput,
    UsageUpdate,
};
use agent_client_protocol::v1::{ConnectionTo, Responder};
use agent_client_protocol::{
    Agent, Client, ErrorCode, JsonRpcRequest, JsonRpcResponse, Result, Stdio,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Default)]
struct State {
    cwd: Option<PathBuf>,
    /// Whether it takes additional directories (`--dirs`), and those it was given.
    dirs: Option<Vec<PathBuf>>,
    /// The session and how it was set up, when it can be restored or was forked.
    session: Option<(SessionId, String)>,
    turns: u32,
    prompting: u32,
    draft: bool,
    /// Whether it reports session options (`--config`).
    config: bool,
    model: String,
    effort: String,
    mode: String,
    /// The `session/set_config_option` requests it took.
    sets: u32,
    /// The client takes the compaction updates.
    compaction: bool,
    /// Its compactions fail (`--fail-compact`), or take a minute (`--slow-compact`).
    fail_compact: bool,
    slow_compact: bool,
    /// The MCP servers the last session request gave.
    mcp: Vec<McpServer>,
    /// It steers by `session/prompt` (`--prompt-steering`).
    prompt_steering: bool,
    /// The turn's permission waits for its answer.
    asking: bool,
    /// The prompt the running turn answers once it ends, with `--prompt-steering`.
    responder: Option<Responder<PromptResponse>>,
    /// Wakes a `[linger]`ing turn once a prompt steered it.
    steered: Arc<tokio::sync::Notify>,
}

const EFFORTS: [(&str, &str); 4] = [
    ("low", "Low"),
    ("medium", "Medium"),
    ("high", "High"),
    ("max", "Max"),
];

/// The effort levels of `model`.
fn efforts(model: &str) -> &'static [(&'static str, &'static str)] {
    match model {
        "opus" => &EFFORTS,
        "sonnet" => &EFFORTS[..3],
        _ => &[],
    }
}

impl State {
    fn options(&self) -> Option<Vec<SessionConfigOption>> {
        if !self.config {
            return None;
        }
        let models = vec![
            SessionConfigSelectGroup::new(
                "fast",
                "Fast",
                vec![SessionConfigSelectOption::new("haiku", "Haiku")],
            ),
            SessionConfigSelectGroup::new(
                "smart",
                "Smart",
                vec![
                    SessionConfigSelectOption::new("sonnet", "Sonnet").description("Balanced"),
                    SessionConfigSelectOption::new("opus", "Opus"),
                ],
            ),
        ];
        let mut options = vec![
            SessionConfigOption::select("model", "Model", self.model.clone(), models)
                .category(SessionConfigOptionCategory::Model),
        ];
        let efforts = efforts(&self.model);
        if !efforts.is_empty() {
            let levels: Vec<_> = efforts
                .iter()
                .map(|(value, name)| SessionConfigSelectOption::new(*value, *name))
                .collect();
            options.push(
                SessionConfigOption::select("effort", "Effort", self.effort.clone(), levels)
                    .category(SessionConfigOptionCategory::ThoughtLevel),
            );
        }
        let modes = vec![
            SessionConfigSelectOption::new("default", "Default"),
            SessionConfigSelectOption::new("plan", "Plan"),
        ];
        options.push(
            SessionConfigOption::select("mode", "Mode", self.mode.clone(), modes)
                .category(SessionConfigOptionCategory::Mode),
        );
        options.push(SessionConfigOption::boolean("fast", "Fast mode", false));
        Some(options)
    }

    /// Sets option `id` to `value`, as the adapter does: a model switch keeps
    /// the effort if the new model has it, else falls back to `medium`.
    fn set(&mut self, id: &str, value: &str) -> std::result::Result<(), String> {
        let listed = |levels: &[(&str, &str)]| levels.iter().any(|(level, _)| *level == value);
        match id {
            "model" if ["haiku", "sonnet", "opus"].contains(&value) => {
                self.model = value.to_owned();
                if !efforts(value)
                    .iter()
                    .any(|(level, _)| *level == self.effort)
                {
                    self.effort = "medium".into();
                }
            }
            "effort" if listed(efforts(&self.model)) => self.effort = value.to_owned(),
            "mode" if ["default", "plan"].contains(&value) => self.mode = value.to_owned(),
            "model" | "effort" | "mode" => {
                return Err(format!("Invalid value for config option {id}: {value}"));
            }
            _ => return Err(format!("Unknown config option: {id}")),
        }
        self.sets += 1;
        Ok(())
    }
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

/// The slash commands it offers, one more once `changed`.
fn commands(changed: bool) -> SessionUpdate {
    let hinted = |name: &str, description: &str, hint: &str| {
        AvailableCommand::new(name, description).input(AvailableCommandInput::Unstructured(
            UnstructuredCommandInput::new(hint),
        ))
    };
    let mut commands = vec![
        hinted(
            "compact",
            "Clear conversation history but keep a summary in context",
            "<optional custom summarization instructions>",
        ),
        AvailableCommand::new("review", "Review a pull request"),
    ];
    if changed {
        commands.push(hinted("deploy", "", "<env>"));
    }
    SessionUpdate::AvailableCommandsUpdate(AvailableCommandsUpdate::new(commands))
}

/// Runs a `/compact` prompt; see the module docs.
async fn compact(
    cx: &ConnectionTo<Client>,
    session: &SessionId,
    id: String,
    prompt: &str,
    structured: bool,
) -> Result<()> {
    let send = |update| cx.send_notification(SessionNotification::new(session.clone(), update));
    let call = |fields: ToolCallUpdateFields| {
        SessionUpdate::ToolCallUpdate(
            ToolCallUpdate::new(id.clone(), fields).meta(claude_code(Some("compact"), None)),
        )
    };
    let status =
        |status| SessionUpdate::CompactionUpdate(CompactionUpdate::new(id.clone(), status));
    if structured {
        send(status(CompactionStatus::InProgress))?;
    } else {
        send(SessionUpdate::ToolCall(
            ToolCall::new(id.clone(), "Compact conversation")
                .kind(ToolKind::Think)
                .status(ToolCallStatus::InProgress)
                .meta(claude_code(Some("compact"), None)),
        ))?;
    }
    if prompt.contains("[hold]") {
        cx.send_request(RequestPermissionRequest::new(
            session.clone(),
            ToolCallUpdate::new(
                id.clone(),
                ToolCallUpdateFields::new().title("Compact conversation"),
            ),
            vec![PermissionOption::new(
                "allow",
                "Allow",
                PermissionOptionKind::AllowOnce,
            )],
        ))
        .block_task()
        .await?;
    }
    if prompt.contains("[dangle]") {
        return Ok(());
    }
    let error = "Conversation too long";
    if prompt.contains("[fail]") {
        return send(if structured {
            SessionUpdate::CompactionUpdate(
                CompactionUpdate::new(id.clone(), CompactionStatus::Failed).error(error),
            )
        } else {
            call(
                ToolCallUpdateFields::new()
                    .status(ToolCallStatus::Failed)
                    .content(vec![format!("Compaction failed: {error}").into()])
                    .raw_output(json!({ "error": error })),
            )
        });
    }
    if structured {
        let summary = "The user said hi.";
        if prompt.contains("[whole]") {
            send(SessionUpdate::CompactionUpdate(
                CompactionUpdate::new(id.clone(), CompactionStatus::Completed)
                    .summary(vec![summary.into()]),
            ))?;
        } else {
            for piece in ["The user ", "said hi."] {
                send(SessionUpdate::CompactionSummaryChunk(
                    CompactionSummaryChunk::new(id.clone(), piece.into()),
                ))?;
            }
            send(status(CompactionStatus::Completed))?;
        }
        send(status(CompactionStatus::Completed))?;
        send(SessionUpdate::UsageUpdate(UsageUpdate::new(300, 200_000)))
    } else {
        send(call(
            ToolCallUpdateFields::new().status(ToolCallStatus::Completed),
        ))?;
        send(call(ToolCallUpdateFields::new().raw_output(json!({
            "trigger": "manual", "preTokens": 412_000, "postTokens": 38_000, "durationMs": 1500,
        }))))?;
        send(SessionUpdate::UsageUpdate(UsageUpdate::new(
            38_000, 200_000,
        )))
    }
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

/// The updates that start the subagent of turn `turn`, up to its first inner
/// call, which is left in progress if `pending`.
fn subagent_started(turn: u32, background: bool, pending: bool) -> Vec<SessionUpdate> {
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
    let [start, done] = inner_call(turn, 1);
    updates.push(start);
    if !pending {
        updates.push(done);
    }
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
    if prompt.starts_with("/compact") {
        let (turn, structured, fail, slow) = {
            let mut state = state.lock().unwrap();
            state.turns += 1;
            (
                state.turns,
                state.compaction,
                state.fail_compact,
                state.slow_compact,
            )
        };
        if slow {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        }
        let prompt = if fail {
            format!("{prompt} [fail]")
        } else {
            prompt
        };
        compact(
            &cx,
            &session,
            format!("compact-{turn}"),
            &prompt,
            structured,
        )
        .await?;
        return Ok(StopReason::EndTurn);
    }
    if prompt.contains("[commands]") {
        send(commands(true))?;
    }
    let (cwd, turn, thought, draft, config, place) = {
        let mut state = state.lock().unwrap();
        state.turns += 1;
        let thought = match &state.session {
            Some((id, how)) => format!("thinking in {id} ({how})"),
            None => "thinking".to_owned(),
        };
        let cwd = state.cwd.clone().unwrap_or_default();
        let place = state.dirs.as_ref().map(|dirs| {
            let dirs: Vec<String> = dirs.iter().map(|d| d.display().to_string()).collect();
            format!("PLACE:{} {}", cwd.display(), dirs.join(","))
        });
        let config = state.config.then(|| {
            format!(
                "CONFIG:model={} effort={} sets={}",
                state.model, state.effort, state.sets
            )
        });
        (cwd, state.turns, thought, state.draft, config, place)
    };
    let file = cwd.join("agent_output.txt");

    send(SessionUpdate::AgentThoughtChunk(ContentChunk::new(
        thought.into(),
    )))?;
    if let Some(config) = config {
        send(chunk(config))?;
    }
    if let Some(place) = place {
        send(chunk(place))?;
    }
    send(chunk(format!("ECHO:{prompt}")))?;
    for block in &request.prompt {
        if let ContentBlock::Image(image) = block {
            if prompt.contains("[show-image]") {
                let path = cwd.join("preview.png");
                use base64::Engine;
                std::fs::write(
                    &path,
                    base64::engine::general_purpose::STANDARD
                        .decode(&image.data)
                        .unwrap(),
                )
                .unwrap();
                send(SessionUpdate::ToolCall(
                    ToolCall::new("view", "View Image")
                        .name("view_image".to_string())
                        .kind(ToolKind::Read)
                        .status(ToolCallStatus::Completed)
                        .raw_input(serde_json::json!({"path":path}))
                        .locations(vec![ToolCallLocation::new(path)]),
                ))?;
                send(SessionUpdate::AgentMessageChunk(ContentChunk::new(
                    block.clone(),
                )))?;
                send(SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                    "preview",
                    ToolCallUpdateFields::new().content(vec![ToolCallContent::from(block.clone())]),
                )))?;
            }
            send(chunk(format!(
                "IMAGE:{}:{}",
                image.mime_type,
                image.data.len()
            )))?;
        }
    }
    send(chunk("\nworking on it"))?;
    if prompt.contains("[switch]") {
        let options = {
            let mut state = state.lock().unwrap();
            state.effort = "high".into();
            state.options().unwrap_or_default()
        };
        send(SessionUpdate::ConfigOptionUpdate(ConfigOptionUpdate::new(
            options,
        )))?;
    }
    let background = prompt.contains("[background]");
    let pending = prompt.contains("[pending]");
    let subagent = background || prompt.contains("[subagent]");
    if subagent {
        for update in subagent_started(turn, background, pending) {
            send(update)?;
        }
    }
    if prompt.contains("[orphan]") {
        send(SessionUpdate::ToolCall(
            ToolCall::new("ghost-call", "echo hi")
                .kind(ToolKind::Execute)
                .status(ToolCallStatus::Completed)
                .meta(claude_code(Some("Bash"), Some("ghost-1"))),
        ))?;
    }
    for line in prompt.lines() {
        let Some((what, id)) = line
            .strip_prefix('[')
            .and_then(|line| line.strip_suffix(']')?.split_once(' '))
        else {
            continue;
        };
        // A command left running in the background, as Claude Code's adapter
        // tells it to a client that shows terminals, and its end.
        let terminal = |key: &str| json!({ key: { "terminal_id": id } }).as_object().cloned();
        match what {
            "bg" => {
                send(SessionUpdate::ToolCall(
                    ToolCall::new(id.to_owned(), format!("sleep {id}"))
                        .kind(ToolKind::Execute)
                        .status(ToolCallStatus::InProgress)
                        .meta(terminal("terminal_info")),
                ))?;
                let fields = ToolCallUpdateFields::new().status(ToolCallStatus::Completed);
                send(SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                    id.to_owned(),
                    fields,
                )))?;
                continue;
            }
            "exit" => {
                send(SessionUpdate::ToolCallUpdate(
                    ToolCallUpdate::new(id.to_owned(), ToolCallUpdateFields::new())
                        .meta(terminal("terminal_exit")),
                ))?;
                continue;
            }
            _ => {}
        }
        let call = match what {
            "start" => ToolCall::new(id.to_owned(), "Agent")
                .kind(ToolKind::Think)
                .status(ToolCallStatus::InProgress)
                .meta(claude_code(Some("Agent"), None)),
            "under" => ToolCall::new(format!("in-{id}"), "echo hi")
                .kind(ToolKind::Execute)
                .status(ToolCallStatus::Completed)
                .meta(claude_code(Some("Bash"), Some(id))),
            _ => continue,
        };
        send(SessionUpdate::ToolCall(call))?;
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
    if pending {
        send(SessionUpdate::ToolCall(
            ToolCall::new("call-0", "Check the build")
                .kind(ToolKind::Execute)
                .status(ToolCallStatus::InProgress),
        ))?;
        send(SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
            "call-0",
            ToolCallUpdateFields::new().status(ToolCallStatus::Completed),
        )))?;
    }

    if prompt.contains("[mcp-servers]") {
        let servers = serde_json::to_string(&state.lock().unwrap().mcp).unwrap_or_default();
        send(chunk(format!("\nMCP_SERVERS:{servers}")))?;
    }
    for line in prompt.lines() {
        let Some((tool, arguments)) = mcp_call(line) else {
            continue;
        };
        let server = state.lock().unwrap().mcp.first().cloned();
        let answer = tokio::task::spawn_blocking(move || mcp(server, &tool, arguments))
            .await
            .unwrap_or_else(|error| vec![format!("MCP_ERROR:{error}")]);
        for text in answer {
            send(chunk(format!("\n{text}")))?;
        }
    }
    if draft {
        std::fs::write(
            cwd.join("agent_draft.txt"),
            format!("draft on turn {turn}\n"),
        )
        .map_err(agent_client_protocol::Error::into_internal_error)?;
    }
    if prompt.contains("[linger]") {
        let steered = state.lock().unwrap().steered.clone();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(10), steered.notified()).await;
    }
    state.lock().unwrap().asking = true;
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
        .await;
    state.lock().unwrap().asking = false;
    let permission = permission?;
    let outcome = match permission.outcome {
        RequestPermissionOutcome::Selected(selected) => selected.option_id.0.to_string(),
        _ => "cancelled".to_owned(),
    };
    send(chunk(format!("\nPERMISSION:{outcome}")))?;
    if subagent {
        if pending {
            let [_, done] = inner_call(turn, 1);
            send(done)?;
        }
        for update in inner_call(turn, 2) {
            send(update)?;
        }
    }
    edit_calls(&cx, &session, &cwd, turn, &prompt).await?;
    if subagent {
        send(SessionUpdate::AgentMessageChunk(sub_chunk(
            turn, "SUB:done",
        )))?;
        if !background {
            send(subagent_done(turn))?;
        }
        send(chunk("\nsubagent reported"))?;
    }

    edit(&cwd, &prompt).map_err(agent_client_protocol::Error::into_internal_error)?;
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

/// Makes the `[edit …]` and `[subedit …]` edits of `prompt` in `cwd`, each with an
/// `Edit` tool call as Claude Code's adapter reports one: the main agent's names
/// its file from the start, the subagent's (stamped with the subagent of turn
/// `turn`) once its input streamed in. Each call completes once the file is
/// written and is followed by the update of the `PostToolUse` hook. A line
/// `[agyedit …]` makes its edit as agy reports one (see [`agy_edit`]), one
/// `[shell …]` with a shell command naming no file. A line `[ask]` between
/// them waits for a permission to go on.
async fn edit_calls(
    cx: &ConnectionTo<Client>,
    session: &SessionId,
    cwd: &Path,
    turn: u32,
    prompt: &str,
) -> Result<()> {
    let send = |update| cx.send_notification(SessionNotification::new(session.clone(), update));
    let mut n = 0;
    for line in prompt.lines() {
        if let Some(spec) = line
            .strip_prefix("[perm ")
            .and_then(|r| r.strip_suffix(']'))
        {
            let answer = ask(cx, session, spec).await?;
            send(chunk(format!("\nPERM:{answer}")))?;
            continue;
        }
        if line == "[question]" {
            use agent_client_protocol::v1::schema::CreateElicitationRequest;
            let request: CreateElicitationRequest = serde_json::from_value(serde_json::json!({
                "sessionId":session, "mode":"form", "message":"Choose a colour",
                "requestedSchema":{"type":"object","properties":{
                    "question_0":{"type":"string","oneOf":[{"const":"peach","title":"Peach"},{"const":"mint","title":"Mint"}]},
                    "question_0_custom":{"type":"string","title":"Other"}
                }}
            })).map_err(agent_client_protocol::Error::into_internal_error)?;
            let response = cx.send_request(request).block_task().await?;
            send(chunk(format!("ANSWER:{}", serde_json::json!(response))))?;
            continue;
        }
        if line == "[ask]" {
            let ask = ToolCallUpdate::new(
                format!("ask-{turn}"),
                ToolCallUpdateFields::new().title("Go on"),
            );
            let allow = PermissionOption::new("allow", "Allow", PermissionOptionKind::AllowOnce);
            cx.send_request(RequestPermissionRequest::new(
                session.clone(),
                ask,
                vec![allow],
            ))
            .block_task()
            .await?;
            continue;
        }
        if let Some(rest) = line.strip_prefix("[agyedit ")
            && let Some((path, text)) = rest.split_once("] ")
        {
            n += 1;
            agy_edit(cx, session, cwd, &format!("agy-{turn}-{n}"), path, text)?;
            continue;
        }
        if let Some(rest) = line.strip_prefix("[shell ")
            && let Some((path, text)) = rest.split_once("] ")
        {
            n += 1;
            let id = format!("shell-{turn}-{n}");
            let call = ToolCall::new(id.clone(), format!("echo > {path}"))
                .kind(ToolKind::Execute)
                .status(ToolCallStatus::InProgress)
                .meta(claude_code(Some("Bash"), None));
            send(SessionUpdate::ToolCall(call))?;
            std::fs::write(cwd.join(path), text.replace("\\n", "\n"))
                .map_err(agent_client_protocol::Error::into_internal_error)?;
            let done = ToolCallUpdateFields::new().status(ToolCallStatus::Completed);
            send(SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(id, done)))?;
            continue;
        }
        let (sub, rest) = match line.strip_prefix("[edit ") {
            Some(rest) => (false, rest),
            None => match line.strip_prefix("[subedit ") {
                Some(rest) => (true, rest),
                None => continue,
            },
        };
        let Some((path, text)) = rest.split_once("] ") else {
            continue;
        };
        n += 1;
        let (id, parent) = if sub {
            (format!("subedit-{turn}-{n}"), Some(format!("task-{turn}")))
        } else {
            (format!("edit-{turn}-{n}"), None)
        };
        let meta = claude_code(Some("Edit"), parent.as_deref());
        let file = cwd.join(path);
        let title = format!("Edit {path}");
        let location = || vec![ToolCallLocation::new(file.clone())];
        let call = ToolCall::new(id.clone(), if sub { "Edit" } else { title.as_str() })
            .kind(ToolKind::Edit)
            .status(ToolCallStatus::Pending)
            .meta(meta.clone());
        if sub {
            send(SessionUpdate::ToolCall(call))?;
            send(SessionUpdate::ToolCallUpdate(
                ToolCallUpdate::new(
                    id.clone(),
                    ToolCallUpdateFields::new()
                        .title(title)
                        .locations(location()),
                )
                .meta(meta.clone()),
            ))?;
        } else {
            send(SessionUpdate::ToolCall(call.locations(location())))?;
        }
        std::fs::write(&file, text.replace("\\n", "\n"))
            .map_err(agent_client_protocol::Error::into_internal_error)?;
        let done = ToolCallUpdateFields::new().status(ToolCallStatus::Completed);
        send(SessionUpdate::ToolCallUpdate(
            ToolCallUpdate::new(id.clone(), done).meta(meta.clone()),
        ))?;
        let hook = ToolCallUpdateFields::new().locations(vec![ToolCallLocation::new(file).line(1)]);
        send(SessionUpdate::ToolCallUpdate(
            ToolCallUpdate::new(id, hook).meta(meta),
        ))?;
    }
    Ok(())
}

/// Writes `text` to `path` (under `cwd`) with a `write_file` tool call as agy
/// reports one: no `_meta`, `kind: edit`, the path in `locations` (resolved in
/// the `pending` update) and in `rawInput.Path`, each update repeating it all.
fn agy_edit(
    cx: &ConnectionTo<Client>,
    session: &SessionId,
    cwd: &Path,
    id: &str,
    path: &str,
    text: &str,
) -> Result<()> {
    let send = |update| cx.send_notification(SessionNotification::new(session.clone(), update));
    let file = cwd.join(path);
    let resolved = file
        .parent()
        .and_then(|dir| dir.canonicalize().ok())
        .map_or_else(|| file.clone(), |dir| dir.join(path));
    let input = json!({ "Content": text, "Path": file });
    let fields = |status, at: &Path| {
        ToolCallUpdateFields::new()
            .status(status)
            .kind(ToolKind::Edit)
            .title(format!("File {path}"))
            .locations(vec![ToolCallLocation::new(at.to_path_buf())])
            .raw_input(input.clone())
    };
    send(SessionUpdate::ToolCall(
        ToolCall::new(id.to_owned(), format!("File {path}"))
            .kind(ToolKind::Edit)
            .status(ToolCallStatus::InProgress)
            .locations(vec![ToolCallLocation::new(file.clone())])
            .raw_input(input.clone()),
    ))?;
    send(SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
        id.to_owned(),
        fields(ToolCallStatus::Pending, &resolved),
    )))?;
    send(SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
        id.to_owned(),
        fields(ToolCallStatus::InProgress, &file),
    )))?;
    std::fs::write(&file, text.replace("\\n", "\n"))
        .map_err(agent_client_protocol::Error::into_internal_error)?;
    send(SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
        id.to_owned(),
        fields(ToolCallStatus::Completed, &file),
    )))?;
    Ok(())
}

/// The MCP tool call a prompt line asks for, with its arguments.
fn mcp_call(line: &str) -> Option<(String, serde_json::Value)> {
    if line == "[list]" {
        return Some(("list_sessions".into(), json!({})));
    }
    if let Some(workspace) = line
        .strip_prefix("[list ")
        .and_then(|r| r.strip_suffix(']'))
    {
        return Some(("list_sessions".into(), json!({ "workspace": workspace })));
    }
    for (prefix, mode) in [
        ("[tell ", None),
        ("[queue ", Some("queue")),
        ("[draft ", Some("draft")),
    ] {
        if let Some((to, text)) = line.strip_prefix(prefix).and_then(|r| r.split_once("] ")) {
            let mut arguments = json!({ "to": to, "message": text.replace("\\n", "\n") });
            if let Some(mode) = mode {
                arguments["mode"] = mode.into();
            }
            return Some(("send_message".into(), arguments));
        }
    }
    None
}

/// Calls `tool` of the stdio MCP `server` with `arguments` in a process of its
/// own; the chunks telling what it answered.
fn mcp(server: Option<McpServer>, tool: &str, arguments: serde_json::Value) -> Vec<String> {
    use std::io::{BufRead, BufReader, Write};
    let Some(McpServer::Stdio(server)) = server else {
        return vec![format!("MCP_ERROR:{tool}:no stdio MCP server")];
    };
    let child = std::process::Command::new(&server.command)
        .args(&server.args)
        .envs(server.env.iter().map(|e| (e.name.clone(), e.value.clone())))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn();
    let mut child = match child {
        Ok(child) => child,
        Err(error) => return vec![format!("MCP_ERROR:{tool}:{error}")],
    };
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut exchange = |message: serde_json::Value, answered: bool| {
        writeln!(stdin, "{message}").ok()?;
        if !answered {
            return Some(serde_json::Value::Null);
        }
        let mut line = String::new();
        stdout.read_line(&mut line).ok()?;
        serde_json::from_str::<serde_json::Value>(&line).ok()
    };
    let initialize = json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": { "name": "fake-agent", "version": "0" },
        },
    });
    let mut chunks = Vec::new();
    let initialized = exchange(initialize, true);
    let version = initialized
        .as_ref()
        .and_then(|i| i["result"]["protocolVersion"].as_str().map(str::to_owned));
    if version.is_none() {
        chunks.push(format!(
            "MCP_ERROR:{tool}:no initialize result: {initialized:?}"
        ));
    }
    exchange(
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        false,
    );
    let listed = exchange(
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
        true,
    );
    let names: Vec<String> = listed
        .as_ref()
        .and_then(|l| l["result"]["tools"].as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|t| t["name"].as_str().map(str::to_owned))
        .collect();
    chunks.push(format!("MCP_TOOLS:{}", names.join(",")));
    let call = json!({
        "jsonrpc": "2.0", "id": 3, "method": "tools/call",
        "params": { "name": tool, "arguments": arguments },
    });
    let called = exchange(call, true).unwrap_or_default();
    let result = &called["result"];
    let text = result["content"][0]["text"].as_str().unwrap_or_default();
    let tag = if result["isError"] == true {
        "MCP_ERROR"
    } else {
        "MCP"
    };
    chunks.push(format!("{tag}:{tool}:{}", text.replace('\n', " | ")));
    drop(stdin);
    let _ = child.wait();
    chunks
}

/// Asks for the permission a `[perm <json>]` line describes: `id`, `tool` (as
/// Claude Code's adapter names it in `_meta`), `kind`, `input` (its raw
/// input), `content` (a text), `locations` and the kinds of its `options` (ids
/// `once`, `always`, `reject`, unless `ids` maps a kind to another); answers
/// `<id>:<option id or cancelled>`.
async fn ask(cx: &ConnectionTo<Client>, session: &SessionId, spec: &str) -> Result<String> {
    let spec: serde_json::Value =
        serde_json::from_str(spec).map_err(agent_client_protocol::Error::into_internal_error)?;
    let id = spec["id"].as_str().unwrap_or("perm").to_owned();
    let mut fields = ToolCallUpdateFields::new().title(format!("Permission {id}"));
    if let Some(input) = spec.get("input") {
        fields = fields.raw_input(input.clone());
    }
    if let Some(text) = spec["content"].as_str() {
        fields = fields.content(vec![ToolCallContent::from(text.to_owned())]);
    }
    match spec["kind"].as_str() {
        Some("execute") => fields = fields.kind(ToolKind::Execute),
        Some("edit") => fields = fields.kind(ToolKind::Edit),
        Some(_) => fields = fields.kind(ToolKind::Other),
        None => {}
    }
    if let Some(locations) = spec["locations"].as_array() {
        let locations: Vec<ToolCallLocation> = locations
            .iter()
            .filter_map(|l| l.as_str())
            .map(ToolCallLocation::new)
            .collect();
        fields = fields.locations(locations);
    }
    let mut call = ToolCallUpdate::new(id.clone(), fields);
    if let Some(tool) = spec["tool"].as_str() {
        call = call.meta(claude_code(Some(tool), None));
    }
    let id_of =
        |kind: &str, default: &str| spec["ids"][kind].as_str().unwrap_or(default).to_owned();
    let options = spec["options"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|kind| match kind.as_str()? {
            "allow_once" => Some(PermissionOption::new(
                id_of("allow_once", "once"),
                "Allow",
                PermissionOptionKind::AllowOnce,
            )),
            "allow_always" => Some(PermissionOption::new(
                id_of("allow_always", "always"),
                "Always allow",
                PermissionOptionKind::AllowAlways,
            )),
            "reject_once" => Some(PermissionOption::new(
                id_of("reject_once", "reject"),
                "Reject",
                PermissionOptionKind::RejectOnce,
            )),
            _ => None,
        })
        .collect();
    let response = cx
        .send_request(RequestPermissionRequest::new(
            session.clone(),
            call,
            options,
        ))
        .block_task()
        .await?;
    let outcome = match response.outcome {
        RequestPermissionOutcome::Selected(selected) => selected.option_id.0.to_string(),
        _ => "cancelled".to_owned(),
    };
    Ok(format!("{id}:{outcome}"))
}

/// A `session/prompt` while one runs, with `--prompt-steering` (see the
/// module docs); `asking` when the turn's permission waits.
fn prompt_steer(
    cx: &ConnectionTo<Client>,
    state: &Arc<Mutex<State>>,
    request: PromptRequest,
    responder: Responder<PromptResponse>,
    asking: bool,
) -> Result<()> {
    if asking {
        let message = format!(
            "Can't add this prompt to session {}: the running prompt is waiting for a \
             permission or question answer; answer it or send session/cancel, then send \
             this prompt again",
            request.session_id
        );
        return responder.respond_with_error(agent_client_protocol::Error::new(-32603, message));
    }
    let steered = text(&request.prompt);
    // Answered before the steered output, as agy answers the prompt it replaces.
    let answered_now = {
        let mut state = state.lock().unwrap();
        state.steered.notify_one();
        if steered.contains("[early]") {
            Some(responder)
        } else {
            state.responder.replace(responder)
        }
    };
    if let Some(answered) = answered_now {
        answered.respond(PromptResponse::new(StopReason::EndTurn))?;
    }
    cx.send_notification(SessionNotification::new(
        request.session_id,
        chunk(format!("\nSTEERED:{steered}")),
    ))
}

/// Makes the `[write …]` and `[remove …]` edits of `prompt` in `cwd`.
fn edit(cwd: &Path, prompt: &str) -> std::io::Result<()> {
    for line in prompt.lines() {
        if let Some(rest) = line.strip_prefix("[write ")
            && let Some((path, text)) = rest.split_once("] ")
        {
            std::fs::write(cwd.join(path), text.replace("\\n", "\n"))?;
        } else if let Some(path) = line
            .strip_prefix("[remove ")
            .and_then(|r| r.strip_suffix(']'))
        {
            std::fs::remove_file(cwd.join(path))?;
        }
    }
    Ok(())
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
    let flags = std::env::var("FAKE_AGENT_FLAGS").unwrap_or_default();
    let flag = |name: &str| {
        std::env::args().any(|arg| arg == name) || flags.split(' ').any(|arg| arg == name)
    };
    let state = Arc::new(Mutex::new(State {
        draft: flag("--draft"),
        fail_compact: flag("--fail-compact"),
        slow_compact: flag("--slow-compact"),
        config: flag("--config"),
        dirs: flag("--dirs").then(Vec::new),
        model: "sonnet".into(),
        effort: "medium".into(),
        mode: "default".into(),
        prompt_steering: flag("--prompt-steering"),
        ..State::default()
    }));
    let steering = !flag("--no-steering") && !flag("--prompt-steering");
    let (resume, load, fail_restore) = (flag("--resume"), flag("--load"), flag("--fail-restore"));
    let fork = flag("--fork");
    let dirs = flag("--dirs");
    let (legacy_compaction, with_commands) = (flag("--legacy-compaction"), flag("--commands"));
    let fail_start = flag("--fail-start");
    let session_set_up = move |cx: &ConnectionTo<Client>, id: SessionId| {
        if with_commands {
            cx.send_notification(SessionNotification::new(id, commands(false)))?;
        }
        Ok(())
    };
    let connected = Agent
        .v1()
        .name("fake-agent")
        .on_receive_request(
            {
                let state = state.clone();
                async move |request: InitializeRequest, responder, _cx| {
                    let session = request.client_capabilities.session.as_ref();
                    state.lock().unwrap().compaction = !legacy_compaction
                        && session.is_some_and(|session| session.compaction.is_some());
                    let mut sessions = SessionCapabilities::new();
                    if resume {
                        sessions = sessions.resume(SessionResumeCapabilities::new());
                    }
                    if fork {
                        sessions = sessions.fork(SessionForkCapabilities::new());
                    }
                    if dirs {
                        sessions =
                            sessions.additional_directories(
                                SessionAdditionalDirectoriesCapabilities::new(),
                            );
                    }
                    let capabilities = AgentCapabilities::new()
                        .prompt_capabilities(
                            agent_client_protocol::v1::schema::PromptCapabilities::new()
                                .image(true),
                        )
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
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = state.clone();
                async move |request: NewSessionRequest, responder, cx: ConnectionTo<Client>| {
                    if fail_start {
                        eprintln!("fake-agent: not logged in");
                        return responder.respond_with_error(
                            agent_client_protocol::Error::new(-32000, "Authentication required")
                                .data(
                                    json!({ "authMethods": [{ "id": "login", "name": "Log in" }] }),
                                ),
                        );
                    }
                    let id = SessionId::new(format!("fake-session-{}", std::process::id()));
                    let options = {
                        let mut state = state.lock().unwrap();
                        state.cwd = Some(request.cwd);
                        state.mcp = request.mcp_servers;
                        if state.dirs.is_some() {
                            state.dirs = Some(request.additional_directories);
                        }
                        if resume || load {
                            state.session = Some((id.clone(), "new".into()));
                        }
                        state.options()
                    };
                    responder
                        .respond(NewSessionResponse::new(id.clone()).config_options(options))?;
                    session_set_up(&cx, id)
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = state.clone();
                async move |request: ResumeSessionRequest, responder, cx: ConnectionTo<Client>| {
                    if fail_restore {
                        return responder.respond_with_internal_error("no such session");
                    }
                    let id = request.session_id;
                    let options = {
                        let mut state = state.lock().unwrap();
                        state.cwd = Some(request.cwd);
                        state.mcp = request.mcp_servers;
                        if state.dirs.is_some() {
                            state.dirs = Some(request.additional_directories);
                        }
                        state.session = Some((id.clone(), "resumed".into()));
                        state.options()
                    };
                    responder.respond(ResumeSessionResponse::new().config_options(options))?;
                    session_set_up(&cx, id)
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = state.clone();
                async move |request: ForkSessionRequest, responder, cx: ConnectionTo<Client>| {
                    let id = SessionId::new(format!("fake-fork-{}", std::process::id()));
                    let options = {
                        let mut state = state.lock().unwrap();
                        state.cwd = Some(request.cwd);
                        state.mcp = request.mcp_servers;
                        if state.dirs.is_some() {
                            state.dirs = Some(request.additional_directories);
                        }
                        let how = format!("forked from {}", request.session_id);
                        state.session = Some((id.clone(), how));
                        state.options()
                    };
                    responder
                        .respond(ForkSessionResponse::new(id.clone()).config_options(options))?;
                    session_set_up(&cx, id)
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
                    let options = {
                        let mut state = state.lock().unwrap();
                        state.cwd = Some(request.cwd);
                        state.mcp = request.mcp_servers;
                        if state.dirs.is_some() {
                            state.dirs = Some(request.additional_directories);
                        }
                        state.session = Some((id.clone(), "loaded".into()));
                        state.options()
                    };
                    responder.respond(LoadSessionResponse::new().config_options(options))?;
                    session_set_up(&cx, id)
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = state.clone();
                async move |request: PromptRequest, responder, cx: ConnectionTo<Client>| {
                    let state = state.clone();
                    let takes_over = {
                        let mut state = state.lock().unwrap();
                        if state.prompt_steering && state.prompting > 0 {
                            Some(state.asking)
                        } else {
                            state.prompting += 1;
                            None
                        }
                    };
                    if let Some(asking) = takes_over {
                        return prompt_steer(&cx, &state, request, responder, asking);
                    }
                    let mut responder = Some(responder);
                    if state.lock().unwrap().prompt_steering {
                        state.lock().unwrap().responder = responder.take();
                    }
                    cx.clone().spawn(async move {
                        let stop = run_turn(cx, state.clone(), request).await;
                        let responder = {
                            let mut state = state.lock().unwrap();
                            state.prompting -= 1;
                            responder.or_else(|| state.responder.take())
                        };
                        match responder {
                            Some(responder) => responder.respond(PromptResponse::new(stop?)),
                            None => Ok(()),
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
                        request.session_id.clone(),
                        chunk(format!("\nSTEERED:{steered}")),
                    ))?;
                    // Answered first: a call may steer this agent again meanwhile.
                    let calls: Vec<_> = steered.lines().filter_map(mcp_call).collect();
                    if calls.is_empty() {
                        return Ok(());
                    }
                    let server = state.lock().unwrap().mcp.first().cloned();
                    let session_id = request.session_id;
                    cx.clone().spawn(async move {
                        for (tool, arguments) in calls {
                            let server = server.clone();
                            let answer =
                                tokio::task::spawn_blocking(move || mcp(server, &tool, arguments))
                                    .await
                                    .unwrap_or_else(|error| vec![format!("MCP_ERROR:{error}")]);
                            for text in answer {
                                cx.send_notification(SessionNotification::new(
                                    session_id.clone(),
                                    chunk(format!("\n{text}")),
                                ))?;
                            }
                        }
                        Ok(())
                    })
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = state.clone();
                async move |request: SetSessionConfigOptionRequest, responder, _cx| {
                    let mut state = state.lock().unwrap();
                    let value = request.value.as_value_id().map(|value| value.0.to_string());
                    let set = match &value {
                        Some(value) => state.set(&request.config_id.0, value),
                        None => Err(format!("{} takes a string value", request.config_id.0)),
                    };
                    match set {
                        Ok(()) => responder.respond(SetSessionConfigOptionResponse::new(
                            state.options().unwrap_or_default(),
                        )),
                        Err(message) => responder.respond_with_error(
                            agent_client_protocol::Error::new(ErrorCode::INVALID_PARAMS, message),
                        ),
                    }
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

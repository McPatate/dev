//! pi's RPC session events as ACP session updates.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use agent_client_protocol::v1::schema::{
    CompactionStatus, CompactionUpdate, ContentBlock, ContentChunk, SessionUpdate, ToolCall,
    ToolCallContent, ToolCallLocation, ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields,
    ToolKind,
};
use serde_json::Value;

/// Translates the events of one pi session, remembering what a later event needs.
pub struct Translator {
    cwd: PathBuf,
    /// Tool calls already reported with `tool_call`.
    announced: HashSet<String>,
    compactions: u32,
    /// Whether the client takes `compaction_update`s.
    compaction: bool,
    /// The last assistant message's `stopReason` and `errorMessage`.
    pub stop: Option<(String, Option<String>)>,
}

impl Translator {
    pub fn new(cwd: PathBuf, compaction: bool) -> Self {
        Self {
            cwd,
            announced: HashSet::new(),
            compactions: 0,
            compaction,
            stop: None,
        }
    }

    pub fn event(&mut self, event: &Value) -> Vec<SessionUpdate> {
        match event["type"].as_str().unwrap_or_default() {
            "message_update" => self.message_update(&event["assistantMessageEvent"]),
            "message_end" if event["message"]["role"] == "assistant" => {
                let message = &event["message"];
                let reason = message["stopReason"].as_str().unwrap_or("stop");
                let error = message["errorMessage"].as_str().map(str::to_owned);
                self.stop = Some((reason.to_owned(), error));
                Vec::new()
            }
            "tool_execution_start" => {
                let id = str_of(&event["toolCallId"]);
                let name = str_of(&event["toolName"]);
                let args = &event["args"];
                let mut updates = self.announce(id, name);
                let mut fields = ToolCallUpdateFields::new()
                    .status(ToolCallStatus::InProgress)
                    .title(title(name, args))
                    .raw_input(args.clone());
                if let Some(path) = location(&self.cwd, args) {
                    fields = fields.locations(vec![ToolCallLocation::new(path)]);
                }
                updates.push(update(id, fields));
                updates
            }
            "tool_execution_update" => {
                let content = output(&event["partialResult"]);
                if content.is_empty() {
                    return Vec::new();
                }
                let id = str_of(&event["toolCallId"]);
                vec![update(id, ToolCallUpdateFields::new().content(content))]
            }
            "tool_execution_end" => {
                let id = str_of(&event["toolCallId"]);
                let status = if event["isError"] == true {
                    ToolCallStatus::Failed
                } else {
                    ToolCallStatus::Completed
                };
                let result = &event["result"];
                let fields = ToolCallUpdateFields::new()
                    .status(status)
                    .content(output(result))
                    .raw_output(result.clone());
                let mut updates = self.announce(id, str_of(&event["toolName"]));
                updates.push(update(id, fields));
                updates
            }
            "compaction_start" if self.compaction => {
                self.compactions += 1;
                vec![SessionUpdate::CompactionUpdate(CompactionUpdate::new(
                    self.compaction_id(),
                    CompactionStatus::InProgress,
                ))]
            }
            "compaction_end" if self.compaction => {
                let id = self.compaction_id();
                let update = if event["aborted"] == true {
                    CompactionUpdate::new(id, CompactionStatus::Cancelled)
                } else if let Some(summary) = event["result"]["summary"].as_str() {
                    CompactionUpdate::new(id, CompactionStatus::Completed)
                        .summary(vec![ContentBlock::from(summary.to_owned())])
                } else {
                    let error = event["errorMessage"]
                        .as_str()
                        .unwrap_or("compaction failed");
                    CompactionUpdate::new(id, CompactionStatus::Failed).error(error.to_owned())
                };
                vec![SessionUpdate::CompactionUpdate(update)]
            }
            _ => Vec::new(),
        }
    }

    fn message_update(&mut self, event: &Value) -> Vec<SessionUpdate> {
        let chunk = |text: &Value| ContentChunk::new(ContentBlock::from(str_of(text).to_owned()));
        match event["type"].as_str().unwrap_or_default() {
            "text_delta" => vec![SessionUpdate::AgentMessageChunk(chunk(&event["delta"]))],
            "thinking_delta" => vec![SessionUpdate::AgentThoughtChunk(chunk(&event["delta"]))],
            "toolcall_start" => self.announce(str_of(&event["id"]), str_of(&event["toolName"])),
            _ => Vec::new(),
        }
    }

    /// A pending `tool_call` for `id` unless it was reported already.
    fn announce(&mut self, id: &str, name: &str) -> Vec<SessionUpdate> {
        if id.is_empty() || !self.announced.insert(id.to_owned()) {
            return Vec::new();
        }
        vec![SessionUpdate::ToolCall(
            ToolCall::new(id.to_owned(), name.to_owned())
                .kind(kind(name))
                .status(ToolCallStatus::Pending),
        )]
    }

    fn compaction_id(&self) -> String {
        format!("compaction-{}", self.compactions)
    }
}

fn str_of(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn update(id: &str, fields: ToolCallUpdateFields) -> SessionUpdate {
    SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(id.to_owned(), fields))
}

pub fn kind(tool: &str) -> ToolKind {
    match tool {
        "bash" => ToolKind::Execute,
        "read" => ToolKind::Read,
        "edit" | "write" => ToolKind::Edit,
        "grep" | "find" | "ls" => ToolKind::Search,
        _ => ToolKind::Other,
    }
}

/// What a tool call is about: the command it runs, else the path or pattern it takes.
pub fn title(tool: &str, args: &Value) -> String {
    ["command", "path", "pattern"]
        .iter()
        .find_map(|key| args[key].as_str())
        .map_or_else(|| tool.to_owned(), str::to_owned)
}

pub fn location(cwd: &Path, args: &Value) -> Option<PathBuf> {
    args["path"].as_str().map(|path| cwd.join(path))
}

/// The text blocks of a tool result.
fn output(result: &Value) -> Vec<ToolCallContent> {
    result["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|block| block["text"].as_str())
        .map(|text| ToolCallContent::from(text.to_owned()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn run(fixture: &str) -> (Translator, Vec<Value>) {
        let mut translator = Translator::new("/repo".into(), true);
        let updates = fixture
            .lines()
            .flat_map(|line| translator.event(&serde_json::from_str(line).unwrap()))
            .map(|update| serde_json::to_value(update).unwrap())
            .collect();
        (translator, updates)
    }

    fn texts(updates: &[Value], kind: &str) -> String {
        updates
            .iter()
            .filter(|u| u["sessionUpdate"] == kind)
            .map(|u| u["content"]["text"].as_str().unwrap())
            .collect()
    }

    #[test]
    fn streams_text_and_thoughts() {
        let (translator, updates) = run(include_str!("../fixtures/text_turn.jsonl"));
        assert_eq!(texts(&updates, "agent_message_chunk"), "OK");
        assert!(texts(&updates, "agent_thought_chunk").starts_with("I need respond"));
        assert_eq!(translator.stop, Some(("stop".into(), None)));
    }

    #[test]
    fn reports_tool_calls() {
        let (_, updates) = run(include_str!("../fixtures/tool_turn.jsonl"));
        let calls: Vec<_> = updates
            .iter()
            .filter(|u| u["sessionUpdate"] == "tool_call")
            .map(|u| (u["title"].as_str().unwrap(), u["kind"].as_str().unwrap()))
            .collect();
        assert_eq!(
            calls,
            [("bash", "execute"), ("read", "read"), ("edit", "edit")]
        );
        let bash = "call_cd82c95e96ed4ee197146b20";
        let of_bash: Vec<_> = updates
            .iter()
            .filter(|u| u["sessionUpdate"] == "tool_call_update" && u["toolCallId"] == bash)
            .collect();
        assert_eq!(of_bash[0]["status"], "in_progress");
        assert_eq!(of_bash[0]["title"], "git log --oneline");
        let last = of_bash.last().unwrap();
        assert_eq!(last["status"], "completed");
        assert_eq!(last["content"][0]["content"]["text"], "b857efc init\n");
        let edit = updates
            .iter()
            .find(|u| {
                u["sessionUpdate"] == "tool_call_update"
                    && u["toolCallId"] == "call_1b26c971c8fb4cbc9cb69a97"
                    && u["title"].is_string()
            })
            .unwrap();
        assert_eq!(edit["title"], "main.rs");
        assert_eq!(edit["locations"], json!([{ "path": "/repo/main.rs" }]));
    }

    #[test]
    fn an_aborted_tool_fails() {
        let (translator, updates) = run(include_str!("../fixtures/abort_turn.jsonl"));
        let last = updates
            .iter()
            .rfind(|u| u["sessionUpdate"] == "tool_call_update")
            .unwrap();
        assert_eq!(last["status"], "failed");
        assert_eq!(last["content"][0]["content"]["text"], "Operation aborted");
        assert_eq!(translator.stop.unwrap().0, "aborted");
    }

    #[test]
    fn compaction_reports_its_summary() {
        let mut translator = Translator::new("/repo".into(), true);
        let start = json!({"type":"compaction_start","reason":"manual"});
        let start = serde_json::to_value(translator.event(&start)).unwrap();
        assert_eq!(start[0]["status"], "in_progress");
        let end = json!({"type":"compaction_end","reason":"manual","result":{"summary":"S"},"aborted":false});
        let end = serde_json::to_value(translator.event(&end)).unwrap();
        assert_eq!(end[0]["compactionId"], "compaction-1");
        assert_eq!(end[0]["summary"][0]["text"], "S");
        let mut legacy = Translator::new("/repo".into(), false);
        assert!(legacy.event(&json!({"type":"compaction_start"})).is_empty());
    }
}

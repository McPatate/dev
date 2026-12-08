//! A scripted `pi --mode rpc` for pi-acp's tests.
//!
//! A prompt echoes itself (`ECHO:` text), starts a `bash` call and asks the gate
//! for permission; the answer ends the turn with a `PERMISSION:<value>` text. A
//! prompt containing `[hang]` waits for an `abort` instead, which fails the call
//! and settles the turn as aborted.

use std::io::{BufRead, Write};

use serde_json::{Value, json};

fn emit(record: Value) {
    let mut out = std::io::stdout().lock();
    writeln!(out, "{record}").unwrap();
    out.flush().unwrap();
}

fn text(delta: &str) -> Value {
    json!({ "type": "message_update", "assistantMessageEvent": { "type": "text_delta", "contentIndex": 0, "delta": delta } })
}

fn main() {
    let mut hanging = false;
    for line in std::io::stdin().lock().lines() {
        let command: Value = serde_json::from_str(&line.unwrap()).unwrap();
        let kind = command["type"].as_str().unwrap_or_default().to_owned();
        let data = match kind.as_str() {
            "get_state" => json!({
                "sessionId": "fake-session",
                "model": { "provider": "p", "id": "m", "name": "M" },
                "thinkingLevel": "high",
            }),
            "get_available_models" => json!({ "models": [
                { "provider": "p", "id": "m", "name": "M" },
                { "provider": "p", "id": "org/n", "name": "N" },
            ] }),
            "get_available_thinking_levels" => json!({ "levels": ["low", "high"] }),
            "get_commands" => json!({ "commands": [{ "name": "skill:x", "description": "X" }] }),
            "get_session_stats" => {
                json!({ "cost": 0.5, "contextUsage": { "tokens": 100, "contextWindow": 1000 } })
            }
            "steer" => json!({ "disposition": "queued" }),
            "prompt" => {
                let message = command["message"].as_str().unwrap_or_default();
                hanging = message.contains("[hang]");
                emit(
                    json!({ "id": command["id"], "type": "response", "command": "prompt", "success": true, "data": { "disposition": "started" } }),
                );
                emit(json!({ "type": "agent_start" }));
                emit(text(&format!("ECHO:{message}")));
                emit(
                    json!({ "type": "tool_execution_start", "toolCallId": "call-1", "toolName": "bash", "args": { "command": "true" } }),
                );
                let asked = json!({ "toolCallId": "call-1", "toolName": "bash", "input": { "command": "true" } });
                emit(json!({
                    "type": "extension_ui_request", "id": "ui-1", "method": "select",
                    "title": format!("pi-acp:permission {asked}"),
                    "options": ["allow_once", "allow_always", "reject_once"],
                }));
                continue;
            }
            "extension_ui_response" => {
                if !hanging {
                    let value = command["value"].as_str().unwrap_or("cancelled");
                    emit(
                        json!({ "type": "tool_execution_end", "toolCallId": "call-1", "toolName": "bash", "result": { "content": [{ "type": "text", "text": "done" }] }, "isError": false }),
                    );
                    emit(text(&format!("\nPERMISSION:{value}")));
                    emit(
                        json!({ "type": "message_end", "message": { "role": "assistant", "stopReason": "stop" } }),
                    );
                    emit(json!({ "type": "agent_settled", "aborted": false }));
                }
                continue;
            }
            "abort" => {
                emit(
                    json!({ "type": "tool_execution_end", "toolCallId": "call-1", "toolName": "bash", "result": { "content": [{ "type": "text", "text": "Operation aborted" }] }, "isError": true }),
                );
                emit(json!({ "type": "agent_settled", "aborted": true }));
                Value::Null
            }
            _ => Value::Null,
        };
        emit(
            json!({ "id": command["id"], "type": "response", "command": kind, "success": true, "data": data }),
        );
    }
}

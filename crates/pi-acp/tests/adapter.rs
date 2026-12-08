//! pi-acp end to end over ACP, with the `fake_pi` example standing in for pi.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use serde_json::{Value, json};

fn fake_pi() -> PathBuf {
    let output = Command::new(env!("CARGO"))
        .args([
            "build",
            "--example",
            "fake_pi",
            "--message-format=json",
            "--manifest-path",
        ])
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"))
        .stderr(Stdio::inherit())
        .output()
        .unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find_map(|m| {
            m["executable"]
                .as_str()
                .filter(|e| e.ends_with("fake_pi"))
                .map(PathBuf::from)
        })
        .expect("cargo did not report the fake_pi executable")
}

struct Adapter {
    child: Child,
    stdin: ChildStdin,
    messages: Receiver<Value>,
    next: u64,
}

impl Drop for Adapter {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

impl Adapter {
    fn start() -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_pi-acp"))
            .env("PI_ACP_PI", fake_pi())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (sender, messages) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if sender.send(serde_json::from_str(&line).unwrap()).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            stdin,
            messages,
            next: 0,
        }
    }

    fn write(&mut self, message: Value) {
        writeln!(self.stdin, "{message}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn send(&mut self, method: &str, params: Value) -> u64 {
        self.next += 1;
        let id = self.next;
        self.write(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        id
    }

    fn read(&self) -> Value {
        self.messages
            .recv_timeout(Duration::from_secs(20))
            .expect("pi-acp went quiet")
    }

    /// Reads until the response to `id`, returning it and what came before it.
    fn response(&self, id: u64) -> (Value, Vec<Value>) {
        let mut before = Vec::new();
        loop {
            let message = self.read();
            if message["id"] == id && message.get("method").is_none() {
                return (message, before);
            }
            before.push(message);
        }
    }

    fn call(&mut self, method: &str, params: Value) -> (Value, Vec<Value>) {
        let id = self.send(method, params);
        self.response(id)
    }

    fn permission(&self) -> Value {
        loop {
            let message = self.read();
            if message["method"] == "session/request_permission" {
                return message;
            }
        }
    }

    fn open() -> (Self, Value) {
        let mut adapter = Self::start();
        let (initialized, _) = adapter.call(
            "initialize",
            json!({ "protocolVersion": 1, "clientCapabilities": {} }),
        );
        let result = &initialized["result"];
        assert_eq!(result["_meta"]["steering"]["supported"], true);
        assert!(result["agentCapabilities"]["sessionCapabilities"]["resume"].is_object());
        let (session, _) = adapter.call(
            "session/new",
            json!({ "cwd": std::env::temp_dir(), "mcpServers": [] }),
        );
        (adapter, session["result"].clone())
    }
}

fn updates<'a>(messages: &'a [Value], kind: &str) -> Vec<&'a Value> {
    messages
        .iter()
        .map(|m| &m["params"]["update"])
        .filter(|u| u["sessionUpdate"] == kind)
        .collect()
}

#[test]
fn a_turn_asks_for_permission_and_reports_usage() {
    let (mut adapter, session) = Adapter::open();
    assert_eq!(session["sessionId"], "fake-session");
    let options: Vec<_> = session["configOptions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| {
            (
                o["id"].clone(),
                o["category"].clone(),
                o["currentValue"].clone(),
            )
        })
        .collect();
    assert_eq!(
        options,
        [
            (json!("model"), json!("model"), json!("p/m")),
            (json!("effort"), json!("thought_level"), json!("high")),
            (json!("mode"), json!("mode"), json!("default")),
        ]
    );

    let prompt = adapter.send(
        "session/prompt",
        json!({ "sessionId": "fake-session", "prompt": [{ "type": "text", "text": "hi" }] }),
    );
    let permission = adapter.permission();
    assert_eq!(permission["params"]["toolCall"]["title"], "true");
    assert_eq!(permission["params"]["toolCall"]["toolCallId"], "call-1");
    adapter.write(json!({
        "jsonrpc": "2.0", "id": permission["id"],
        "result": { "outcome": { "outcome": "selected", "optionId": "allow_once" } },
    }));
    let (response, before) = adapter.response(prompt);
    assert_eq!(response["result"]["stopReason"], "end_turn");
    let text: String = updates(&before, "agent_message_chunk")
        .iter()
        .map(|u| u["content"]["text"].as_str().unwrap())
        .collect();
    assert_eq!(text, "\nPERMISSION:allow_once");
    let calls = updates(&before, "tool_call_update");
    assert_eq!(calls.last().unwrap()["status"], "completed");
    let usage = updates(&before, "usage_update");
    assert_eq!(usage[0]["used"], 100);
    assert_eq!(usage[0]["cost"]["amount"], 0.5);

    let (set, _) = adapter.call(
        "session/set_config_option",
        json!({ "sessionId": "fake-session", "configId": "model", "value": "p/org/n" }),
    );
    assert!(set["result"]["configOptions"].is_array(), "{set}");
}

fn set_mode(adapter: &mut Adapter, mode: &str) {
    let (set, _) = adapter.call(
        "session/set_config_option",
        json!({ "sessionId": "fake-session", "configId": "mode", "value": mode }),
    );
    let options = set["result"]["configOptions"].as_array().unwrap();
    let option = options.iter().find(|o| o["id"] == "mode").unwrap();
    assert_eq!(option["currentValue"], mode);
}

/// Runs a prompt, allowing once if asked; whether it asked and the turn's text.
fn turn(adapter: &mut Adapter) -> (bool, String) {
    let prompt = adapter.send(
        "session/prompt",
        json!({ "sessionId": "fake-session", "prompt": [{ "type": "text", "text": "hi" }] }),
    );
    let mut asked = false;
    let mut text = String::new();
    loop {
        let message = adapter.read();
        let update = &message["params"]["update"];
        if message["method"] == "session/request_permission" {
            asked = true;
            adapter.write(json!({
                "jsonrpc": "2.0", "id": message["id"],
                "result": { "outcome": { "outcome": "selected", "optionId": "allow_once" } },
            }));
        } else if update["sessionUpdate"] == "agent_message_chunk" {
            text.push_str(update["content"]["text"].as_str().unwrap());
        } else if message["id"] == prompt && message.get("method").is_none() {
            assert_eq!(message["result"]["stopReason"], "end_turn");
            return (asked, text);
        }
    }
}

#[test]
fn bypass_mode_allows_without_asking_until_switched_back() {
    let (mut adapter, _) = Adapter::open();
    set_mode(&mut adapter, "bypassPermissions");
    assert_eq!(
        turn(&mut adapter),
        (false, "ECHO:hi\nPERMISSION:allow_once".into())
    );
    set_mode(&mut adapter, "default");
    assert_eq!(
        turn(&mut adapter),
        (true, "ECHO:hi\nPERMISSION:allow_once".into())
    );
    let (refused, _) = adapter.call(
        "session/set_config_option",
        json!({ "sessionId": "fake-session", "configId": "mode", "value": "auto" }),
    );
    assert!(refused["error"].is_object(), "{refused}");
}

#[test]
fn cancel_aborts_the_turn() {
    let (mut adapter, _) = Adapter::open();
    let prompt = adapter.send(
        "session/prompt",
        json!({ "sessionId": "fake-session", "prompt": [{ "type": "text", "text": "[hang]" }] }),
    );
    let permission = adapter.permission();
    adapter.write(json!({
        "jsonrpc": "2.0", "method": "session/cancel", "params": { "sessionId": "fake-session" },
    }));
    adapter.write(json!({
        "jsonrpc": "2.0", "id": permission["id"], "result": { "outcome": { "outcome": "cancelled" } },
    }));
    let (response, before) = adapter.response(prompt);
    assert_eq!(response["result"]["stopReason"], "cancelled");
    let calls = updates(&before, "tool_call_update");
    assert_eq!(calls.last().unwrap()["status"], "failed");
}

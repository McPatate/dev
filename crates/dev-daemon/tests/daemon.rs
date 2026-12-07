use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    let dir = std::env::temp_dir().join(format!("dev-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .current_dir(dir)
        .args(args)
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?} failed");
}

/// Builds the fake agent example (a no-op when fresh) and returns its path.
fn fake_agent() -> PathBuf {
    let output = Command::new(env!("CARGO"))
        .args([
            "build",
            "--example",
            "fake_agent",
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
                .filter(|e| e.ends_with("fake_agent"))
                .map(PathBuf::from)
        })
        .expect("cargo did not report the fake_agent executable")
}

struct Client {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    next_id: u64,
    notifications: Vec<Value>,
}

impl Client {
    fn connect(socket: &Path) -> Self {
        let deadline = Instant::now() + Duration::from_secs(10);
        let stream = loop {
            match UnixStream::connect(socket) {
                Ok(stream) => break stream,
                Err(e) if Instant::now() > deadline => panic!("daemon did not start: {e}"),
                Err(_) => std::thread::sleep(Duration::from_millis(50)),
            }
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        Self {
            reader: BufReader::new(stream.try_clone().unwrap()),
            writer: stream,
            next_id: 0,
            notifications: Vec::new(),
        }
    }

    fn send(&mut self, method: &str, params: Value) -> u64 {
        self.next_id += 1;
        let body =
            json!({ "jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params })
                .to_string();
        write!(self.writer, "Content-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        self.writer.flush().unwrap();
        self.next_id
    }

    fn read(&mut self) -> Value {
        let mut length = 0;
        loop {
            let mut line = String::new();
            assert!(
                self.reader.read_line(&mut line).unwrap() > 0,
                "daemon closed the connection"
            );
            let line = line.trim_end();
            if line.is_empty() {
                break;
            }
            if let Some(value) = line.strip_prefix("Content-Length: ") {
                length = value.parse().unwrap();
            }
        }
        let mut body = vec![0; length];
        self.reader.read_exact(&mut body).unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    /// Reads until the response to `id`, keeping notifications; returns the whole response.
    fn wait(&mut self, id: u64) -> Value {
        loop {
            let message = self.read();
            if message["id"] == id {
                return message;
            }
            assert!(message.get("id").is_none(), "unexpected response {message}");
            self.notifications.push(message);
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.send(method, params);
        let response = self.wait(id);
        assert!(
            response.get("error").is_none(),
            "{method} failed: {response}"
        );
        response["result"].clone()
    }

    /// Runs a `dev/send` turn, allowing the one permission the fake agent asks for.
    fn turn(&mut self, params: Value) -> (Value, Vec<Value>) {
        let root = params["root"].clone();
        self.notifications.clear();
        let send = self.send("dev/send", params);
        loop {
            let message = self.read();
            if message["id"] == send {
                let updates = std::mem::take(&mut self.notifications);
                return (message, updates);
            }
            if message["method"] == "dev/permission" {
                let permission = &message["params"];
                assert_eq!(permission["root"], root);
                assert_eq!(permission["title"], "Write agent_output.txt");
                assert_eq!(permission["tool_call_id"], "call-1");
                assert_eq!(permission["options"][0]["kind"], "allow_once");
                let option = permission["options"][0]["id"].clone();
                let reply = self.send(
                    "dev/permissionReply",
                    json!({ "root": root, "id": permission["id"], "option_id": option }),
                );
                let response = self.wait(reply);
                assert_eq!(response["result"], json!({}), "{response}");
            }
            self.notifications.push(message);
        }
    }
}

fn updates(notifications: &[Value]) -> Vec<Value> {
    notifications
        .iter()
        .filter(|n| n["method"] == "dev/update")
        .map(|n| n["params"]["update"].clone())
        .collect()
}

fn echoed_prompt(updates: &[Value]) -> String {
    updates
        .iter()
        .filter(|u| u["kind"] == "message")
        .find_map(|u| u["text"].as_str().unwrap().strip_prefix("ECHO:"))
        .expect("no echo")
        .to_owned()
}

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
    }
}

#[test]
fn daemon_end_to_end() {
    let dir = temp_dir("daemon");
    let repo = dir.join("repo");
    std::fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["config", "user.email", "test@example.com"]);
    git(&repo, &["config", "user.name", "test"]);
    std::fs::write(repo.join("main.rs"), "fn main() {}\n").unwrap();
    git(&repo, &["add", "."]);
    git(
        &repo,
        &["-c", "commit.gpgsign=false", "commit", "-q", "-m", "init"],
    );
    std::fs::write(
        repo.join("main.rs"),
        "fn main() {\n    // dev: print hello\n}\n",
    )
    .unwrap();

    let socket = dir.join("d.sock");
    let mut daemon = Daemon(
        Command::new(env!("CARGO_BIN_EXE_dev-daemon"))
            .env("DEV_SOCKET", &socket)
            .env("DEV_AGENT_CMD", fake_agent())
            .stdin(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let mut client = Client::connect(&socket);
    let root = repo.to_str().unwrap();

    let agents = client.call("dev/agents", json!({}));
    assert_eq!(agents["default"], "custom");
    let ids: Vec<&str> = agents["agents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        ["claude", "opencode", "gemini", "copilot", "codex", "custom"]
    );
    let custom = &agents["agents"][5];
    assert_eq!(custom["available"], true);

    // Turn 1: sketch mode sends the uncommitted edit.
    let (response, notifications) =
        client.turn(json!({ "root": root, "note": "be brief", "diagnostics": "main.rs:2: E0001" }));
    assert_eq!(response["result"]["stop_reason"], "end_turn", "{response}");
    let first = updates(&notifications);
    assert_eq!(first[0]["kind"], "turn_started");
    assert_eq!(first[0]["mode"], "sketch");
    assert_eq!(first[0]["note"], "be brief");
    assert!(first[0]["diff_stat"].as_str().unwrap().contains("main.rs"));
    let prompt = echoed_prompt(&first);
    assert!(
        prompt.starts_with("The user edited the working tree"),
        "{prompt}"
    );
    assert!(prompt.contains("+    // dev: print hello"), "{prompt}");
    assert!(prompt.contains("<diagnostics>\nmain.rs:2: E0001\n</diagnostics>"));
    assert!(prompt.contains("<note>\nbe brief\n</note>"));
    let kinds: Vec<&str> = first.iter().map(|u| u["kind"].as_str().unwrap()).collect();
    for kind in [
        "thought",
        "message",
        "plan",
        "tool_call",
        "tool_call_update",
        "turn_ended",
    ] {
        assert!(kinds.contains(&kind), "missing {kind} in {kinds:?}");
    }
    assert_eq!(kinds.last(), Some(&"turn_ended"));
    let tool_call = first.iter().find(|u| u["kind"] == "tool_call").unwrap();
    assert_eq!(tool_call["id"], "call-1");
    assert_eq!(tool_call["tool_kind"], "edit");
    assert_eq!(tool_call["status"], "pending");
    assert_eq!(
        tool_call["locations"][0]["path"],
        repo.join("agent_output.txt").to_str().unwrap()
    );
    assert_eq!(tool_call["locations"][0]["line"], 1);
    let completed = first
        .iter()
        .find(|u| u["kind"] == "tool_call_update")
        .unwrap();
    assert_eq!(completed["status"], "completed");
    assert!(
        first
            .iter()
            .any(|u| u["kind"] == "message" && u["text"] == "\nPERMISSION:allow")
    );
    assert!(repo.join("agent_output.txt").exists());
    let seqs: Vec<u64> = notifications
        .iter()
        .filter(|n| n["method"] == "dev/update")
        .map(|n| n["params"]["seq"].as_u64().unwrap())
        .collect();
    assert!(seqs.windows(2).all(|w| w[1] == w[0] + 1));

    // Nothing changed since the turn: sketch mode refuses.
    let id = client.send("dev/send", json!({ "root": root }));
    let refused = client.wait(id);
    assert!(
        refused["error"]["message"]
            .as_str()
            .unwrap()
            .contains("nothing to send"),
        "{refused}"
    );

    // Turn 2: only the user's new edit, not the agent's file nor the first edit.
    std::fs::write(repo.join("lib.rs"), "// dev: add a helper\n").unwrap();
    let (response, notifications) = client.turn(json!({ "root": root }));
    assert_eq!(response["result"]["stop_reason"], "end_turn");
    let prompt = echoed_prompt(&updates(&notifications));
    assert!(prompt.contains("+// dev: add a helper"), "{prompt}");
    assert!(!prompt.contains("agent_output.txt"), "{prompt}");
    assert!(!prompt.contains("print hello"), "{prompt}");
    assert!(!prompt.contains("<note>"));

    // A different agent on the same root is refused.
    let id = client.send(
        "dev/send",
        json!({ "root": root, "agent": "opencode", "raw": true, "note": "x" }),
    );
    assert!(
        client.wait(id)["error"]["message"]
            .as_str()
            .unwrap()
            .contains("reset")
    );

    // Replay from a second connection.
    let mut second = Client::connect(&socket);
    let subscribed = second.call("dev/subscribe", json!({ "root": root }));
    assert_eq!(
        subscribed["session"],
        json!({ "agent": "custom", "state": "idle", "turns": 2 })
    );
    assert_eq!(subscribed["permissions"], json!([]));
    let events = subscribed["events"].as_array().unwrap();
    assert_eq!(
        events.iter().filter(|e| e["kind"] == "turn_ended").count(),
        2
    );
    assert_eq!(events[0]["kind"], "turn_started");

    // Raw mode, observed live by the subscriber.
    let (response, _) = client.turn(json!({ "root": root, "raw": true, "note": "just say hi" }));
    assert_eq!(response["result"]["stop_reason"], "end_turn");
    let mut live = Vec::new();
    while !live.iter().any(|u: &Value| u["kind"] == "turn_ended") {
        let message = second.read();
        if message["method"] == "dev/update" {
            live.push(message["params"]["update"].clone());
        }
    }
    assert_eq!(
        live[0],
        json!({ "kind": "turn_started", "mode": "raw", "note": "just say hi" })
    );
    assert_eq!(echoed_prompt(&live), "just say hi");

    // Reset forgets everything.
    assert_eq!(client.call("dev/reset", json!({ "root": root })), json!({}));
    let subscribed = second.call("dev/subscribe", json!({ "root": root }));
    assert_eq!(subscribed["session"], Value::Null);
    assert_eq!(subscribed["events"], json!([]));

    assert_eq!(client.call("dev/shutdown", json!({})), json!({}));
    let deadline = Instant::now() + Duration::from_secs(10);
    while daemon.0.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "daemon did not exit");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!socket.exists());
    assert!(dir.join("daemon.log").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

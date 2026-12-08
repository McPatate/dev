use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// dev-ls looks for dev-daemon next to itself; make sure it is built there.
fn build_daemon() {
    let status = Command::new(env!("CARGO"))
        .args([
            "build",
            "-p",
            "dev-daemon",
            "--bin",
            "dev-daemon",
            "--manifest-path",
        ])
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"))
        .status()
        .unwrap();
    assert!(status.success());
    let sibling = Path::new(env!("CARGO_BIN_EXE_dev-ls")).with_file_name("dev-daemon");
    assert!(
        sibling.is_file(),
        "dev-daemon not found at {}",
        sibling.display()
    );
}

fn write(stdin: &mut ChildStdin, message: Value) {
    let body = message.to_string();
    write!(stdin, "Content-Length: {}\r\n\r\n{body}", body.len()).unwrap();
    stdin.flush().unwrap();
}

fn read(stdout: &mut BufReader<ChildStdout>) -> Value {
    let mut length = 0;
    loop {
        let mut line = String::new();
        assert!(
            stdout.read_line(&mut line).unwrap() > 0,
            "dev-ls closed stdout"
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
    stdout.read_exact(&mut body).unwrap();
    serde_json::from_slice(&body).unwrap()
}

/// Stops a daemon left behind by a failing test.
struct DaemonGuard(PathBuf);

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        if let Ok(mut stream) = UnixStream::connect(&self.0) {
            let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "dev/shutdown" }).to_string();
            let _ = write!(stream, "Content-Length: {}\r\n\r\n{body}", body.len());
        }
    }
}

#[test]
fn relays_to_auto_spawned_daemon() {
    build_daemon();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    let dir = std::env::temp_dir().join(format!("dev-ls-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("d.sock");
    let _guard = DaemonGuard(socket.clone());

    let mut child = Command::new(env!("CARGO_BIN_EXE_dev-ls"))
        .env("DEV_SOCKET", &socket)
        .env("DEV_DATA_DIR", dir.join("data"))
        .env("DEV_CONFIG", dir.join("config.toml"))
        .env_remove("DEV_AGENT_CMD")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    write(
        &mut stdin,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "capabilities": {} } }),
    );
    let initialized = read(&mut stdout);
    assert_eq!(initialized["id"], 1);
    assert_eq!(initialized["result"]["serverInfo"]["name"], "dev-ls");
    assert_eq!(initialized["result"]["capabilities"], json!({}));
    write(
        &mut stdin,
        json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} }),
    );

    write(
        &mut stdin,
        json!({ "jsonrpc": "2.0", "id": 2, "method": "textDocument/hover", "params": {} }),
    );
    let hover = read(&mut stdout);
    assert_eq!(hover["id"], 2);
    assert_eq!(hover["error"]["code"], -32601);

    write(
        &mut stdin,
        json!({ "jsonrpc": "2.0", "id": 3, "method": "dev/agents", "params": {} }),
    );
    let agents = read(&mut stdout);
    assert_eq!(agents["id"], 3, "{agents}");
    let ids: Vec<&str> = agents["result"]["agents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        [
            "claude", "opencode", "gemini", "copilot", "codex", "pi", "agy"
        ]
    );

    write(
        &mut stdin,
        json!({ "jsonrpc": "2.0", "id": 4, "method": "dev/shutdown", "params": {} }),
    );
    assert_eq!(
        read(&mut stdout),
        json!({ "jsonrpc": "2.0", "id": 4, "result": {} })
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while socket.exists() {
        assert!(Instant::now() < deadline, "daemon did not shut down");
        std::thread::sleep(Duration::from_millis(50));
    }

    write(
        &mut stdin,
        json!({ "jsonrpc": "2.0", "id": 5, "method": "shutdown" }),
    );
    assert_eq!(read(&mut stdout)["id"], 5);
    write(&mut stdin, json!({ "jsonrpc": "2.0", "method": "exit" }));
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "dev-ls did not exit");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success());
    let _ = std::fs::remove_dir_all(&dir);
}

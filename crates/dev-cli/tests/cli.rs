use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{OnceLock, mpsc};
use std::time::Duration;

use dev_socket::subagent_name;
use serde_json::{Value, json};

const TIMEOUT: Duration = Duration::from_secs(30);

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    let dir = std::env::temp_dir().join(format!("dev-cli-{tag}-{}-{nanos}", std::process::id()));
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

/// Builds dev-daemon and the fake agent once per test run; returns their paths.
fn daemon_and_agent() -> &'static (PathBuf, PathBuf) {
    static BUILT: OnceLock<(PathBuf, PathBuf)> = OnceLock::new();
    BUILT.get_or_init(build)
}

fn build() -> (PathBuf, PathBuf) {
    let output = Command::new(env!("CARGO"))
        .args([
            "build",
            "-p",
            "dev-daemon",
            "--bin",
            "dev-daemon",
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
    let executables: Vec<PathBuf> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter_map(|m| m["executable"].as_str().map(PathBuf::from))
        .collect();
    let find = |name: &str| {
        executables
            .iter()
            .find(|e| e.file_name().is_some_and(|f| f == name))
            .unwrap_or_else(|| panic!("cargo did not report {name}"))
            .clone()
    };
    (find("dev-daemon"), find("fake_agent"))
}

struct Client {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    next_id: u64,
}

impl Client {
    fn connect(socket: &Path) -> Self {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let stream = loop {
            match UnixStream::connect(socket) {
                Ok(stream) => break stream,
                Err(e) if std::time::Instant::now() > deadline => {
                    panic!("daemon did not start: {e}")
                }
                Err(_) => std::thread::sleep(Duration::from_millis(50)),
            }
        };
        stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        Self {
            reader: BufReader::new(stream.try_clone().unwrap()),
            writer: stream,
            next_id: 0,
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

    fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.send(method, params);
        loop {
            let message = self.read();
            if message["id"] == id && message.get("method").is_none() {
                return message;
            }
        }
    }

    /// Runs a raw turn, allowing the permission the fake agent asks for.
    fn turn(&mut self, root: &str, note: &str) {
        self.turn_in(root, "main", note);
    }

    /// [`Client::turn`] in the session `session`.
    fn turn_in(&mut self, root: &str, session: &str, note: &str) {
        let send = self.send(
            "dev/send",
            json!({ "root": root, "session": session, "raw": true, "note": note }),
        );
        loop {
            let message = self.read();
            if message["id"] == send && message.get("method").is_none() {
                assert_eq!(message["result"]["stop_reason"], "end_turn", "{message}");
                return;
            }
            if message["method"] == "dev/permission" {
                let permission = &message["params"];
                self.send(
                    "dev/permissionReply",
                    json!({
                        "root": root, "session": session,
                        "id": permission["id"], "option_id": "allow",
                    }),
                );
            }
        }
    }
}

/// A private daemon with the fake agent, on a fresh git repo.
struct Fixture {
    dir: PathBuf,
    repo: PathBuf,
    socket: PathBuf,
    daemon: Child,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        Self::with_agent(tag, "")
    }

    fn with_agent(tag: &str, args: &str) -> Self {
        let dir = temp_dir(tag);
        let repo = dir.join("repo");
        std::fs::create_dir_all(repo.join("sub")).unwrap();
        git(&repo, &["init", "-q"]);
        let socket = dir.join("d.sock");
        let (daemon, agent) = daemon_and_agent();
        let daemon = Command::new(daemon)
            .env("DEV_SOCKET", &socket)
            .env("DEV_DATA_DIR", dir.join("data"))
            .env("DEV_CONFIG", dir.join("config.toml"))
            .env("DEV_AGENT_CMD", format!("{}{args}", agent.display()))
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        Client::connect(&socket);
        Self {
            dir,
            repo,
            socket,
            daemon,
        }
    }

    fn root(&self) -> &str {
        self.repo.to_str().unwrap()
    }

    fn client(&self) -> Client {
        Client::connect(&self.socket)
    }

    fn dev(&self, args: &[&str]) -> Command {
        dev(&self.socket, args)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn dev(socket: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_dev"));
    command
        .args(args)
        .env("DEV_SOCKET", socket)
        .env("DEV_DATA_DIR", socket.with_file_name("data"))
        .env("DEV_CONFIG", socket.with_file_name("config.toml"))
        .stdin(Stdio::null());
    command
}

fn run(mut command: Command) -> (Output, String, String) {
    let output = command.output().unwrap();
    let stdout = String::from_utf8(output.stdout.clone()).unwrap();
    let stderr = String::from_utf8(output.stderr.clone()).unwrap();
    (output, stdout, stderr)
}

#[test]
fn without_a_daemon_it_fails_and_starts_none() {
    let dir = temp_dir("none");
    let socket = dir.join("d.sock");
    let root = dir.to_str().unwrap();
    for args in [
        &["ps"][..],
        &["top"],
        &["logs", "-p", root],
        &["logs", "-p", root, "-f"],
        &["review", "-p", root],
    ] {
        let (output, stdout, stderr) = run(dev(&socket, args));
        assert!(!output.status.success(), "{args:?}");
        assert_eq!(stdout, "", "{args:?}");
        assert!(
            stderr.contains("dev-daemon is not running"),
            "{args:?}: {stderr}"
        );
    }
    assert!(!socket.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn usage() {
    let socket = Path::new("/nonexistent/d.sock");
    let (output, stdout, _) = run(dev(socket, &["--help"]));
    assert!(output.status.success());
    assert!(stdout.starts_with("usage: dev ps\n"), "{stdout}");
    let (output, _, _) = run(dev(socket, &["logs", "-h"]));
    assert!(output.status.success());
    for args in [
        &[][..],
        &["bogus"],
        &["ps", "x"],
        &["top", "x"],
        &["logs", "a", "b"],
        &["logs", "-x"],
        &["logs", "-p"],
        &["review", "x"],
        &["review", "-x"],
        &["review", "-p"],
    ] {
        let (output, stdout, stderr) = run(dev(socket, args));
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert_eq!(stdout, "");
        assert!(stderr.contains("usage: dev ps"), "{args:?}: {stderr}");
    }
    let (output, _, stderr) = run(dev(socket, &["logs", "-p", "/nonexistent/dir"]));
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr.starts_with("dev: cannot open the directory /nonexistent/dir: "),
        "{stderr}"
    );
}

#[test]
fn version_tells_the_build_of_the_command_and_of_the_daemon() {
    let fixture = Fixture::new("version");
    let (output, stdout, stderr) = run(fixture.dev(&["version"]));
    assert!(output.status.success(), "{stderr}");
    let lines: Vec<&str> = stdout.lines().collect();
    let version = env!("CARGO_PKG_VERSION");
    assert_eq!(lines.len(), 2, "{stdout}");
    assert!(
        lines[0].starts_with(&format!("dev         {version}")),
        "{stdout}"
    );
    assert!(
        lines[1].starts_with(&format!("dev-daemon  {version}")),
        "{stdout}"
    );
    assert!(lines[1].contains(", up "), "{stdout}");
    // Both built from this checkout: nothing to restart, no other commit.
    assert!(
        !lines[1].contains("restart") && !lines[1].contains("another commit"),
        "{stdout}"
    );

    // Without a daemon the command still tells its own build.
    let dir = temp_dir("version-none");
    let (output, stdout, _) = run(dev(&dir.join("d.sock"), &["version"]));
    assert!(output.status.success());
    assert!(stdout.contains("dev-daemon is not running"), "{stdout}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ps_and_logs() {
    let fixture = Fixture::new("logs");
    let root = fixture.root();
    let (output, stdout, _) = run(fixture.dev(&["ps"]));
    assert!(output.status.success());
    assert_eq!(stdout, "no sessions\n");

    fixture.client().turn(root, "say hi\nbriefly");

    let (output, stdout, stderr) = run(fixture.dev(&["ps"]));
    assert!(output.status.success(), "{stderr}");
    let lines: Vec<Vec<&str>> = stdout
        .lines()
        .map(|l| l.split_whitespace().collect())
        .collect();
    assert_eq!(
        lines,
        [
            vec![
                "ROOT", "NAME", "AGENT", "MODEL", "EFFORT", "MODE", "STATE", "TURNS", "QUEUED",
                "REVIEW", "TASK"
            ],
            vec![root, "main", "custom", "-", "-", "-", "idle", "1", "0", "1"],
        ],
        "{stdout}"
    );
    let header = stdout.lines().next().unwrap();
    let row = stdout.lines().nth(1).unwrap();
    assert_eq!(header.find("AGENT"), row.find("custom"), "{stdout}");

    let (output, stdout, stderr) = run(fixture.dev(&["logs", "-p", root]));
    assert!(output.status.success(), "{stderr}");
    assert_eq!(
        stdout,
        "❯ say hi\n  briefly\n┊ thinking\nECHO:say hi\nbriefly\nworking on it\n\
         PERMISSION:allow\n\n✓ edit  agent_output.txt:1\n"
    );

    let mut from_subdir = fixture.dev(&["logs"]);
    from_subdir.current_dir(fixture.repo.join("sub"));
    let (output, implicit, stderr) = run(from_subdir);
    assert!(output.status.success(), "{stderr}");
    assert_eq!(implicit, stdout);
    let sub = fixture.repo.join("sub");
    let (_, main, _) = run(fixture.dev(&["logs", "main", "--project", sub.to_str().unwrap()]));
    assert_eq!(main, stdout);
}

#[test]
fn logs_of_subagents() {
    let fixture = Fixture::new("subagents");
    let root = fixture.root();
    let mut client = fixture.client();
    client.turn(root, "[subagent] go");
    client.turn(root, "[subagent] again");

    let (first, second) = (subagent_name("task-1"), subagent_name("task-2"));
    let (output, stdout, stderr) = run(fixture.dev(&["logs", "-p", root]));
    assert!(output.status.success(), "{stderr}");
    let again = stdout.split("\n\n❯ ").nth(1).unwrap();
    assert_eq!(
        again,
        format!(
            "[subagent] again\n┊ thinking\nECHO:[subagent] again\nworking on it\n\
             PERMISSION:allow\n\n✓ subagent  {second} · Explore the code  (2 tool calls)\n\n\
             subagent reported\n\n✓ edit  agent_output.txt:1\n"
        )
    );
    assert!(!stdout.contains("SUB:"), "{stdout}");

    // By its name, the start of it, or else the start of its task, case aside.
    let (output, stdout, stderr) = run(fixture.dev(&["logs", &second, "-p", root]));
    assert!(output.status.success(), "{stderr}");
    assert_eq!(
        stdout,
        "┊ sub thinking\nSUB:looking\n\n✓ read  Read sub-2-1.rs\n✓ read  Read sub-2-2.rs\n\n\
         SUB:done\n"
    );
    let (_, prefix, _) = run(fixture.dev(&["logs", &second[..second.len() - 1], "-p", root]));
    assert_eq!(prefix, stdout);
    let (_, upper, _) = run(fixture.dev(&["logs", &second.to_uppercase(), "-p", root]));
    assert_eq!(upper, stdout);
    let (_, task, _) = run(fixture.dev(&["logs", "explore", "-p", root]));
    assert_eq!(task, stdout, "the latest subagent of that task");
    let (_, earlier, _) = run(fixture.dev(&["logs", &first, "-p", root]));
    assert!(earlier.contains("Read sub-1-2.rs"), "{earlier}");

    let (output, stdout, stderr) = run(fixture.dev(&["logs", "nope", "-p", root]));
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stdout, "");
    let width = first.len().max(second.len());
    assert_eq!(
        stderr,
        format!(
            "dev: no subagent named nope; the log has:\n  {first:width$}  Explore the code\n  \
             {second:width$}  Explore the code\n"
        )
    );
}

#[test]
fn ps_lists_running_subagents() {
    let fixture = Fixture::new("ps-subagents");
    let root = fixture.root();
    let mut client = fixture.client();
    let send = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": "[subagent] go" }),
    );
    let permission = loop {
        let message = client.read();
        if message["method"] == "dev/permission" {
            break message["params"].clone();
        }
    };
    let (output, stdout, stderr) = run(fixture.dev(&["ps"]));
    assert!(output.status.success(), "{stderr}");
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 3, "{stdout}");
    assert!(lines[1].starts_with(root), "{stdout}");
    let name = subagent_name("task-1");
    let row: Vec<&str> = lines[2].split_whitespace().collect();
    assert_eq!(
        row,
        [&name, "Explore", "the", "code", "(1", "tool", "call)"],
        "{stdout}"
    );
    assert_eq!(lines[0].find("NAME"), lines[2].find(&name), "{stdout}");
    assert_eq!(lines[0].find("TASK"), lines[2].find("Explore"), "{stdout}");

    client.send(
        "dev/permissionReply",
        json!({ "root": root, "id": permission["id"], "option_id": "allow" }),
    );
    loop {
        let message = client.read();
        if message["id"] == send && message.get("method").is_none() {
            break;
        }
    }
    let (_, stdout, _) = run(fixture.dev(&["ps"]));
    assert_eq!(stdout.lines().count(), 2, "{stdout}");
}

#[test]
fn logs_show_a_running_subagent() {
    let fixture = Fixture::new("runsub");
    let root = fixture.root();
    let mut client = fixture.client();
    let send = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": "[subagent] go" }),
    );
    let permission = loop {
        let message = client.read();
        if message["method"] == "dev/permission" {
            break message["params"].clone();
        }
    };
    let name = subagent_name("task-1");
    let running = format!("▸ subagent  {name} · Explore the code");
    let running = running.as_str();
    let (output, stdout, stderr) = run(fixture.dev(&["logs", "-p", root]));
    assert!(output.status.success(), "{stderr}");
    assert!(stdout.lines().any(|line| line == running), "{stdout}");

    let mut follow = fixture.dev(&["logs", "-f", "-p", root]);
    let mut child = follow.stdout(Stdio::piped()).spawn().unwrap();
    let mut lines = Lines::new(child.stdout.take().unwrap());
    lines.wait_for("? permission requested: Write agent_output.txt", 1);
    client.send(
        "dev/permissionReply",
        json!({ "root": root, "id": permission["id"], "option_id": "allow" }),
    );
    loop {
        let message = client.read();
        if message["id"] == send && message.get("method").is_none() {
            break;
        }
    }
    lines.wait_for("✓ edit  agent_output.txt:1", 1);
    assert_eq!(client.call("dev/shutdown", json!({}))["result"], json!({}));
    lines.wait_for_end();
    let seen: Vec<&str> = lines.seen.iter().map(String::as_str).collect();
    let at = |wanted: &str| seen.iter().position(|line| *line == wanted);
    assert_eq!(
        seen.iter().filter(|line| **line == running).count(),
        1,
        "printed once as it runs: {seen:#?}"
    );
    let done = at(&format!(
        "✓ subagent  {name} · Explore the code  (2 tool calls)"
    ));
    assert!(at(running) < done && done.is_some(), "{seen:#?}");
    assert!(child.wait().unwrap().success());
}

#[test]
fn ps_shows_the_model_and_effort() {
    let fixture = Fixture::with_agent("ps-config", " --config");
    let root = fixture.root();
    let mut client = fixture.client();
    client.turn(root, "hi");
    let ps = || {
        let (output, stdout, stderr) = run(fixture.dev(&["ps"]));
        assert!(output.status.success(), "{stderr}");
        stdout
            .lines()
            .nth(1)
            .unwrap()
            .split_whitespace()
            .map(String::from)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        ps(),
        [
            root, "main", "custom", "Sonnet", "Medium", "Default", "idle", "1", "0", "1"
        ]
    );
    for (id, value) in [("model", "haiku"), ("mode", "plan")] {
        client.call(
            "dev/setConfig",
            json!({ "root": root, "id": id, "value": value }),
        );
    }
    assert_eq!(
        ps(),
        [
            root, "main", "custom", "Haiku", "-", "Plan", "idle", "1", "0", "1"
        ]
    );
}

/// Collects a child's stdout lines on a thread, so a test can wait for one with a timeout.
struct Lines {
    lines: mpsc::Receiver<String>,
    seen: Vec<String>,
}

impl Lines {
    fn new(stdout: impl Read + Send + 'static) -> Self {
        let (sender, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if sender.send(line.unwrap()).is_err() {
                    return;
                }
            }
        });
        Self {
            lines,
            seen: Vec::new(),
        }
    }

    /// Waits until `wanted` has been printed `count` times.
    fn wait_for(&mut self, wanted: &str, count: usize) {
        while self.seen.iter().filter(|line| *line == wanted).count() < count {
            match self.lines.recv_timeout(TIMEOUT) {
                Ok(line) => self.seen.push(line),
                Err(e) => panic!("{e} waiting for {wanted:?}; got {:#?}", self.seen),
            }
        }
    }

    fn wait_for_end(&mut self) {
        loop {
            match self.lines.recv_timeout(TIMEOUT) {
                Ok(line) => self.seen.push(line),
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
                Err(e) => panic!("{e} waiting for the end; got {:#?}", self.seen),
            }
        }
    }
}

#[test]
fn logs_follow() {
    let fixture = Fixture::new("follow");
    let root = fixture.root();
    let mut client = fixture.client();
    client.turn(root, "first");

    let mut follow = fixture.dev(&["logs", "-f", "-p", root]);
    let mut child = follow
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = Lines::new(child.stdout.take().unwrap());
    let done = "✓ edit  agent_output.txt:1";
    // The replay's last line: from here on the CLI is subscribed.
    lines.wait_for(done, 1);
    let replayed = lines.seen.len();

    client.turn(root, "second");
    lines.wait_for(done, 2);
    assert_eq!(client.call("dev/shutdown", json!({}))["result"], json!({}));
    lines.wait_for_end();
    assert_eq!(
        lines.seen[replayed..],
        [
            "",
            "❯ second",
            "┊ thinking",
            "ECHO:second",
            "working on it",
            "",
            "▸ edit  agent_output.txt:1",
            "? permission requested: Write agent_output.txt",
            "",
            "PERMISSION:allow",
            "",
            done,
        ]
    );
    let status = child.wait().unwrap();
    assert!(status.success());
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert!(stderr.contains("closed the connection"), "{stderr}");
}

#[test]
fn top_prints_once_when_not_a_terminal() {
    let fixture = Fixture::new("top");
    let root = fixture.root();
    let (output, stdout, _) = run(fixture.dev(&["top"]));
    assert!(output.status.success());
    assert_eq!(stdout, "no sessions\n");

    let mut client = fixture.client();
    client.turn(root, "hi");
    let (output, stdout, stderr) = run(fixture.dev(&["top"]));
    assert!(output.status.success(), "{stderr}");
    assert!(!stdout.contains('\x1b'), "{stdout:?}");
    let lines: Vec<Vec<&str>> = stdout
        .lines()
        .map(|l| l.split_whitespace().collect())
        .collect();
    assert_eq!(lines.len(), 2, "{stdout}");
    assert_eq!(
        lines[0],
        [
            "ROOT", "NAME", "AGENT", "MODEL", "STATE", "TIME", "TOOLS", "CTX", "COST", "CPU",
            "MEM", "REVIEW", "DOING"
        ]
    );
    assert_eq!(
        lines[1][..9],
        [root, "main", "custom", "-", "idle", "-", "1", "0%", "$0.25"],
        "{stdout}"
    );
    assert!(lines[1][9].ends_with('%'), "{stdout}");
    assert_eq!(lines[1][11], "1", "{stdout}");

    let send = client.send(
        "dev/send",
        json!({ "root": root, "raw": true, "note": "[subagent] go" }),
    );
    let permission = loop {
        let message = client.read();
        if message["method"] == "dev/permission" {
            break message["params"].clone();
        }
    };
    let (_, stdout, _) = run(fixture.dev(&["top"]));
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 3, "{stdout}");
    assert!(lines[1].starts_with(root), "{stdout}");
    assert!(lines[1].contains(" working "), "{stdout}");
    assert!(lines[1].ends_with("waiting for permission"), "{stdout}");
    let subagent: Vec<&str> = lines[2].split_whitespace().collect();
    assert_eq!(subagent.len(), 6, "{stdout}");
    assert_eq!(subagent[0], subagent_name("task-2"), "{stdout}");
    assert!(subagent[1].ends_with('s'), "{stdout}");
    assert_eq!(subagent[2], "1", "{stdout}");
    assert_eq!(lines[0].find("DOING"), lines[2].find("Explore"), "{stdout}");
    assert!(lines[2].ends_with(" Explore the code"), "{stdout}");

    client.send(
        "dev/permissionReply",
        json!({ "root": root, "id": permission["id"], "option_id": "allow" }),
    );
    loop {
        let message = client.read();
        if message["id"] == send && message.get("method").is_none() {
            break;
        }
    }
}

#[test]
fn logs_show_compactions_in_one_line() {
    let fixture = Fixture::new("compact");
    let root = fixture.root();
    let mut client = fixture.client();
    client.turn(root, "hi");

    let mut follow = fixture.dev(&["logs", "-f", "-p", root]);
    let mut child = follow.stdout(Stdio::piped()).spawn().unwrap();
    let mut lines = Lines::new(child.stdout.take().unwrap());
    lines.wait_for("✓ edit  agent_output.txt:1", 1);
    let replayed = lines.seen.len();
    client.turn(root, "/compact");
    client.turn(root, "/compact [fail]");
    lines.wait_for("compaction failed: Conversation too long", 1);
    assert_eq!(
        lines.seen[replayed..],
        [
            "",
            "❯ /compact",
            "compacting…",
            "context compacted  1.0k → 300",
            "",
            "❯ /compact [fail]",
            "compacting…",
            "compaction failed: Conversation too long",
        ]
    );
    let _ = child.kill();
    let _ = child.wait();

    let (output, stdout, stderr) = run(fixture.dev(&["logs", "-p", root]));
    assert!(output.status.success(), "{stderr}");
    assert!(!stdout.contains("said hi"), "{stdout}");
    assert!(
        stdout.ends_with(
            "\n\n❯ /compact\ncontext compacted  1.0k → 300\n\n\
             ❯ /compact [fail]\ncompaction failed: Conversation too long\n"
        ),
        "{stdout}"
    );

    let legacy = Fixture::with_agent("compact-tool", " --legacy-compaction");
    legacy.client().turn(legacy.root(), "/compact");
    let (_, stdout, _) = run(legacy.dev(&["logs", "-p", legacy.root()]));
    assert_eq!(stdout, "❯ /compact\ncontext compacted  412k → 38k\n");
}

#[test]
fn review_lists_the_files_waiting() {
    let fixture = Fixture::new("review");
    let root = fixture.root();
    let mut client = fixture.client();
    client.turn(root, "edit\n[write sub/a.txt] a\\nb\\n");
    std::fs::write(fixture.repo.join("bin.dat"), [0, 1, 2]).unwrap();

    let (output, stdout, stderr) = run(fixture.dev(&["review", "-p", root]));
    assert!(output.status.success(), "{stderr}");
    assert_eq!(
        stdout,
        "A  1  agent_output.txt\nA  1  bin.dat  (binary)\nA  1  sub/a.txt\n"
    );
    let mut from_subdir = fixture.dev(&["review"]);
    from_subdir.current_dir(fixture.repo.join("sub"));
    let (_, implicit, _) = run(from_subdir);
    assert_eq!(implicit, stdout);

    let (_, ps, _) = run(fixture.dev(&["ps"]));
    assert_eq!(
        ps.lines().nth(1).unwrap().split_whitespace().last(),
        Some("3"),
        "{ps}"
    );
    let approved = client.call("dev/approve", json!({ "root": root, "all": true }));
    assert_eq!(approved["result"]["hunks"], 0, "{approved}");
    let (output, stdout, _) = run(fixture.dev(&["review", "-p", root]));
    assert!(output.status.success());
    assert_eq!(stdout, "nothing to review\n");
    let (_, ps, _) = run(fixture.dev(&["ps"]));
    assert_eq!(
        ps.lines().nth(1).unwrap().split_whitespace().last(),
        Some("-"),
        "{ps}"
    );

    // REVIEW counts files: here two, of three hunks.
    client.turn(root, "again\n[write sub/a.txt] A\\nb\\nc\\nD\\n");
    let (_, stdout, _) = run(fixture.dev(&["review", "-p", root]));
    assert_eq!(stdout, "M  1  agent_output.txt\nM  2  sub/a.txt\n");
    let (_, ps, _) = run(fixture.dev(&["ps"]));
    assert_eq!(
        ps.lines().nth(1).unwrap().split_whitespace().last(),
        Some("2"),
        "{ps}"
    );
}

#[test]
fn sessions_in_ps_top_and_logs() {
    let fixture = Fixture::new("sessions");
    let root = fixture.root();
    let mut client = fixture.client();
    client.turn(root, "main says hi");
    let created = client.call(
        "dev/session/create",
        json!({ "root": root, "mode": "blank" }),
    );
    assert_eq!(created["result"]["name"], "oak", "{created}");
    client.turn_in(root, "oak", "oak says hi");

    let send = client.send(
        "dev/send",
        json!({ "root": root, "session": "oak", "raw": true, "note": "[subagent] go" }),
    );
    let permission = loop {
        let message = client.read();
        if message["method"] == "dev/permission" {
            break message["params"].clone();
        }
    };
    let sub = format!("oak/{}", subagent_name("task-2"));
    let (output, stdout, stderr) = run(fixture.dev(&["ps"]));
    assert!(output.status.success(), "{stderr}");
    let lines: Vec<Vec<&str>> = stdout
        .lines()
        .map(|l| l.split_whitespace().collect())
        .collect();
    assert_eq!(
        lines[1..],
        [
            vec![root, "main", "custom", "-", "-", "-", "idle", "1", "0", "1"],
            vec![
                "oak", "custom", "-", "-", "-", "waiting", "1", "0", "session,", "blank"
            ],
            vec![&sub, "Explore", "the", "code", "(1", "tool", "call)"],
        ],
        "{stdout}"
    );
    let rows: Vec<&str> = stdout.lines().collect();
    assert_eq!(rows[0].find("NAME"), rows[2].find("oak"), "{stdout}");
    assert_eq!(rows[0].find("NAME"), rows[3].find(&sub), "{stdout}");

    let (output, stdout, stderr) = run(fixture.dev(&["top"]));
    assert!(output.status.success(), "{stderr}");
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 4, "{stdout}");
    assert!(lines[1].starts_with(root), "{stdout}");
    let oak: Vec<&str> = lines[2].split_whitespace().collect();
    assert_eq!(oak[..3], ["oak", "custom", "-"], "{stdout}");
    assert_eq!(oak[3], "waiting", "{stdout}");
    assert!(lines[2].ends_with("waiting for permission"), "{stdout}");
    assert_eq!(
        lines[3].split_whitespace().next(),
        Some(sub.as_str()),
        "{stdout}"
    );

    client.send(
        "dev/permissionReply",
        json!({ "root": root, "session": "oak", "id": permission["id"], "option_id": "allow" }),
    );
    loop {
        let message = client.read();
        if message["id"] == send && message.get("method").is_none() {
            break;
        }
    }

    let logs = |name: &str| {
        let (output, stdout, stderr) = run(fixture.dev(&["logs", name, "-p", root]));
        assert!(output.status.success(), "{name}: {stderr}");
        stdout
    };
    let (_, main, _) = run(fixture.dev(&["logs", "-p", root]));
    assert!(main.starts_with("❯ main says hi\n"), "{main}");
    assert!(!main.contains("oak says hi"), "{main}");
    assert_eq!(logs("main"), main);
    let oak = logs("oak");
    assert!(oak.starts_with("❯ oak says hi\n"), "{oak}");
    assert!(
        oak.contains("❯ [subagent] go\n") && !oak.contains("main says hi"),
        "{oak}"
    );
    assert_eq!(
        logs(&sub),
        "┊ sub thinking\nSUB:looking\n\n✓ read  Read sub-2-1.rs\n✓ read  Read sub-2-2.rs\n\n\
         SUB:done\n"
    );

    let (output, _, stderr) = run(fixture.dev(&["logs", "fir", "-p", root]));
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr.contains("nor a session named fir; the sessions are: main, oak"),
        "{stderr}"
    );
    let (output, _, stderr) = run(fixture.dev(&["logs", "fir/x", "-p", root]));
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr.contains("no session named fir"), "{stderr}");
}

/// Knows the harness `fake` (dev's `custom` when told so), connected once
/// `connect fake` ran.
const PLUGIN: &str = r#"#!/bin/sh
d="$(dirname "$0")"
case "$1" in
list)
  if [ -e "$d/connected" ]; then c=true; else c=false; fi
  printf '{"ok":true,"harnesses":[{"harness":"fake","connected":%s}]}\n' "$c"
  ;;
connect)
  if [ "$2" != fake ]; then
    echo '{"ok":false,"error":"no such harness","hint":"try fake"}'
    exit 1
  fi
  touch "$d/connected"
  echo '{"ok":true,"changed":["fake.json"]}'
  ;;
esac
"#;

#[test]
fn plugins_are_declared_in_the_config_file() {
    let dir = temp_dir("plugins");
    let socket = dir.join("d.sock");
    let config = dir.join("config.toml");
    std::fs::write(&config, "# mine\n[editor]\nkeep = 1\n").unwrap();
    let hippo = [
        "plugins",
        "add",
        "hippo",
        "--list",
        "hippo --agent connect --list",
        "--connect",
        "hippo --agent connect {harness}",
        "--statusline",
        "hippo statusline",
        "--statusline-interval",
        "5",
        "--statusline-env",
        "HIPPO_PIXEL=1",
        "--connect-arg",
        "claude=--no-statusline",
    ];
    let (output, stdout, stderr) = run(dev(&socket, &hippo));
    assert!(output.status.success(), "{stderr}");
    assert!(
        stdout.contains("dev-daemon is not running: it reads the config file when it starts"),
        "{stdout}"
    );
    let text = std::fs::read_to_string(&config).unwrap();
    assert!(text.starts_with("# mine\n[editor]\nkeep = 1\n"), "{text}");
    for line in [
        "[plugins.hippo]",
        "list = \"hippo --agent connect --list\"",
        "connect = \"hippo --agent connect {harness}\"",
        "statusline = \"hippo statusline\"",
        "statusline_interval = 5\n",
        "statusline_env = { HIPPO_PIXEL = \"1\" }",
        "connect_args = { claude = [\"--no-statusline\"] }",
    ] {
        assert!(text.contains(line), "{line} in {text}");
    }
    for args in [
        &["plugins", "add", "x", "--list", "a"][..],
        &["plugins", "add", "x", "--list", "'a", "--connect", "b"],
        &["plugins", "add", "x y", "--list", "a", "--connect", "b"],
        &[
            "plugins",
            "add",
            "x",
            "--list",
            "a",
            "--connect",
            "b",
            "--env",
            "X",
        ],
        &["plugins", "connect", "x"],
        &["plugins", "connect", "x", "claude", "--now"],
        &["plugins", "bogus"],
        &[
            "plugins",
            "add",
            "x",
            "--list",
            "a",
            "--connect",
            "b",
            "--statusline-interval",
            "2",
        ],
        &[
            "plugins",
            "add",
            "x",
            "--list",
            "a",
            "--connect",
            "b",
            "--statusline",
            "s",
            "--statusline-interval",
            "0",
        ],
    ] {
        let (output, _, stderr) = run(dev(&socket, args));
        assert_eq!(output.status.code(), Some(2), "{args:?}: {stderr}");
    }
    let (output, _, stderr) = run(dev(&socket, &["plugins", "remove", "nope"]));
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr.contains("no plugin nope is declared"), "{stderr}");
    let (output, _, _) = run(dev(&socket, &["plugins", "remove", "hippo"]));
    assert!(output.status.success());
    let text = std::fs::read_to_string(&config).unwrap();
    assert!(
        !text.contains("hippo") && text.contains("keep = 1"),
        "{text}"
    );
    let (output, _, stderr) = run(dev(&socket, &["plugins"]));
    assert!(!output.status.success());
    assert!(stderr.contains("dev-daemon is not running"), "{stderr}");
    let _ = std::fs::remove_dir_all(&dir);

    let fixture = Fixture::new("plugins-daemon");
    let script = fixture.dir.join("plugin");
    std::fs::write(&script, PLUGIN).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let (output, stdout, _) = run(fixture.dev(&["plugins"]));
    assert!(output.status.success());
    assert!(stdout.starts_with("no plugins declared in "), "{stdout}");
    let list = format!("{} list", script.display());
    let connect = format!("{} connect {{harness}}", script.display());
    let (output, stdout, stderr) = run(fixture.dev(&[
        "plugins",
        "add",
        "fake",
        "--list",
        &list,
        "--connect",
        &connect,
        "--harness-name",
        "custom=fake",
    ]));
    assert!(output.status.success(), "{stderr}");
    assert!(stdout.starts_with("declared fake in "), "{stdout}");
    assert!(stdout.contains("\nfake\n"), "{stdout}");
    let state = |stdout: &str, harness: &str| {
        stdout
            .lines()
            .find(|l| l.split_whitespace().next() == Some(harness))
            .map(|l| l.split_whitespace().skip(1).collect::<Vec<_>>().join(" "))
            .unwrap_or_else(|| panic!("no {harness} in {stdout}"))
    };
    assert_eq!(state(&stdout, "custom"), "not connected");
    assert_eq!(state(&stdout, "opencode"), "unsupported");

    let (output, stdout, stderr) = run(fixture.dev(&["plugins", "connect", "fake", "custom"]));
    assert!(output.status.success(), "{stderr}");
    assert!(
        stdout.starts_with("fake connected to custom; its agents restart"),
        "{stdout}"
    );
    assert!(stdout.contains("  changed: [\"fake.json\"]"), "{stdout}");
    let (_, stdout, _) = run(fixture.dev(&["plugins"]));
    assert_eq!(state(&stdout, "custom"), "connected");
    let (output, stdout, _) = run(fixture.dev(&["plugins", "connect", "fake", "custom"]));
    assert!(output.status.success());
    assert!(
        stdout.starts_with("fake is connected to custom already: nothing ran"),
        "{stdout}"
    );
    let (output, stdout, _) =
        run(fixture.dev(&["plugins", "connect", "fake", "custom", "--force"]));
    assert!(output.status.success());
    assert!(stdout.starts_with("fake connected to custom;"), "{stdout}");
    let (output, _, stderr) = run(fixture.dev(&["plugins", "connect", "fake", "claude"]));
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr.contains("cannot connect fake to claude: no such harness\nhint: try fake"),
        "{stderr}"
    );
    let (output, _, stderr) = run(fixture.dev(&["plugins", "forget", "fake", "custom"]));
    assert!(output.status.success(), "{stderr}");

    let (output, _, _) = run(fixture.dev(&["plugins", "remove", "fake"]));
    assert!(output.status.success());
    let (_, stdout, _) = run(fixture.dev(&["plugins"]));
    assert!(stdout.starts_with("no plugins declared in "), "{stdout}");
}

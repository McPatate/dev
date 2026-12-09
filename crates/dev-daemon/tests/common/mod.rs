//! The harness of the daemon's integration tests: a private daemon on a temp
//! socket and state dir, with the fake agent, and a client of its wire.
#![allow(dead_code)]

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

pub fn temp_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    let dir = std::env::temp_dir().join(format!("dev-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

pub fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .current_dir(dir)
        .args(args)
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?} failed");
}

/// Runs git without the fixture's hooks, which `git status` would run.
pub fn git_out(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(dir)
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?} failed");
    String::from_utf8(output.stdout).unwrap()
}

/// Builds the fake agent example once per test run and returns its path: cargo
/// replaces the executable even when it is fresh, under an agent being spawned.
pub fn fake_agent() -> &'static Path {
    static AGENT: OnceLock<PathBuf> = OnceLock::new();
    AGENT.get_or_init(build_fake_agent)
}

pub fn build_fake_agent() -> PathBuf {
    build(&["--example", "fake_agent"], "fake_agent")
}

/// Builds `dev`, whose `dev mcp` the daemon gives its agents, once per test run.
pub fn dev_cli() -> &'static Path {
    static DEV: OnceLock<PathBuf> = OnceLock::new();
    DEV.get_or_init(|| build(&["-p", "dev-cli", "--bin", "dev"], "dev"))
}

fn build(target: &[&str], name: &str) -> PathBuf {
    let output = Command::new(env!("CARGO"))
        .arg("build")
        .args(target)
        .args(["--message-format=json", "--manifest-path"])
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
                .filter(|e| Path::new(e).file_name().is_some_and(|f| f == name))
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| panic!("cargo did not report the {name} executable"))
}

pub struct Client {
    pub reader: BufReader<UnixStream>,
    pub writer: UnixStream,
    pub next_id: u64,
    pub notifications: Vec<Value>,
    /// Every message read by [`Client::find`], in arrival order.
    pub seen: Vec<Value>,
    pub answered: Vec<Value>,
}

impl Client {
    pub fn connect(socket: &Path) -> Self {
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
            seen: Vec::new(),
            answered: Vec::new(),
        }
    }

    pub fn send(&mut self, method: &str, params: Value) -> u64 {
        self.next_id += 1;
        let body =
            json!({ "jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params })
                .to_string();
        write!(self.writer, "Content-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        self.writer.flush().unwrap();
        self.next_id
    }

    pub fn read(&mut self) -> Value {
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
    pub fn wait(&mut self, id: u64) -> Value {
        loop {
            let message = self.read();
            if message["id"] == id {
                return message;
            }
            assert!(message.get("id").is_none(), "unexpected response {message}");
            self.notifications.push(message);
        }
    }

    /// Calls `method` and returns its whole response, an error one too.
    pub fn call_raw(&mut self, method: &str, params: Value) -> Value {
        let id = self.send(method, params);
        self.wait(id)
    }

    pub fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.send(method, params);
        let response = self.wait(id);
        assert!(
            response.get("error").is_none(),
            "{method} failed: {response}"
        );
        response["result"].clone()
    }

    /// Returns the first message in [`Client::seen`] matching `pred`, reading more if none does.
    pub fn find(&mut self, pred: impl Fn(&Value) -> bool) -> Value {
        if let Some(message) = self.seen.iter().find(|m| pred(m)) {
            return message.clone();
        }
        loop {
            let message = self.read();
            self.seen.push(message.clone());
            if pred(&message) {
                return message;
            }
        }
    }

    pub fn position(&self, pred: impl Fn(&Value) -> bool) -> usize {
        self.seen.iter().position(pred).expect("message not seen")
    }

    pub fn response(&mut self, id: u64) -> Value {
        self.find(|m| m["id"] == id && m.get("method").is_none())
    }

    pub fn update(&mut self, pred: impl Fn(&Value) -> bool) -> Value {
        self.find(|m| m["method"] == "dev/update" && pred(&m["params"]["update"]))["params"]
            ["update"]
            .clone()
    }

    /// Waits for a permission request not answered yet, i.e. a turn blocked on it.
    pub fn permission(&mut self) -> Value {
        let answered = self.answered.clone();
        let permission =
            self.find(|m| {
                m["method"] == "dev/permission" && !answered.contains(&m["params"]["id"])
            })["params"]
                .clone();
        self.answered.push(permission["id"].clone());
        permission
    }

    pub fn allow(&mut self, permission: &Value) {
        self.send(
            "dev/permissionReply",
            json!({
                "root": permission["root"], "session": permission["session"],
                "id": permission["id"], "option_id": "allow",
            }),
        );
    }

    pub fn started_notes(&self) -> Vec<Value> {
        updates(&self.seen)
            .into_iter()
            .filter(|u| u["kind"] == "turn_started")
            .map(|u| u["note"].clone())
            .collect()
    }

    /// Runs a `dev/send` turn, allowing the one permission the fake agent asks for.
    pub fn turn(&mut self, params: Value) -> (Value, Vec<Value>) {
        let root = params["root"].clone();
        // The daemon names a root resolved.
        let named = root
            .as_str()
            .and_then(|root| std::fs::canonicalize(root).ok())
            .map_or_else(|| root.clone(), |root| json!(root));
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
                assert_eq!(permission["root"], named);
                assert_eq!(permission["title"], "Write agent_output.txt");
                assert_eq!(permission["tool_call_id"], "call-1");
                assert_eq!(permission["options"][0]["kind"], "allow_once");
                let option = permission["options"][0]["id"].clone();
                let reply = self.send(
                    "dev/permissionReply",
                    json!({
                        "root": root, "session": permission["session"],
                        "id": permission["id"], "option_id": option,
                    }),
                );
                let response = self.wait(reply);
                assert_eq!(response["result"], json!({}), "{response}");
            }
            self.notifications.push(message);
        }
    }
}

pub fn updates(notifications: &[Value]) -> Vec<Value> {
    notifications
        .iter()
        .filter(|n| n["method"] == "dev/update")
        .map(|n| n["params"]["update"].clone())
        .collect()
}

pub fn echoed_prompt(updates: &[Value]) -> String {
    updates
        .iter()
        .filter(|u| u["kind"] == "message")
        .find_map(|u| u["text"].as_str().unwrap().strip_prefix("ECHO:"))
        .expect("no echo")
        .to_owned()
}

pub struct Daemon(pub Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
    }
}

pub fn spawn_daemon(
    socket: &Path,
    args: &str,
    idle_stop: Option<&str>,
    env: &[(String, String)],
) -> Daemon {
    let mut command = Command::new(env!("CARGO_BIN_EXE_dev-daemon"));
    command
        .env("DEV_SOCKET", socket)
        .env("DEV_DATA_DIR", socket.with_file_name("data"))
        .env("DEV_CONFIG", socket.with_file_name("config.toml"))
        .env_remove("DEV_PLUGIN_TIMEOUT_MS")
        .env("DEV_AGENT_CMD", format!("{}{args}", fake_agent().display()))
        .env("DEV_MCP_COMMAND", dev_cli())
        .env_remove("DEV_MESSAGE_HOPS")
        .env_remove("DEV_MESSAGE_MODE")
        .env_remove("DEV_IDLE_STOP_SECS")
        .env_remove("DEV_AGENT_APPROVALS")
        .env_remove("DEV_REMOTE_BIND")
        .env_remove("DEV_REMOTE_TOKEN")
        .env("DEV_PREVENT_SLEEP", "0")
        .envs(env.iter().map(|(key, value)| (key, value)))
        .stdin(Stdio::null());
    if let Some(seconds) = idle_stop {
        command.env("DEV_IDLE_STOP_SECS", seconds);
    }
    Daemon(command.spawn().unwrap())
}

/// A daemon on a fresh git repo whose `main.rs` has an uncommitted edit. The repo
/// then requires signed commits that cannot be signed, and its hooks fail and
/// leave `hook-ran` in the fixture's directory.
pub struct Fixture {
    pub dir: PathBuf,
    pub repo: PathBuf,
    pub socket: PathBuf,
    pub args: String,
    pub idle_stop: Option<&'static str>,
    /// Set in the daemon's environment, from the next [`Fixture::restart`] on.
    pub env: Vec<(String, String)>,
    pub daemon: Daemon,
}

impl Fixture {
    pub fn new(tag: &str) -> Self {
        Self::with_agent(tag, "")
    }

    /// A fixture whose agent does not advertise steering, so raw sends queue.
    pub fn without_steering(tag: &str) -> Self {
        Self::with_agent(tag, " --no-steering")
    }

    pub fn with_agent(tag: &str, args: &str) -> Self {
        Self::stopping_idle(tag, args, None)
    }

    /// A fixture whose daemon runs with `env` set, from its start.
    pub fn with_env(tag: &str, args: &str, env: &[(&str, &str)]) -> Self {
        let mut fixture = Self::with_agent(tag, args);
        fixture.env = env
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        fixture.restart(false);
        fixture
    }

    /// A fixture whose daemon has `DEV_IDLE_STOP_SECS` set to `idle_stop`.
    pub fn stopping_idle(tag: &str, args: &str, idle_stop: Option<&'static str>) -> Self {
        let dir = temp_dir(tag);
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
        git(&repo, &["config", "commit.gpgsign", "true"]);
        git(&repo, &["config", "gpg.program", "false"]);
        for hook in [
            "pre-commit",
            "post-commit",
            "reference-transaction",
            "post-index-change",
        ] {
            let path = repo.join(".git/hooks").join(hook);
            let script = format!(
                "#!/bin/sh\ntouch '{}'\nexit 1\n",
                dir.join("hook-ran").display()
            );
            std::fs::write(&path, script).unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let socket = dir.join("d.sock");
        let daemon = spawn_daemon(&socket, args, idle_stop, &[]);
        Self {
            dir,
            repo,
            socket,
            args: args.to_owned(),
            idle_stop,
            env: Vec::new(),
            daemon,
        }
    }

    /// Stops the daemon, with `dev/shutdown` or else SIGKILL, and starts a new one
    /// on the same state directory.
    pub fn restart(&mut self, kill: bool) {
        if kill {
            self.daemon.0.kill().unwrap();
        } else {
            self.client().call("dev/shutdown", json!({}));
        }
        self.daemon.0.wait().unwrap();
        self.daemon = spawn_daemon(&self.socket, &self.args, self.idle_stop, &self.env);
    }

    pub fn root(&self) -> &str {
        self.repo.to_str().unwrap()
    }

    pub fn client(&self) -> Client {
        Client::connect(&self.socket)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.daemon.0.kill();
        let _ = self.daemon.0.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

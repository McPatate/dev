//! A `pi --mode rpc` child: JSONL commands in, responses and events out.

use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{mpsc, oneshot};

const GATE: &str = include_str!("gate.ts");

pub struct Pi {
    stdin: tokio::sync::Mutex<ChildStdin>,
    /// Waiters for command responses; None once pi's output ended.
    pending: Mutex<Option<HashMap<String, oneshot::Sender<Value>>>>,
    next: AtomicU64,
    _child: Child,
}

impl Pi {
    /// Starts pi in `cwd`, on session `session` if given (an id or a file), and
    /// returns it with its events: every record that is not a command response.
    pub async fn spawn(
        cwd: &Path,
        session: Option<&str>,
    ) -> Result<(std::sync::Arc<Self>, mpsc::UnboundedReceiver<Value>)> {
        let program = std::env::var("PI_ACP_PI").unwrap_or_else(|_| "pi".into());
        let mut command = Command::new(&program);
        command
            .args(["--mode", "rpc", "--extension"])
            .arg(gate()?)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true);
        if let Some(session) = session {
            command.args(["--session", session]);
        }
        let mut child = command
            .spawn()
            .with_context(|| format!("cannot start {program}"))?;
        let stdin = child.stdin.take().context("no stdin")?;
        let stdout = child.stdout.take().context("no stdout")?;
        let pi = std::sync::Arc::new(Self {
            stdin: tokio::sync::Mutex::new(stdin),
            pending: Mutex::new(Some(HashMap::new())),
            next: AtomicU64::new(0),
            _child: child,
        });
        let (events, receiver) = mpsc::unbounded_channel();
        let reader = std::sync::Arc::downgrade(&pi);
        tokio::spawn(async move {
            // pi splits records on LF only; `lines` does the same.
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(record) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                let Some(pi) = reader.upgrade() else { break };
                if record["type"] == "response"
                    && let Some(id) = record["id"].as_str()
                    && let Some(waiter) = pi
                        .pending
                        .lock()
                        .unwrap()
                        .as_mut()
                        .and_then(|p| p.remove(id))
                {
                    let _ = waiter.send(record);
                    continue;
                }
                if events.send(record).is_err() {
                    break;
                }
            }
            if let Some(pi) = reader.upgrade() {
                pi.pending.lock().unwrap().take();
            }
        });
        Ok((pi, receiver))
    }

    pub async fn send(&self, record: &Value) -> Result<()> {
        let mut line = serde_json::to_vec(record)?;
        line.push(b'\n');
        let mut stdin = self.stdin.lock().await;
        stdin.write_all(&line).await?;
        stdin.flush().await?;
        Ok(())
    }

    /// Runs `command` and returns its response's `data`.
    pub async fn call(&self, mut command: Value) -> Result<Value> {
        let id = format!("pi-acp-{}", self.next.fetch_add(1, Ordering::Relaxed));
        command["id"] = id.clone().into();
        let (sender, receiver) = oneshot::channel();
        self.pending
            .lock()
            .unwrap()
            .as_mut()
            .context("pi exited")?
            .insert(id, sender);
        self.send(&command).await?;
        let response = receiver.await.context("pi exited")?;
        if response["success"] != true {
            bail!(
                "pi {}: {}",
                command["type"].as_str().unwrap_or_default(),
                response["error"].as_str().unwrap_or("failed")
            );
        }
        Ok(response["data"].clone())
    }

    pub async fn answer(&self, id: &str, answer: Value) -> Result<()> {
        let mut record = json!({ "type": "extension_ui_response", "id": id });
        if let (Some(record), Some(answer)) = (record.as_object_mut(), answer.as_object()) {
            record.extend(answer.clone());
        }
        self.send(&record).await
    }
}

/// The gate extension's file, written once per version (renamed into place so
/// concurrent adapters never load a partial file).
fn gate() -> Result<std::path::PathBuf> {
    let dir = std::env::temp_dir();
    let path = dir.join(format!("pi-acp-gate-{}.ts", env!("CARGO_PKG_VERSION")));
    if std::fs::read_to_string(&path).is_ok_and(|text| text == GATE) {
        return Ok(path);
    }
    let partial = dir.join(format!("pi-acp-gate-{}.ts.tmp", std::process::id()));
    std::fs::write(&partial, GATE)?;
    std::fs::rename(&partial, &path)?;
    Ok(path)
}

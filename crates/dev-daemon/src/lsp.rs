//! Language servers run here for an editor on another host, which has the
//! files of a root of this host open (see [`crate::files`]): the server needs
//! the files, so it runs where they are, and its messages are carried to the
//! editor and back. The paths in them are this host's: the editor rewrites
//! them.
//!
//! A server belongs to the connection that started it and stops with it.
//! Requests are handled concurrently, so each message sent to a server carries
//! its number `n` from 0, and is written in that order.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::BufReader;
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot};

use crate::state::{Outbox, Outgoing, lock};
use crate::wire::{self, RpcError};

#[derive(Deserialize)]
pub struct Start {
    /// The server's command and its arguments.
    command: Vec<String>,
}

#[derive(Deserialize)]
pub struct Send {
    id: u64,
    n: u64,
    /// As JSON text, as what the server writes is told: a relay then carries
    /// it without reading it.
    message: String,
}

#[derive(Deserialize)]
pub struct Stop {
    id: u64,
}

struct Running {
    input: mpsc::UnboundedSender<Value>,
    /// The number of the next message to write, and those that came ahead of it.
    next: u64,
    early: BTreeMap<u64, Value>,
    /// Dropped with the server's entry: the process is killed then.
    _stop: oneshot::Sender<()>,
}

type Table = Arc<Mutex<HashMap<(u64, u64), Running>>>;

#[derive(Default)]
pub struct Servers {
    ids: AtomicU64,
    running: Table,
}

impl Servers {
    /// `dev/lsp/start`: runs a language server in `root` for the connection
    /// `conn`. What it writes goes to `outbox` as `dev/lsp/message`
    /// notifications, and `dev/lsp/exit` once it is gone.
    pub fn start(
        &self,
        conn: u64,
        outbox: &Outbox,
        root: &Path,
        start: Start,
    ) -> Result<Value, RpcError> {
        let Some((program, args)) = start.command.split_first() else {
            return Err(RpcError::invalid_params("command names the server to run"));
        };
        let mut child = Command::new(program)
            .args(args)
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| RpcError::new(format!("cannot run {program} here: {error}")))?;
        let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(RpcError::new(format!("cannot talk to {program}")));
        };
        let id = self.ids.fetch_add(1, Ordering::Relaxed) + 1;
        let (input, mut queued) = mpsc::unbounded_channel::<Value>();
        let (stop, stopped) = oneshot::channel::<()>();
        tokio::spawn(async move {
            while let Some(message) = queued.recv().await {
                if wire::write_message(&mut stdin, &message).await.is_err() {
                    break;
                }
            }
        });
        let root = root.to_path_buf();
        let table = self.running.clone();
        let outbox = outbox.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            let read = async {
                while let Ok(Some(message)) = wire::read_message(&mut reader).await {
                    let params = json!({ "id": id, "root": root, "message": message.to_string() });
                    let told = wire::notification("dev/lsp/message", params);
                    if outbox.send(Outgoing::Message(told)).is_err() {
                        break;
                    }
                }
            };
            tokio::select! {
                () = read => {}
                _ = stopped => {}
            }
            let _ = child.kill().await;
            lock(&table).remove(&(conn, id));
            let gone = wire::notification("dev/lsp/exit", json!({ "id": id, "root": root }));
            let _ = outbox.send(Outgoing::Message(gone));
        });
        let running = Running {
            input,
            next: 0,
            early: BTreeMap::new(),
            _stop: stop,
        };
        lock(&self.running).insert((conn, id), running);
        Ok(json!({ "id": id }))
    }

    /// `dev/lsp/send`: a message for a server of the connection `conn`.
    pub fn send(&self, conn: u64, send: Send) -> Result<Value, RpcError> {
        let mut table = lock(&self.running);
        let running = table
            .get_mut(&(conn, send.id))
            .ok_or_else(|| RpcError::new("this language server is not running"))?;
        let message = serde_json::from_str(&send.message)
            .map_err(|error| RpcError::invalid_params(format!("message: {error}")))?;
        running.early.insert(send.n, message);
        while let Some(message) = running.early.remove(&running.next) {
            running.next += 1;
            let _ = running.input.send(message);
        }
        Ok(json!({}))
    }

    /// `dev/lsp/stop`.
    pub fn stop(&self, conn: u64, stop: &Stop) -> Value {
        lock(&self.running).remove(&(conn, stop.id));
        json!({})
    }

    /// Stops the servers of a connection that closed.
    pub fn disconnect(&self, conn: u64) {
        lock(&self.running).retain(|(owner, _), _| *owner != conn);
    }
}

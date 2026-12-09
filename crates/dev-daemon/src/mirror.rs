//! A peer's conversations mirrored here, so that they outlive it: what each
//! of its sessions stored is copied as it grows to
//! `mirrors/<peer>/sessions/` of the state directory, laid out as this
//! daemon's own `sessions/` (see [`crate::store`]).
//!
//! The peer serves it with two requests that only read what it stored:
//! `dev/mirror/sessions` lists its sessions, `dev/mirror/tail` gives the
//! updates one stored after a `seq`. A mirror is behind its conversation by
//! what the peer has not stored yet: the message being streamed.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::peers::Socket;
use crate::state::Daemon;
use crate::store::{self, Saved, Store};
use crate::wire::RpcError;

/// How often the sessions of the workspaces a peer is busy with are read again.
const EVERY: Duration = Duration::from_secs(2);

/// `dev/mirror/sessions`: every session this daemon has stored, the main one
/// of a root under the id 0.
pub fn sessions(daemon: &Daemon) -> Value {
    let mut sessions = Vec::new();
    for stored in daemon.stored_roots() {
        let root = &stored.root;
        sessions.push(json!({ "root": root, "id": 0, "name": dev_socket::MAIN_SESSION }));
        let spelled = daemon.spelled(root);
        for (id, _, saved) in store::sessions(&daemon.stored(root), &spelled) {
            sessions.push(json!({ "root": root, "id": id, "name": saved.name }));
        }
    }
    json!({ "sessions": sessions })
}

#[derive(Deserialize)]
pub struct Tail {
    root: PathBuf,
    #[serde(default)]
    id: u64,
    /// The last `seq` the mirror has.
    #[serde(default)]
    seq: u64,
    /// See [`store::tail`].
    #[serde(default)]
    at: u64,
}

/// `dev/mirror/tail`: what the session stored after `seq`.
pub async fn tail(daemon: &Daemon, asked: Tail) -> Result<Value, RpcError> {
    let Tail { root, id, seq, at } = asked;
    let root = store::resolve(&root);
    let spelled = daemon.spelled(&root);
    let dir = session_dir(&daemon.stored(&root), id);
    let read = tokio::task::spawn_blocking(move || store::tail(&dir, &spelled, seq, at)).await;
    let tail = read
        .map_err(|error| RpcError::new(error.to_string()))?
        .map_err(|error| RpcError::new(format!("cannot read the transcript: {error}")))?;
    Ok(json!({ "updates": tail.updates, "seq": tail.seq, "at": tail.at }))
}

fn session_dir(main: &Path, id: u64) -> PathBuf {
    match id {
        0 => main.to_path_buf(),
        id => store::session_dir(main, id),
    }
}

/// A session of the peer, as far as it is mirrored.
struct Followed {
    store: Store,
    saved: Saved,
    seq: u64,
    at: u64,
    /// A tail was asked and not answered yet.
    asked: bool,
}

enum Asked {
    Roots,
    Sessions,
    Tail(PathBuf, u64),
}

/// Mirrors under `mirrors` what the peer behind `socket` stores, until the
/// connection closes.
pub async fn follow(mirrors: &Path, socket: &mut Socket) {
    let sessions_dir = mirrors.join("sessions");
    let mut followed: HashMap<(PathBuf, u64), Followed> = HashMap::new();
    // The roots of the peer's last `dev/roots`: where something may be stored.
    let mut busy: HashSet<PathBuf> = HashSet::new();
    let mut asked: HashMap<u64, Asked> = HashMap::new();
    let mut requests = 0u64;
    let send = |socket: &mut Socket, id: u64, method: &str, params: Value| {
        socket.send(
            &json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }).to_string(),
        );
    };
    requests += 1;
    asked.insert(requests, Asked::Roots);
    send(socket, requests, "dev/watch", json!({}));
    requests += 1;
    asked.insert(requests, Asked::Sessions);
    send(socket, requests, "dev/mirror/sessions", json!({}));

    let mut tick = tokio::time::interval(EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        // The sessions to read again, once this event is taken in.
        let mut stale: Vec<(PathBuf, u64)> = Vec::new();
        tokio::select! {
            text = socket.incoming.recv() => {
                let Some(text) = text else { return };
                let Ok(message) = serde_json::from_str::<Value>(&text) else { continue };
                let answered = message["id"].as_u64().and_then(|id| asked.remove(&id));
                let roots = match (&answered, message["method"].as_str()) {
                    (Some(Asked::Roots), _) => Some(&message["result"]["roots"]),
                    (None, Some("dev/roots")) => Some(&message["params"]["roots"]),
                    _ => None,
                };
                if let Some(roots) = roots {
                    busy = roots
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|root| root["root"].as_str().map(PathBuf::from))
                        .collect();
                    // A session may have been made since they were listed.
                    requests += 1;
                    asked.insert(requests, Asked::Sessions);
                    send(socket, requests, "dev/mirror/sessions", json!({}));
                }
                match answered {
                    Some(Asked::Sessions) => {
                        let listed = message["result"]["sessions"].as_array();
                        for session in listed.into_iter().flatten() {
                            let (Some(root), Some(id)) = (session["root"].as_str(), session["id"].as_u64()) else {
                                continue;
                            };
                            let key = (PathBuf::from(root), id);
                            let name = session["name"].as_str().filter(|_| id != 0);
                            let known = followed.contains_key(&key);
                            let entry = followed.entry(key.clone()).or_insert_with(|| open(&sessions_dir, &key.0, id));
                            entry.saved.name = name.map(str::to_owned);
                            if !known || busy.contains(&key.0) {
                                stale.push(key);
                            }
                        }
                    }
                    Some(Asked::Tail(root, id)) => {
                        if let Some(session) = followed.get_mut(&(root, id)) {
                            session.asked = false;
                            let result = &message["result"];
                            for update in result["updates"].as_array().into_iter().flatten() {
                                if let Some(seq) = update["seq"].as_u64().filter(|seq| *seq > session.seq) {
                                    session.store.append(seq, &session.saved, update);
                                    session.seq = seq;
                                }
                            }
                            session.at = result["at"].as_u64().unwrap_or(0);
                        }
                    }
                    _ => {}
                }
            }
            _ = tick.tick() => {
                stale.extend(followed.keys().filter(|(root, _)| busy.contains(root)).cloned());
            }
        }
        for key in stale {
            let Some(session) = followed.get_mut(&key) else {
                continue;
            };
            if std::mem::replace(&mut session.asked, true) {
                continue;
            }
            requests += 1;
            let params =
                json!({ "root": key.0, "id": key.1, "seq": session.seq, "at": session.at });
            asked.insert(requests, Asked::Tail(key.0, key.1));
            send(socket, requests, "dev/mirror/tail", params);
        }
    }
}

/// The mirror of the session `id` of the peer's `root`, at the `seq` it reached.
fn open(sessions: &Path, root: &Path, id: u64) -> Followed {
    let dir = session_dir(&store::dir(sessions, root), id);
    let seq = store::tail(&dir, root, 0, 0).map_or(0, |tail| tail.seq);
    Followed {
        store: Store::at(dir, root),
        saved: Saved::default(),
        seq,
        // Of the peer's transcript, which nothing here tells: it is read whole once.
        at: 0,
        asked: false,
    }
}

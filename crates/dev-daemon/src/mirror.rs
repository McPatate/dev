//! A peer's conversations mirrored here, so that they outlive it: what each
//! of its sessions stored is copied as it grows to
//! `mirrors/<peer>/sessions/` of the state directory, laid out as this
//! daemon's own `sessions/` (see [`crate::store`]).
//!
//! The peer serves it with two requests that only read what it stored:
//! `dev/mirror/sessions` lists its sessions, `dev/mirror/tail` gives the
//! updates one stored after a `seq`. A mirror is behind its conversation by
//! what the peer has not stored yet: the message being streamed.
//!
//! A session here can take over a mirrored one while its peer cannot be
//! reached (see `takeover` in [`crate::sessions`]). The peer has to learn of
//! it, or its session would go on beside the one that replaced it: a fence is
//! kept for it in `peers/<peer>.fences.json`, and delivered with
//! `dev/mirror/supersede` as soon as the peer is reached, until it
//! acknowledges it.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::conversation::Conversation;
use crate::peers::{Peers, Socket};
use crate::state::{Daemon, Root};
use crate::store::{self, Saved, Store};
use crate::wire::RpcError;
use crate::workspaces::bases;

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

/// A mirrored session, as [`mirrored`] found it.
pub struct Mirrored {
    pub id: u64,
    pub name: String,
    pub updates: Vec<Value>,
}

/// `dev/mirror/kept`: the sessions of the peers that are mirrored here, which
/// a session of this host can take over: each with its peer, whether that
/// peer is reached now, its root there and its name.
pub fn kept(daemon: &Daemon) -> Value {
    let mut sessions = Vec::new();
    for (peer, reached) in daemon.peers.reached() {
        let Some((mirror, _)) = daemon.peers.kept(&peer) else {
            continue;
        };
        let stored = mirror.join("sessions");
        for (root, with_main) in store::kept(&stored) {
            let entry = |name: &str| json!({ "peer": peer, "reached": reached, "root": root, "name": name });
            if with_main {
                sessions.push(entry(dev_socket::MAIN_SESSION));
            }
            let main = store::dir(&stored, &root);
            for (id, _, saved) in store::sessions(&main, &root) {
                sessions.push(entry(&saved.name.unwrap_or_else(|| id.to_string())));
            }
        }
    }
    json!({ "sessions": sessions })
}

/// What is mirrored here of the session `session` (its name or its id, the
/// main one when `None`) of the root `root` of `peer`.
pub fn mirrored(
    peers: &Peers,
    peer: &str,
    root: &Path,
    session: Option<&str>,
) -> Result<Mirrored, RpcError> {
    let (mirror, _) = peers
        .kept(peer)
        .ok_or_else(|| RpcError::new(format!("there is no peer named {peer}")))?;
    let main = store::dir(&mirror.join("sessions"), root);
    let session = session.unwrap_or(dev_socket::MAIN_SESSION);
    let (id, name, dir) = if session == dev_socket::MAIN_SESSION || session == "0" {
        (0, dev_socket::MAIN_SESSION.to_owned(), main)
    } else {
        store::sessions(&main, root)
            .into_iter()
            .find(|(id, _, saved)| {
                id.to_string() == session || saved.name.as_deref() == Some(session)
            })
            .map(|(id, dir, saved)| (id, saved.name.unwrap_or_default(), dir))
            .ok_or_else(|| {
                RpcError::new(format!(
                    "no session {session} of {} on {peer} is mirrored here",
                    root.display()
                ))
            })?
    };
    let updates = store::tail(&dir, root, 0, 0)
        .map_err(|error| RpcError::new(format!("cannot read the mirror: {error}")))?
        .updates;
    if updates.is_empty() {
        return Err(RpcError::new(format!(
            "nothing of {name} of {} on {peer} is mirrored here",
            root.display()
        )));
    }
    Ok(Mirrored { id, name, updates })
}

/// A session of a peer that a session here took over.
#[derive(Serialize, Deserialize, PartialEq)]
pub struct Fence {
    root: PathBuf,
    #[serde(default)]
    id: u64,
    /// The session that took it over, for its transcript.
    by: String,
    /// The last update of it that session knows.
    #[serde(default)]
    seq: u64,
}

fn fences(path: &Path) -> Vec<Fence> {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn keep_fences(path: &Path, fences: &[Fence]) {
    let written = if fences.is_empty() {
        match std::fs::remove_file(path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    } else {
        store::write_private(
            path,
            &serde_json::to_vec_pretty(fences).expect("fences serialize"),
        )
    };
    if let Err(error) = written {
        tracing::warn!("cannot write {}: {error}", path.display());
    }
}

/// Keeps a fence for the session `id` of the root `root` of `peer`, which
/// [`follow`] delivers.
pub fn fence(peers: &Peers, peer: &str, root: &Path, id: u64, by: &str, seq: u64) {
    let Some((_, path)) = peers.kept(peer) else {
        return;
    };
    let mut kept = fences(&path);
    kept.retain(|fence| !(fence.root == root && fence.id == id));
    kept.push(Fence {
        root: root.to_path_buf(),
        id,
        by: by.to_owned(),
        seq,
    });
    keep_fences(&path, &kept);
}

/// `dev/mirror/supersede`: the session a [`Fence`] names, and the fence.
pub fn fenced(root: &Root, fence: &Fence) -> Result<(Arc<Conversation>, String, u64), RpcError> {
    let session = (fence.id != 0).then(|| fence.id.to_string());
    let conversation = root.session(session.as_deref())?;
    Ok((conversation, fence.by.clone(), fence.seq))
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
    Supersede(Fence),
    Host,
    /// For the tree at that path here, see [`bases`].
    Head(PathBuf),
}

/// Whether `url` is a link of the web: all a peer may have opened here.
pub fn link(url: &str) -> bool {
    (url.starts_with("https://") || url.starts_with("http://"))
        && !url.chars().any(|c| c.is_control() || c.is_whitespace())
}

/// Opens the link `url`, which an editor on a peer asked for, with what opens
/// links for the user here (`DEV_OPEN_CMD`, else the system's).
fn open_link(url: &str) {
    if !link(url) {
        return;
    }
    let default = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let program = std::env::var("DEV_OPEN_CMD").unwrap_or_else(|_| default.to_owned());
    let spawned = std::process::Command::new(&program)
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    match spawned {
        // Reaped apart: the opener may outlive the request by long.
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(error) => tracing::warn!("cannot run {program} to open a link: {error}"),
    }
}

/// Mirrors under `mirrors` what the peer `name` behind `socket` stores,
/// delivers the fences kept for it at `fenced`, and asks it what the trees
/// here are based on there, until the connection closes.
pub async fn follow(
    daemon: &Daemon,
    name: &str,
    mirrors: &Path,
    fenced: &Path,
    socket: &mut Socket,
) {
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
    requests += 1;
    asked.insert(requests, Asked::Host);
    send(socket, requests, "dev/host", json!({}));
    // The peer's id, once it said it.
    let mut host: Option<String> = None;
    let mut recheck = daemon.peers.recheck.subscribe();

    let mut tick = tokio::time::interval(EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        // The sessions to read again, once this event is taken in.
        let mut stale: Vec<(PathBuf, u64)> = Vec::new();
        // The bases to ask for again.
        let mut moved = false;
        tokio::select! {
            Ok(()) = recheck.changed() => moved = true,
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
                moved = message["method"] == "dev/workspaces/changed";
                if message["method"] == "dev/open" {
                    open_link(message["params"]["url"].as_str().unwrap_or_default());
                }
                match answered {
                    Some(Asked::Host) => {
                        if let Some(id) = message["result"]["id"].as_str() {
                            daemon.peers.learned(name, id);
                            host = Some(id.to_owned());
                            moved = true;
                        }
                    }
                    Some(Asked::Head(tree)) => {
                        if message.get("error").is_none() {
                            bases::seen(daemon, &tree, &message["result"]).await;
                        }
                    }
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
                    Some(Asked::Supersede(delivered)) => {
                        // Refused, it is not asked again: its session is gone there.
                        let mut kept = fences(fenced);
                        kept.retain(|fence| *fence != delivered);
                        keep_fences(fenced, &kept);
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
                for fence in fences(fenced) {
                    let waiting = asked.values().any(|asked| matches!(asked, Asked::Supersede(sent) if *sent == fence));
                    if !waiting {
                        requests += 1;
                        send(socket, requests, "dev/mirror/supersede", json!(fence));
                        asked.insert(requests, Asked::Supersede(fence));
                    }
                }
            }
        }
        if let Some(host) = host.as_ref().filter(|_| moved) {
            for (tree, params) in bases::asks(daemon, host) {
                requests += 1;
                asked.insert(requests, Asked::Head(tree));
                send(socket, requests, "dev/tree/head", params);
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

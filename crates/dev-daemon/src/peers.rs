//! Peer daemons: the other hosts' dev-daemons this one reaches, declared as
//! `[peers.NAME]` in dev's config file, each with the token of its remote
//! control (see [`crate::remote`]) in `peers/NAME.token` of the state directory.
//!
//! A request addressed to a peer is relayed to it, and so is what the peer
//! sends back. It is addressed by its `root`, spelled `dev://NAME/path` where
//! `/path` is the root on the peer, or by a `host` of its params when it has
//! no root. Each client connection has its own connection to the peer (see
//! [`Peers::forward`]): what the peer keeps per connection (who is subscribed
//! to what, who watches, who is there to answer a permission) is then kept for
//! this daemon's clients one by one, with nothing to track here.
//!
//! In what a peer sends, every `root` is spelled back as `dev://NAME/path`, and
//! a notification names the peer as its `host`. The other paths are the
//! peer's own: the client knows which host they came from.

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dev_socket::ws::{OP_TEXT, RemoteUrl, accept_key, base64_encode, encode_frame, fill_random};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};
use tokio::task::AbortHandle;

use crate::mirror;
use crate::remote::IDLE_TIMEOUT;
use crate::state::{Daemon, Outbox, Outgoing, lock};
use crate::wire::{self, RpcError};
use crate::ws::{self, End};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const RETRY_MIN: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(30);
/// How long a peer has to answer [`Peers::ask`]: a bundle may be long to make.
const ASK_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Deserialize, Default)]
struct File {
    #[serde(default)]
    peers: BTreeMap<String, Declared>,
}

#[derive(Deserialize)]
struct Declared {
    /// `ws://host:port` of the peer's remote control.
    url: String,
    /// New work goes to this peer while it is reachable; the clients apply it.
    #[serde(default)]
    prefer: bool,
}

/// Where a peer is and what opens it.
#[derive(Clone)]
struct Target {
    url: RemoteUrl,
    token: Option<String>,
}

#[derive(Clone, PartialEq, Eq)]
enum Link {
    Connecting,
    Connected,
    Unreachable(String),
}

struct Peer {
    url: String,
    prefer: bool,
    target: Result<Target, String>,
    link: Link,
    /// Its [`Peers::id`], once it said it.
    id: Option<String>,
    /// The task that keeps [`Peer::link`] true.
    watch: Option<AbortHandle>,
}

struct Relay {
    id: u64,
    requests: mpsc::UnboundedSender<Value>,
}

#[derive(Default)]
struct State {
    peers: BTreeMap<String, Peer>,
    /// By client connection and peer.
    relays: HashMap<(u64, String), Relay>,
    relays_made: u64,
}

pub struct Peers {
    /// What names this host to the others whatever they call it: made once,
    /// kept in `host-id` of the state directory.
    pub id: String,
    /// Wakes the watch of each peer to ask again what the trees here are
    /// based on there, see [`crate::bases`].
    pub recheck: watch::Sender<()>,
    config: Option<PathBuf>,
    tokens: PathBuf,
    /// Where each peer's conversations are mirrored, see [`crate::mirror`].
    mirrors: PathBuf,
    state: Mutex<State>,
}

impl Peers {
    pub fn new(config: Option<PathBuf>, state_dir: &Path) -> Self {
        Self {
            id: host_id(&state_dir.join("host-id")),
            recheck: watch::Sender::new(()),
            config,
            tokens: state_dir.join("peers"),
            mirrors: state_dir.join("mirrors"),
            state: Mutex::default(),
        }
    }

    /// Reads the peers of the config file again and watches each of them. The
    /// relays already open keep the peer they were opened to.
    pub fn reload(&self, daemon: &Arc<Daemon>) -> Value {
        let declared = declared(self.config.as_deref());
        let mut state = lock(&self.state);
        for peer in state.peers.values() {
            if let Some(watch) = &peer.watch {
                watch.abort();
            }
        }
        state.peers = declared
            .into_iter()
            .map(|(name, Declared { url, prefer })| {
                let target = RemoteUrl::parse(&url).map(|url| Target {
                    token: url.token.clone().or_else(|| self.token(&name)),
                    url,
                });
                let (link, watch) = match &target {
                    Ok(target) => {
                        let task =
                            tokio::spawn(watch(daemon.clone(), name.clone(), target.clone()));
                        (Link::Connecting, Some(task.abort_handle()))
                    }
                    Err(error) => (Link::Unreachable(error.clone()), None),
                };
                let peer = Peer {
                    url,
                    prefer,
                    target,
                    link,
                    id: None,
                    watch,
                };
                (name, peer)
            })
            .collect();
        list(&state)
    }

    fn token(&self, name: &str) -> Option<String> {
        let token = std::fs::read_to_string(self.tokens.join(format!("{name}.token"))).ok()?;
        let token = token.trim();
        (!token.is_empty()).then(|| token.to_owned())
    }

    /// `dev/peers`: the peers and whether each is reachable.
    pub fn list(&self) -> Value {
        list(&lock(&self.state))
    }

    fn set_link(&self, daemon: &Daemon, name: &str, link: Link) {
        let listed = {
            let mut state = lock(&self.state);
            match state.peers.get_mut(name) {
                Some(peer) if peer.link != link => peer.link = link,
                _ => return,
            }
            list(&state)
        };
        daemon.tell_watchers("dev/peers/changed", listed);
    }

    /// Keeps the id the peer `name` gave for itself.
    pub fn learned(&self, name: &str, id: &str) {
        if let Some(peer) = lock(&self.state).peers.get_mut(name) {
            peer.id = Some(id.to_owned());
        }
    }

    /// The name here of the peer whose id is `id`.
    pub fn named(&self, id: &str) -> Option<String> {
        let state = lock(&self.state);
        let mut named = state.peers.iter();
        named
            .find(|(_, peer)| peer.id.as_deref() == Some(id))
            .map(|(name, _)| name.clone())
    }

    /// Asks the peer `name` one thing over a connection of its own.
    pub async fn ask(&self, name: &str, method: &str, params: Value) -> Result<Value, RpcError> {
        let target = lock(&self.state)
            .peers
            .get(name)
            .and_then(|peer| peer.target.clone().ok())
            .ok_or_else(|| RpcError::new(format!("there is no peer named {name}")))?;
        let unreachable = |why: String| RpcError::new(format!("{name} is unreachable: {why}"));
        let mut socket = Socket::connect(&target)
            .await
            .map_err(|error| unreachable(error.to_string()))?;
        socket.send(
            &json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }).to_string(),
        );
        loop {
            let text = tokio::time::timeout(ASK_TIMEOUT, socket.incoming.recv())
                .await
                .map_err(|_| unreachable("no answer".to_owned()))?
                .ok_or_else(|| unreachable("the connection closed".to_owned()))?;
            let Ok(mut message) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            if message["id"] != 1 {
                continue;
            }
            return match message.get("error") {
                Some(error) => Err(RpcError::new(
                    error["message"].as_str().unwrap_or("it failed").to_owned(),
                )),
                None => Ok(message["result"].take()),
            };
        }
    }

    /// Sends a request of the client connection `conn` to the peer `host`,
    /// over that connection's relay to it, opened if need be. The answer goes
    /// to `outbox` under the same id, as does what the peer notifies of from
    /// then on; an error answers it if the peer cannot be reached or goes away.
    pub fn forward(
        self: &Arc<Self>,
        conn: u64,
        outbox: &Outbox,
        host: String,
        id: Value,
        method: &str,
        params: Value,
    ) {
        let mut state = lock(&self.state);
        let target = match state.peers.get(&host).map(|peer| peer.target.clone()) {
            Some(Ok(target)) => target,
            Some(Err(error)) => {
                drop(state);
                return refuse(outbox, &id, &format!("the address of {host}: {error}"));
            }
            None => {
                drop(state);
                return refuse(outbox, &id, &format!("there is no peer named {host}"));
            }
        };
        let key = (conn, host);
        if !state.relays.contains_key(&key) {
            state.relays_made += 1;
            let relay = state.relays_made;
            let (requests, queue) = mpsc::unbounded_channel();
            tokio::spawn(run_relay(
                self.clone(),
                key.clone(),
                relay,
                target,
                outbox.clone(),
                queue,
            ));
            state.relays.insert(
                key.clone(),
                Relay {
                    id: relay,
                    requests,
                },
            );
        }
        // Sent with the lock held: a relay that ends leaves the map first, so
        // it sees every request sent to it.
        let request = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        let _ = state.relays[&key].requests.send(request);
    }

    /// Where the peer `name` is mirrored and where what is owed to it is
    /// kept, whether it is still declared or not.
    pub fn kept(&self, name: &str) -> Option<(PathBuf, PathBuf)> {
        valid_name(name).then(|| {
            (
                self.mirrors.join(name),
                self.tokens.join(format!("{name}.fences.json")),
            )
        })
    }

    /// The peers declared, each with whether it is reached now.
    pub fn reached(&self) -> Vec<(String, bool)> {
        lock(&self.state)
            .peers
            .iter()
            .map(|(name, peer)| (name.clone(), peer.link == Link::Connected))
            .collect()
    }

    /// Closes the relays of a client connection that went away.
    pub fn disconnect(&self, conn: u64) {
        lock(&self.state).relays.retain(|(of, _), _| *of != conn);
    }

    fn forget(&self, key: &(u64, String), relay: u64) {
        let mut state = lock(&self.state);
        if state.relays.get(key).is_some_and(|held| held.id == relay) {
            state.relays.remove(key);
        }
    }
}

/// The id kept at `path`, made if there is none.
fn host_id(path: &Path) -> String {
    if let Ok(id) = std::fs::read_to_string(path)
        && !id.trim().is_empty()
    {
        return id.trim().to_owned();
    }
    let mut bytes = [0u8; 8];
    let _ = fill_random(&mut bytes);
    let id: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Err(error) = std::fs::write(path, &id) {
        tracing::warn!("cannot keep this host's id: {error}");
    }
    id
}

fn refuse(outbox: &Outbox, id: &Value, why: &str) {
    let _ = outbox.send(Outgoing::Message(wire::error_response(
        id,
        &RpcError::new(why),
    )));
}

fn list(state: &State) -> Value {
    let peers: Vec<Value> = state
        .peers
        .iter()
        .map(|(name, peer)| {
            let (link, error) = match &peer.link {
                Link::Connecting => ("connecting", None),
                Link::Connected => ("connected", None),
                Link::Unreachable(error) => ("unreachable", Some(error)),
            };
            json!({
                "name": name,
                "id": peer.id,
                "url": peer.url,
                "prefer": peer.prefer,
                "state": link,
                "error": error,
            })
        })
        .collect();
    json!({ "peers": peers })
}

fn declared(config: Option<&Path>) -> BTreeMap<String, Declared> {
    let Some(path) = config else {
        return BTreeMap::new();
    };
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) => {
            if error.kind() != io::ErrorKind::NotFound {
                tracing::warn!("cannot read {}: {error}", path.display());
            }
            return BTreeMap::new();
        }
    };
    let mut peers = match toml_edit::de::from_str::<File>(&text) {
        Ok(file) => file.peers,
        Err(error) => {
            tracing::warn!("invalid [peers] in {}: {error}", path.display());
            return BTreeMap::new();
        }
    };
    peers.retain(|name, _| {
        let valid = valid_name(name);
        if !valid {
            tracing::warn!("ignoring the peer {name:?}: a name is letters, digits, - and _");
        }
        valid
    });
    peers
}

/// A peer's name is part of a root and of a file name.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The peer the params address, which are then as that peer expects them:
/// without their `host`, their `root` a path of its own.
pub fn route(params: &mut Value) -> Option<String> {
    let fields = params.as_object_mut()?;
    let named = match fields.remove("host") {
        Some(Value::String(host)) => Some(host),
        Some(other) => {
            fields.insert("host".into(), other);
            None
        }
        None => None,
    };
    let rooted = match fields.get_mut("root") {
        Some(Value::String(root)) => match split(root) {
            Some((host, path)) => {
                let (host, path) = (host.to_owned(), path.to_owned());
                *root = path;
                Some(host)
            }
            None => None,
        },
        _ => None,
    };
    named.or(rooted)
}

/// The host and the path of a `dev://host/path` root.
fn split(root: &str) -> Option<(&str, &str)> {
    let rest = root.strip_prefix("dev://")?;
    let path = rest.find('/')?;
    Some(rest.split_at(path))
}

/// Spells every `root` of what `host` sent as `dev://host/path`.
fn qualify(value: &mut Value, host: &str) {
    match value {
        Value::Object(fields) => {
            for (key, value) in fields {
                match value {
                    Value::String(root) if key == "root" && root.starts_with('/') => {
                        *root = format!("dev://{host}{root}");
                    }
                    other => qualify(other, host),
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|item| qualify(item, host)),
        _ => {}
    }
}

/// Keeps the link of the peer `name` as it is, for `dev/peers`: connected
/// while a connection to it is open, tried again when it is not.
async fn watch(daemon: Arc<Daemon>, name: String, target: Target) {
    let mut retry = RETRY_MIN;
    loop {
        let lost = match Socket::connect(&target).await {
            Ok(mut socket) => {
                daemon.peers.set_link(&daemon, &name, Link::Connected);
                retry = RETRY_MIN;
                if let Some((mirror, fences)) = daemon.peers.kept(&name) {
                    mirror::follow(&daemon, &name, &mirror, &fences, &mut socket).await;
                }
                "the connection closed".to_owned()
            }
            Err(error) => error.to_string(),
        };
        daemon
            .peers
            .set_link(&daemon, &name, Link::Unreachable(lost));
        tokio::time::sleep(retry).await;
        retry = (retry * 2).min(RETRY_MAX);
    }
}

async fn run_relay(
    peers: Arc<Peers>,
    key: (u64, String),
    relay: u64,
    target: Target,
    outbox: Outbox,
    mut requests: mpsc::UnboundedReceiver<Value>,
) {
    let host = &key.1;
    // The ids of the requests the peer has not answered.
    let mut pending: Vec<Value> = Vec::new();
    let lost = match Socket::connect(&target).await {
        Ok(mut socket) => loop {
            tokio::select! {
                request = requests.recv() => match request {
                    Some(request) => {
                        pending.push(request["id"].clone());
                        socket.send(&request.to_string());
                    }
                    // The client went away, see `Peers::disconnect`.
                    None => return,
                },
                text = socket.incoming.recv() => match text {
                    Some(text) => {
                        let Ok(mut message) = serde_json::from_str::<Value>(&text) else {
                            continue;
                        };
                        qualify(&mut message, host);
                        if message.get("method").is_some() {
                            if let Some(params) = message.get_mut("params").and_then(Value::as_object_mut) {
                                params.insert("host".into(), host.as_str().into());
                            }
                        } else if let Some(id) = message.get("id") {
                            pending.retain(|waiting| waiting != id);
                        }
                        if outbox.send(Outgoing::Message(message)).is_err() {
                            break None;
                        }
                    }
                    None => break Some("the connection closed".to_owned()),
                },
                () = outbox.closed() => break None,
            }
        },
        Err(error) => Some(error.to_string()),
    };
    peers.forget(&key, relay);
    let Some(lost) = lost else {
        return;
    };
    requests.close();
    while let Some(request) = requests.recv().await {
        pending.push(request["id"].clone());
    }
    let why = format!("{host} is unreachable: {lost}");
    for id in &pending {
        refuse(&outbox, id, &why);
    }
    // What this client was subscribed to on the peer is gone with the relay.
    let _ = outbox.send(Outgoing::Message(wire::notification(
        "dev/peer/lost",
        json!({ "host": host, "error": lost }),
    )));
}

/// A WebSocket connection to a peer. It closes when dropped.
pub struct Socket {
    /// The text messages of the peer; closed with the connection.
    pub incoming: mpsc::UnboundedReceiver<String>,
    frames: mpsc::UnboundedSender<Vec<u8>>,
    mask: Mask,
    tasks: [AbortHandle; 2],
}

impl Drop for Socket {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

impl Socket {
    async fn connect(target: &Target) -> io::Result<Self> {
        tokio::time::timeout(CONNECT_TIMEOUT, Self::open(target))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "no answer"))?
    }

    async fn open(target: &Target) -> io::Result<Self> {
        let stream = TcpStream::connect(&target.url.host_port).await?;
        let _ = stream.set_nodelay(true);
        let (reader, mut writer) = stream.into_split();
        let mut reader = BufReader::new(reader);

        let mut nonce = [0u8; 16];
        fill_random(&mut nonce)?;
        let key = base64_encode(&nonce);
        let mut request = format!(
            "GET {} HTTP/1.1\r\n\
             Host: {}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: {key}\r\n\
             Sec-WebSocket-Version: 13\r\n",
            target.url.path, target.url.host_header
        );
        if let Some(token) = &target.token {
            request.push_str(&format!("Authorization: Bearer {token}\r\n"));
        }
        request.push_str("\r\n");
        writer.write_all(request.as_bytes()).await?;

        let mut line = String::new();
        reader.read_line(&mut line).await?;
        let status = line.trim().to_owned();
        if !status.starts_with("HTTP/1.1 101") {
            return Err(io::Error::other(if status.contains(" 401") {
                "it refused the token (see `dev peer add`)".to_owned()
            } else if status.is_empty() {
                "it closed the connection".to_owned()
            } else {
                format!("it is not a dev-daemon's remote control ({status})")
            }));
        }
        let mut accepted = false;
        loop {
            line.clear();
            if reader.read_line(&mut line).await? == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            let Some((name, value)) = line.trim_end().split_once(':') else {
                if line.trim_end().is_empty() {
                    break;
                }
                continue;
            };
            if name.trim().eq_ignore_ascii_case("sec-websocket-accept") {
                accepted = value.trim() == accept_key(&key);
            }
        }
        if !accepted {
            return Err(io::Error::other("it is not a WebSocket server"));
        }

        let mut mask = Mask::new()?;
        let (frames, mut queued) = mpsc::unbounded_channel::<Vec<u8>>();
        let write = tokio::spawn(async move {
            while let Some(frame) = queued.recv().await {
                if writer.write_all(&frame).await.is_err() {
                    break;
                }
            }
        });
        let (texts, incoming) = mpsc::unbounded_channel();
        let replies = frames.clone();
        let mut reply_mask = mask.fork();
        let read = tokio::spawn(async move {
            loop {
                let text =
                    ws::read_text(&mut reader, End::Client, IDLE_TIMEOUT, |opcode, payload| {
                        let frame = encode_frame(opcode, payload, Some(reply_mask.next()));
                        let _ = replies.send(frame);
                    })
                    .await;
                match text {
                    Ok(Some(text)) => {
                        if texts.send(text).is_err() {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(error) => {
                        tracing::debug!("a peer's connection ended: {error}");
                        break;
                    }
                }
            }
        });
        Ok(Self {
            incoming,
            frames,
            mask,
            tasks: [read.abort_handle(), write.abort_handle()],
        })
    }

    pub fn send(&mut self, text: &str) {
        let frame = encode_frame(OP_TEXT, text.as_bytes(), Some(self.mask.next()));
        let _ = self.frames.send(frame);
    }
}

/// The masks of a client's frames (RFC 6455 §5.3), which exist for browsers:
/// they keep a page from choosing the bytes a proxy sees. Between two daemons
/// they only have to be there, so one read of the OS random source seeds them.
struct Mask(u64);

impl Mask {
    fn new() -> io::Result<Self> {
        let mut seed = [0u8; 8];
        fill_random(&mut seed)?;
        Ok(Self(u64::from_ne_bytes(seed) | 1))
    }

    fn fork(&mut self) -> Self {
        let [a, b, c, d] = self.next();
        Self(self.0.rotate_left(17) ^ u64::from(u32::from_ne_bytes([a, b, c, d])) | 1)
    }

    fn next(&mut self) -> [u8; 4] {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        let [a, b, c, d, ..] = self.0.to_ne_bytes();
        [a, b, c, d]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_is_routed_by_its_root_or_its_host() {
        let mut params = json!({ "root": "dev://home/srv/repo", "session": "main" });
        assert_eq!(route(&mut params).as_deref(), Some("home"));
        assert_eq!(params, json!({ "root": "/srv/repo", "session": "main" }));

        let mut params = json!({ "host": "home", "refresh": true });
        assert_eq!(route(&mut params).as_deref(), Some("home"));
        assert_eq!(params, json!({ "refresh": true }));

        for local in [
            json!({ "root": "/srv/repo" }),
            json!({ "root": "dev" }),
            json!(null),
        ] {
            let mut params = local.clone();
            assert_eq!(route(&mut params), None);
            assert_eq!(params, local);
        }
    }

    #[test]
    fn what_a_peer_sends_has_its_roots_qualified() {
        let mut message = json!({
            "result": {
                "roots": [{ "root": "/srv/repo", "sessions": [{ "name": "main" }] }],
                "root": "/srv/repo",
                "path": "/srv/repo/src/lib.rs",
            }
        });
        qualify(&mut message, "home");
        assert_eq!(
            message,
            json!({
                "result": {
                    "roots": [{ "root": "dev://home/srv/repo", "sessions": [{ "name": "main" }] }],
                    "root": "dev://home/srv/repo",
                    "path": "/srv/repo/src/lib.rs",
                }
            })
        );
    }
}

//! Remote Control listener (HTTP PWA + RFC 6455 WebSocket JSON-RPC),
//! 256-bit token authentication, live config reload, notifications, and
//! OS idle-sleep inhibition while turns are active.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dev_socket::qr::QrCode;
use dev_socket::ws::{
    OP_CLOSE, OP_PING, OP_TEXT, accept_key, constant_time_eq, encode_frame, new_token,
    write_new_token,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;

use crate::notify::{self, Alert, NotifyConfig};
use crate::pwa;
use crate::server;
use crate::state::{Daemon, Outgoing, lock};
use crate::wire::{self, RpcError};
use crate::ws::{self, End};

const TOKEN_FILE: &str = "remote.token";
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 8 * 1024;
const HEADER_TIMEOUT: Duration = Duration::from_secs(5);
pub const PING_INTERVAL: Duration = Duration::from_secs(30);
/// See [`ws::read_text`]: three pings went unanswered.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(95);

#[derive(Deserialize, Default)]
struct FileRoot {
    #[serde(default)]
    remote: RemoteSection,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct RemoteSection {
    /// TCP `host:port` to listen on (`""` or absent disables the TCP listener).
    #[serde(default)]
    pub bind: Option<String>,
    /// External base URL (e.g. `http://10.8.0.1:7420`) used in QR codes and alert links.
    #[serde(default)]
    pub url: Option<String>,
    /// Keep the host awake (inhibit idle sleep) whenever `[remote]` is active or a turn runs.
    #[serde(default)]
    pub prevent_sleep: Option<bool>,
    #[serde(default)]
    pub notify: NotifyConfig,
}

struct ListenerSlot {
    generation: u64,
    addr: SocketAddr,
    listener: Option<TcpListener>,
    dropped_tx: Option<oneshot::Sender<()>>,
}

struct State {
    section: RemoteSection,
    bound: Option<SocketAddr>,
    bound_spec: Option<String>,
    bind_error: Option<String>,
    slot: Option<ListenerSlot>,
    next_listener_gen: u64,
    token: String,
    /// The connections of the remote listener, with the address each came from.
    remote_conns: HashMap<u64, IpAddr>,
}

pub struct Remote {
    config_path: Option<PathBuf>,
    token_path: PathBuf,
    state: Mutex<State>,
    last_input: Mutex<Instant>,
    /// Held across a rebind, so two reloads cannot interleave theirs.
    binding: tokio::sync::Mutex<()>,
    /// Bumped whenever the listener slot changed. A watch, not a `Notify`:
    /// [`serve`] must not miss a change made between its check and its wait.
    listener_changed: watch::Sender<u64>,
    auth_gen_tx: watch::Sender<u64>,
    auth_gen_rx: watch::Receiver<u64>,
}

impl Remote {
    pub fn load(config_path: Option<PathBuf>, state_dir: &Path) -> Arc<Self> {
        let token_path = state_dir.join(TOKEN_FILE);
        let token = load_or_create_token(&token_path);
        let section = read_section(config_path.as_deref());
        let (auth_gen_tx, auth_gen_rx) = watch::channel(0u64);
        Arc::new(Self {
            config_path,
            token_path,
            last_input: Mutex::new(Instant::now()),
            state: Mutex::new(State {
                section,
                bound: None,
                bound_spec: None,
                bind_error: None,
                slot: None,
                next_listener_gen: 0,
                token,
                remote_conns: HashMap::new(),
            }),
            binding: tokio::sync::Mutex::default(),
            listener_changed: watch::channel(0).0,
            auth_gen_tx,
            auth_gen_rx,
        })
    }

    /// Binds the configured TCP listener on startup (if `DEV_REMOTE_BIND` or `remote.bind` is set).
    pub async fn start_configured(&self) {
        if let Err(err) = self.apply_bind().await {
            tracing::warn!("remote listener failed to bind: {err}");
        }
    }

    /// Reloads `[remote]` from `config.toml` (and `$DEV_REMOTE_BIND`), rebinding if changed.
    pub async fn reload(&self, daemon: &Daemon) -> Result<Value, RpcError> {
        {
            let section = read_section(self.config_path.as_deref());
            lock(&self.state).section = section;
        }
        daemon.wake_changed();
        self.apply_bind().await.map_err(RpcError::new)?;
        Ok(self.status(false))
    }

    /// Rotates `remote.token`, disconnects existing remote WebSocket sessions, and returns new status.
    pub fn rotate_token(&self) -> Result<Value, RpcError> {
        if std::env::var_os("DEV_REMOTE_TOKEN")
            .as_ref()
            .is_some_and(|v| !v.is_empty())
        {
            return Err(RpcError::new(
                "DEV_REMOTE_TOKEN is set in the daemon's environment; unset it to rotate remote.token",
            ));
        }
        let fresh = generate_and_save_token(&self.token_path).map_err(|e| {
            RpcError::new(format!("cannot write {}: {e}", self.token_path.display()))
        })?;
        {
            let mut st = lock(&self.state);
            st.token = fresh;
        }
        let next = self.auth_gen_tx.borrow().wrapping_add(1);
        let _ = self.auth_gen_tx.send(next);
        Ok(self.status(true))
    }

    /// Returns `dev/remote/status`. Include raw token & pairing QR when `include_secret` is true
    /// (local Unix-socket CLI calls pass `include_secret: true`; remote browser calls omit it).
    pub fn status(&self, include_secret: bool) -> Value {
        let st = lock(&self.state);
        let desired = effective_bind(&st.section);
        let bound_str = st.bound.map(|a| a.to_string());
        let base_url = effective_base_url(&st.section, st.bound);
        let mut out = json!({
            "enabled": desired.is_some(),
            "bind": desired,
            "listening": bound_str,
            "error": st.bind_error,
            "url": base_url,
            "prevent_sleep": self.always_prevent_sleep_locked(&st),
            "connected_clients": st.remote_conns.len(),
            "notify": st.section.notify.summary(),
        });
        if include_secret {
            out["token"] = st.token.clone().into();
            if let Some(base) = &base_url {
                let pairing = format!("{}/#t={}", base.trim_end_matches('/'), st.token);
                if let Some(qr) = QrCode::encode(pairing.as_bytes()) {
                    out["qr_svg"] = qr.render_svg().into();
                    out["qr_unicode"] = qr.render_unicode().into();
                }
                out["pairing_url"] = pairing.into();
            }
        }
        out
    }

    pub fn is_remote_conn(&self, conn: u64) -> bool {
        lock(&self.state).remote_conns.contains_key(&conn)
    }

    pub fn always_prevent_sleep(&self) -> bool {
        let st = lock(&self.state);
        self.always_prevent_sleep_locked(&st)
    }

    fn always_prevent_sleep_locked(&self, st: &State) -> bool {
        if let Ok(v) = std::env::var("DEV_PREVENT_SLEEP") {
            let v = v.trim();
            if v == "1" || v.eq_ignore_ascii_case("true") {
                return true;
            }
            if v == "0" || v.eq_ignore_ascii_case("false") {
                return false;
            }
        }
        st.section
            .prevent_sleep
            .unwrap_or_else(|| st.bound.is_some())
    }

    pub fn notify_config(&self) -> (NotifyConfig, Option<String>) {
        let st = lock(&self.state);
        let base = effective_base_url(&st.section, st.bound);
        (st.section.notify.clone(), base)
    }

    pub async fn test_notify(&self) -> Result<Value, RpcError> {
        let (cfg, base) = self.notify_config();
        if !cfg.is_enabled() {
            return Err(RpcError::new(
                "no notification channels configured under [remote.notify]",
            ));
        }
        let alert = Alert {
            event: "test",
            workspace: "dev".into(),
            root: String::new(),
            session: "main".into(),
            agent: None,
            headline: "Remote Control test notification from dev-daemon".into(),
            detail: None,
            deep_link: base,
        };
        let errors = notify::send(&cfg, &alert).await;
        Ok(json!({
            "sent": errors.is_empty(),
            "errors": errors,
        }))
    }

    /// Fires an alert in the background when `[remote.notify]` is enabled.
    pub fn emit_alert(&self, alert: Alert) {
        let (cfg, _) = self.notify_config();
        if !cfg.is_enabled() {
            return;
        }
        tokio::spawn(async move {
            let _ = notify::send(&cfg, &alert).await;
        });
    }

    async fn apply_bind(&self) -> Result<(), String> {
        let _binding = self.binding.lock().await;
        let (desired, wait_dropped) = {
            let mut st = lock(&self.state);
            let desired = effective_bind(&st.section);
            if desired == st.bound_spec && (desired.is_none() || st.bound.is_some()) {
                return Ok(());
            }
            // Drop any active listener in `serve()` before binding the new address so
            // switching interfaces on the same port (e.g. 127.0.0.1:7420 -> 0.0.0.0:7420)
            // never races with EADDRINUSE.
            let wait_dropped = if st.slot.is_some() {
                let (tx, rx) = oneshot::channel();
                if let Some(slot) = st.slot.as_mut() {
                    if slot.listener.is_some() {
                        // Never taken by `serve()` yet — drop right here.
                        st.slot = None;
                        None
                    } else {
                        slot.dropped_tx = Some(tx);
                        st.next_listener_gen += 1;
                        Some(rx)
                    }
                } else {
                    None
                }
            } else {
                None
            };
            (desired, wait_dropped)
        };

        if let Some(rx) = wait_dropped {
            self.listener_changed.send_modify(|n| *n += 1);
            let _ = tokio::time::timeout(Duration::from_secs(2), rx).await;
        }

        let Some(addr_str) = desired else {
            let mut st = lock(&self.state);
            st.bound = None;
            st.bound_spec = None;
            st.bind_error = None;
            st.slot = None;
            st.next_listener_gen += 1;
            drop(st);
            let next = self.auth_gen_tx.borrow().wrapping_add(1);
            let _ = self.auth_gen_tx.send(next);
            self.listener_changed.send_modify(|n| *n += 1);
            tracing::info!("remote listener disabled");
            return Ok(());
        };

        match TcpListener::bind(&addr_str).await {
            Ok(listener) => {
                let bound = listener
                    .local_addr()
                    .map_err(|e| format!("cannot query local_addr: {e}"))?;
                let mut st = lock(&self.state);
                st.next_listener_gen += 1;
                let generation = st.next_listener_gen;
                st.bound = Some(bound);
                st.bound_spec = Some(addr_str);
                st.bind_error = None;
                st.slot = Some(ListenerSlot {
                    generation,
                    addr: bound,
                    listener: Some(listener),
                    dropped_tx: None,
                });
                drop(st);
                self.listener_changed.send_modify(|n| *n += 1);
                tracing::info!(addr = %bound, "remote control listening");
                Ok(())
            }
            Err(e) => {
                let msg = format!("cannot bind {addr_str}: {e}");
                let mut st = lock(&self.state);
                st.bound = None;
                st.bound_spec = None;
                st.bind_error = Some(msg.clone());
                st.slot = None;
                st.next_listener_gen += 1;
                drop(st);
                self.listener_changed.send_modify(|n| *n += 1);
                Err(msg)
            }
        }
    }

    fn take_listener(&self) -> Option<(u64, SocketAddr, TcpListener)> {
        let mut st = lock(&self.state);
        let slot = st.slot.as_mut()?;
        let listener = slot.listener.take()?;
        Some((slot.generation, slot.addr, listener))
    }

    fn finish_listener(&self, generation: u64) {
        let mut st = lock(&self.state);
        if st.slot.as_ref().is_some_and(|s| s.generation == generation)
            && let Some(slot) = st.slot.take()
            && let Some(tx) = slot.dropped_tx
        {
            let _ = tx.send(());
        }
    }

    fn current_listener_gen(&self) -> u64 {
        lock(&self.state).next_listener_gen
    }

    fn check_token(&self, candidate: &str) -> bool {
        let st = lock(&self.state);
        !candidate.is_empty() && constant_time_eq(st.token.as_bytes(), candidate.trim().as_bytes())
    }

    fn token_clone(&self) -> String {
        lock(&self.state).token.clone()
    }

    fn register_conn(&self, conn: u64, from: IpAddr) {
        lock(&self.state)
            .remote_conns
            .insert(conn, from.to_canonical());
    }

    fn unregister_conn(&self, conn: u64) {
        lock(&self.state).remote_conns.remove(&conn);
    }

    /// [`those_from`] among the connections of the remote listener.
    pub fn conns_from(&self, from: Option<IpAddr>) -> Vec<u64> {
        those_from(&lock(&self.state).remote_conns, from)
    }
}

/// The connections of `conns` that came from the address `from`, or every one
/// when they all came from one address, which then is where the user is,
/// whatever route led there.
fn those_from(conns: &HashMap<u64, IpAddr>, from: Option<IpAddr>) -> Vec<u64> {
    let mut addresses = conns.values();
    let single = addresses
        .next()
        .filter(|first| addresses.all(|other| other == *first))
        .copied();
    let Some(wanted) = single.or(from.map(|from| from.to_canonical())) else {
        return Vec::new();
    };
    let mut there: Vec<u64> = conns
        .iter()
        .filter(|(_, address)| **address == wanted)
        .map(|(conn, _)| *conn)
        .collect();
    there.sort_unstable();
    there
}

fn effective_bind(section: &RemoteSection) -> Option<String> {
    if let Ok(env_bind) = std::env::var("DEV_REMOTE_BIND") {
        let trimmed = env_bind.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_owned());
    }
    section
        .bind
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn effective_base_url(section: &RemoteSection, bound: Option<SocketAddr>) -> Option<String> {
    if let Some(url) = section
        .url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(url.trim_end_matches('/').to_owned());
    }
    let addr = bound?;
    let ip = addr.ip();
    if ip.is_unspecified() {
        Some(format!("http://127.0.0.1:{}", addr.port()))
    } else {
        Some(format!("http://{addr}"))
    }
}

fn read_section(config_path: Option<&Path>) -> RemoteSection {
    let Some(path) = config_path else {
        return RemoteSection::default();
    };
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return RemoteSection::default(),
        Err(e) => {
            tracing::warn!("cannot read {}: {e}", path.display());
            return RemoteSection::default();
        }
    };
    match toml_edit::de::from_str::<FileRoot>(&text) {
        Ok(parsed) => parsed.remote,
        Err(e) => {
            tracing::warn!("invalid [remote] in {}: {e}", path.display());
            RemoteSection::default()
        }
    }
}

fn load_or_create_token(path: &Path) -> String {
    if let Ok(env_tok) = std::env::var("DEV_REMOTE_TOKEN") {
        let trimmed = env_tok.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    if let Ok(existing) = std::fs::read_to_string(path) {
        let trimmed = existing.trim();
        if trimmed.len() >= 16 {
            return trimmed.to_owned();
        }
    }
    match generate_and_save_token(path) {
        Ok(tok) => tok,
        Err(e) => {
            tracing::warn!(
                "cannot persist {}: {e}; using ephemeral token",
                path.display()
            );
            new_token().expect("the OS random source")
        }
    }
}

fn generate_and_save_token(path: &Path) -> io::Result<String> {
    write_new_token(path)
}

/// Runs the HTTP + WebSocket accept loop across dynamic listener rebinds until `shutdown`.
pub async fn serve(daemon: Arc<Daemon>) {
    let mut changed = daemon.remote.listener_changed.subscribe();
    loop {
        changed.borrow_and_update();
        let taken = daemon.remote.take_listener();
        let Some((generation, _addr, listener)) = taken else {
            tokio::select! {
                _ = changed.changed() => continue,
                () = daemon.shutdown.notified() => return,
            }
        };
        // Only a newer generation retires this listener: the change that
        // announces this very one may arrive after it was taken.
        while daemon.remote.current_listener_gen() == generation {
            tokio::select! {
                accepted = listener.accept() => match accepted {
                    Ok((stream, peer)) => {
                        let _ = stream.set_nodelay(true);
                        let d = daemon.clone();
                        let auth_rx = daemon.remote.auth_gen_rx.clone();
                        tokio::spawn(async move {
                            if let Err(e) = handle_http_or_ws(d, stream, peer, auth_rx).await {
                                tracing::debug!(%peer, "remote connection closed: {e}");
                            }
                        });
                    }
                    Err(e) => tracing::warn!("remote accept failed: {e}"),
                },
                _ = changed.changed() => {}
                () = daemon.shutdown.notified() => {
                    drop(listener);
                    daemon.remote.finish_listener(generation);
                    return;
                }
            }
        }
        drop(listener);
        daemon.remote.finish_listener(generation);
    }
}

const BATTERY_IDLE: Duration = Duration::from_secs(30 * 60);

pub fn note_input(daemon: &Daemon, method: &str) {
    if cfg!(target_os = "macos") && is_input(method) {
        *lock(&daemon.remote.last_input) = Instant::now();
        daemon.wake_changed();
    }
}

fn is_input(method: &str) -> bool {
    matches!(
        method,
        "dev/interaction"
            | "dev/send"
            | "dev/cancel"
            | "dev/permissionReply"
            | "dev/shell/input"
            | "dev/unqueue"
            | "dev/approve"
            | "dev/unapprove"
            | "dev/setConfig"
            | "dev/switch"
            | "dev/workspace/create"
            | "dev/session/create"
    )
}

// pmset can report AC while the battery controller reports discharge.
fn external_power(battery: &[u8]) -> bool {
    let report = String::from_utf8_lossy(battery);
    report.trim().is_empty() // Desktop Mac without a battery.
        || report.lines().any(|line| line.trim() == r#""ExternalConnected" = Yes"#)
}

async fn on_ac_power() -> bool {
    let output = Command::new("/usr/sbin/ioreg")
        .args(["-r", "-c", "AppleSmartBattery", "-d", "1"])
        .kill_on_drop(true)
        .output();
    matches!(tokio::time::timeout(Duration::from_secs(3), output).await,
        Ok(Ok(out)) if out.status.success() && external_power(&out.stdout))
}

async fn battery_policy(
    last_input: Instant,
    power: &mut Option<(Instant, bool)>,
) -> (bool, Instant) {
    let deadline = last_input + BATTERY_IDLE;
    if Instant::now() < deadline {
        return (true, deadline);
    }
    if let Some((check, plugged)) = *power
        && Instant::now() < check
    {
        return (plugged, check);
    }
    let plugged = on_ac_power().await;
    let check = Instant::now() + Duration::from_secs(60);
    *power = Some((check, plugged));
    (plugged, check)
}

/// Only check power after the grace period. Agent updates can wake this task
/// many times per second, so cache the result until the next power check.
pub async fn keepalive(daemon: Arc<Daemon>) {
    let mut guard: Option<Child> = None;
    let mut power = None;
    loop {
        let requested =
            daemon.remote.always_prevent_sleep() || daemon.roots().iter().any(|r| r.busy());
        let (want, wake_at) = if cfg!(target_os = "macos") && requested {
            let input = *lock(&daemon.remote.last_input);
            let (hold, wake) = battery_policy(input, &mut power).await;
            (hold, Some(wake))
        } else {
            (requested, None)
        };
        match (want, guard.is_some()) {
            (true, false) => {
                guard = spawn_sleep_inhibitor();
            }
            (false, true) => {
                if let Some(mut child) = guard.take() {
                    let _ = child.kill().await;
                }
            }
            _ => {}
        }
        tokio::select! {
            () = daemon.wait_changed() => {}
            () = tokio::time::sleep_until(wake_at.unwrap_or_else(Instant::now)), if wake_at.is_some() => {}
            () = daemon.shutdown.notified() => {
                if let Some(mut child) = guard.take() {
                    let _ = child.kill().await;
                }
                return;
            }
        }
    }
}

fn spawn_sleep_inhibitor() -> Option<Child> {
    let pid = std::process::id().to_string();
    if cfg!(target_os = "macos") {
        Command::new("caffeinate")
            .args(["-i", "-w", &pid])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .ok()
    } else if cfg!(target_os = "linux") {
        Command::new("systemd-inhibit")
            .args([
                "--what=idle",
                "--who=dev-daemon",
                "--why=coding agent active",
                // Ends with the daemon however it ends: killed, it kills no child.
                "tail",
                "--pid",
                &pid,
                "-f",
                "/dev/null",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .ok()
    } else {
        None
    }
}

struct HttpRequest {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl HttpRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn bearer_token(&self) -> Option<&str> {
        let auth = self.header("authorization")?;
        auth.strip_prefix("Bearer ")
            .or_else(|| auth.strip_prefix("bearer "))
            .map(str::trim)
    }

    fn cookie(&self, key: &str) -> Option<&str> {
        let raw = self.header("cookie")?;
        for part in raw.split(';') {
            if let Some((k, v)) = part.trim().split_once('=')
                && k.trim() == key
            {
                return Some(v.trim());
            }
        }
        None
    }

    fn same_origin(&self) -> bool {
        let Some(origin) = self.header("origin") else {
            return false;
        };
        let Some(host) = self.header("host") else {
            return false;
        };
        let origin_host = origin
            .strip_prefix("http://")
            .or_else(|| origin.strip_prefix("https://"))
            .unwrap_or(origin)
            .trim_end_matches('/');
        origin_host.eq_ignore_ascii_case(host.trim())
    }
}

async fn read_http_request(
    reader: &mut BufReader<tokio::net::tcp::OwnedReadHalf>,
) -> io::Result<Option<HttpRequest>> {
    let mut buf = Vec::with_capacity(1024);
    let hdr_end = loop {
        let mut byte = [0u8; 1];
        match reader.read(&mut byte).await? {
            0 if buf.is_empty() => return Ok(None),
            0 => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "EOF in HTTP headers",
                ));
            }
            _ => buf.push(byte[0]),
        }
        if buf.len() > MAX_HEADER_BYTES {
            return Err(io::Error::other("HTTP headers exceed 16 KiB"));
        }
        if buf.ends_with(b"\r\n\r\n") {
            break buf.len() - 4;
        }
    };

    let head_str = String::from_utf8(buf[..hdr_end].to_vec())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let mut lines = head_str.split("\r\n");
    let req_line = lines
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing request line"))?;
    let mut parts = req_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing method"))?
        .to_owned();
    let raw_target = parts
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing path"))?;
    let path = raw_target
        .split('?')
        .next()
        .unwrap_or(raw_target)
        .to_owned();

    let mut headers = Vec::new();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_owned();
            let val = v.trim().to_owned();
            if key.eq_ignore_ascii_case("content-length") {
                content_length = val.parse::<usize>().map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "bad Content-Length")
                })?;
            }
            headers.push((key, val));
        }
    }
    if content_length > MAX_BODY_BYTES {
        return Err(io::Error::other("HTTP body too large"));
    }
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body).await?;
    }
    Ok(Some(HttpRequest {
        method,
        path,
        headers,
        body,
    }))
}

async fn write_http_response(
    writer: &mut tokio::net::tcp::OwnedWriteHalf,
    status: &str,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) -> io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Cache-Control: no-cache\r\n\
         Connection: close\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    writer.write_all(head.as_bytes()).await?;
    writer.write_all(body).await?;
    writer.flush().await
}

async fn handle_http_or_ws(
    daemon: Arc<Daemon>,
    stream: TcpStream,
    peer: SocketAddr,
    auth_rx: watch::Receiver<u64>,
) -> io::Result<()> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    let req = match tokio::time::timeout(HEADER_TIMEOUT, read_http_request(&mut reader)).await {
        Ok(Ok(Some(req))) => req,
        Ok(Ok(None)) => return Ok(()),
        Ok(Err(e)) => return Err(e),
        Err(_) => {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "HTTP header timeout",
            ));
        }
    };

    let is_ws_upgrade = req
        .header("upgrade")
        .is_some_and(|u| u.eq_ignore_ascii_case("websocket"));

    if is_ws_upgrade && req.method == "GET" && req.path == "/ws" {
        let authorized = if let Some(bearer) = req.bearer_token() {
            daemon.remote.check_token(bearer)
        } else if let Some(cookie_tok) = req.cookie("dev_token") {
            req.same_origin() && daemon.remote.check_token(cookie_tok)
        } else {
            false
        };
        if !authorized {
            write_http_response(
                &mut write_half,
                "401 Unauthorized",
                "application/json",
                &[],
                br#"{"error":"unauthorized"}"#,
            )
            .await?;
            return Ok(());
        }
        let Some(ws_key) = req.header("sec-websocket-key") else {
            write_http_response(
                &mut write_half,
                "400 Bad Request",
                "text/plain; charset=utf-8",
                &[],
                b"missing Sec-WebSocket-Key",
            )
            .await?;
            return Ok(());
        };
        let accept = accept_key(ws_key);
        let handshake = format!(
            "HTTP/1.1 101 Switching Protocols\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Accept: {accept}\r\n\r\n"
        );
        write_half.write_all(handshake.as_bytes()).await?;
        write_half.flush().await?;
        return run_ws_connection(daemon, reader, write_half, peer.ip(), auth_rx).await;
    }

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/" | "/index.html") => {
            let csp = (
                "Content-Security-Policy",
                "default-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self' ws: wss:; frame-ancestors 'none'",
            );
            write_http_response(
                &mut write_half,
                "200 OK",
                "text/html; charset=utf-8",
                &[csp],
                pwa::INDEX_HTML.as_bytes(),
            )
            .await
        }
        ("GET", "/app.css" | "/xterm/xterm.css") => {
            let css = if req.path == "/app.css" {
                pwa::APP_CSS
            } else {
                pwa::XTERM_CSS
            };
            write_http_response(
                &mut write_half,
                "200 OK",
                "text/css; charset=utf-8",
                &[],
                css.as_bytes(),
            )
            .await
        }
        ("GET", "/app.js" | "/terminal.mjs" | "/xterm/xterm.mjs" | "/xterm/addon-fit.mjs") => {
            let script = match req.path.as_str() {
                "/terminal.mjs" => pwa::TERMINAL,
                "/xterm/xterm.mjs" => pwa::XTERM,
                "/xterm/addon-fit.mjs" => pwa::FIT,
                _ => pwa::APP_JS,
            };
            write_http_response(
                &mut write_half,
                "200 OK",
                "application/javascript; charset=utf-8",
                &[],
                script.as_bytes(),
            )
            .await
        }
        ("GET", "/manifest.webmanifest") => {
            write_http_response(
                &mut write_half,
                "200 OK",
                "application/manifest+json; charset=utf-8",
                &[],
                pwa::MANIFEST_JSON.as_bytes(),
            )
            .await
        }
        ("GET", "/icon.svg") => {
            write_http_response(
                &mut write_half,
                "200 OK",
                "image/svg+xml; charset=utf-8",
                &[],
                pwa::ICON_SVG.as_bytes(),
            )
            .await
        }
        ("GET", "/sw.js") => {
            write_http_response(
                &mut write_half,
                "200 OK",
                "application/javascript; charset=utf-8",
                &[],
                pwa::SW_JS.as_bytes(),
            )
            .await
        }
        ("GET", "/api/session") => {
            let authed = req
                .bearer_token()
                .is_some_and(|t| daemon.remote.check_token(t))
                || req
                    .cookie("dev_token")
                    .is_some_and(|t| daemon.remote.check_token(t));
            if authed {
                write_http_response(
                    &mut write_half,
                    "200 OK",
                    "application/json",
                    &[],
                    br#"{"authenticated":true}"#,
                )
                .await
            } else {
                write_http_response(
                    &mut write_half,
                    "401 Unauthorized",
                    "application/json",
                    &[],
                    br#"{"authenticated":false}"#,
                )
                .await
            }
        }
        ("POST", "/api/auth") => {
            if req.header("origin").is_some() && !req.same_origin() {
                return write_http_response(
                    &mut write_half,
                    "403 Forbidden",
                    "application/json",
                    &[],
                    br#"{"ok":false,"error":"cross-origin request refused"}"#,
                )
                .await;
            }
            if !req
                .header("content-type")
                .is_some_and(|ct| ct.starts_with("application/json"))
            {
                return write_http_response(
                    &mut write_half,
                    "400 Bad Request",
                    "application/json",
                    &[],
                    br#"{"ok":false,"error":"expected application/json"}"#,
                )
                .await;
            }
            #[derive(Deserialize)]
            struct AuthBody {
                token: String,
            }
            let parsed: Option<AuthBody> = serde_json::from_slice(&req.body).ok();
            let valid = parsed
                .as_ref()
                .is_some_and(|b| daemon.remote.check_token(&b.token));
            if !valid {
                tokio::time::sleep(Duration::from_millis(50)).await;
                return write_http_response(
                    &mut write_half,
                    "401 Unauthorized",
                    "application/json",
                    &[],
                    br#"{"ok":false,"error":"invalid access token"}"#,
                )
                .await;
            }
            let cookie = format!(
                "dev_token={}; HttpOnly; SameSite=Strict; Path=/; Max-Age=31536000",
                daemon.remote.token_clone()
            );
            write_http_response(
                &mut write_half,
                "200 OK",
                "application/json",
                &[("Set-Cookie", &cookie)],
                br#"{"ok":true}"#,
            )
            .await
        }
        ("POST", "/api/logout") => {
            if req.header("origin").is_some() && !req.same_origin() {
                return write_http_response(
                    &mut write_half,
                    "403 Forbidden",
                    "application/json",
                    &[],
                    br#"{"ok":false}"#,
                )
                .await;
            }
            let clear = "dev_token=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0";
            write_http_response(
                &mut write_half,
                "200 OK",
                "application/json",
                &[("Set-Cookie", clear)],
                br#"{"ok":true}"#,
            )
            .await
        }
        _ => {
            write_http_response(
                &mut write_half,
                "404 Not Found",
                "text/plain; charset=utf-8",
                &[],
                b"not found",
            )
            .await
        }
    }
}

enum WsOut {
    Rpc(Outgoing),
    RawFrame(Vec<u8>),
}

async fn run_ws_connection(
    daemon: Arc<Daemon>,
    mut reader: BufReader<tokio::net::tcp::OwnedReadHalf>,
    mut writer: tokio::net::tcp::OwnedWriteHalf,
    from: IpAddr,
    mut auth_rx: watch::Receiver<u64>,
) -> io::Result<()> {
    let conn = server::next_conn_id();
    daemon.remote.register_conn(conn, from);

    let (outbox, mut rpc_rx) = mpsc::unbounded_channel::<Outgoing>();
    let (ws_tx, mut ws_rx) = mpsc::unbounded_channel::<WsOut>();

    let ws_tx_rpc = ws_tx.clone();
    tokio::spawn(async move {
        while let Some(item) = rpc_rx.recv().await {
            if ws_tx_rpc.send(WsOut::Rpc(item)).is_err() {
                break;
            }
        }
    });

    let writer_handle = tokio::spawn(async move {
        let mut ping_tick = tokio::time::interval(PING_INTERVAL);
        ping_tick.tick().await;
        loop {
            tokio::select! {
                item = ws_rx.recv() => match item {
                    Some(WsOut::Rpc(Outgoing::Message(message))) => {
                        let bytes = serde_json::to_vec(&message).expect("JSON serializes");
                        let frame = encode_frame(OP_TEXT, &bytes, None);
                        if writer.write_all(&frame).await.is_err() {
                            break;
                        }
                    }
                    Some(WsOut::Rpc(Outgoing::Frame(frame))) => {
                        let body = wire::frame_body(&frame);
                        let ws_frame = encode_frame(OP_TEXT, body, None);
                        if writer.write_all(&ws_frame).await.is_err() {
                            break;
                        }
                    }
                    Some(WsOut::Rpc(Outgoing::Flush(done))) => {
                        let _ = writer.flush().await;
                        let _ = done.send(());
                    }
                    Some(WsOut::RawFrame(raw)) => {
                        if writer.write_all(&raw).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                },
                _ = ping_tick.tick() => {
                    let ping = encode_frame(OP_PING, b"", None);
                    if writer.write_all(&ping).await.is_err() {
                        break;
                    }
                }
            }
        }
    });

    loop {
        tokio::select! {
            msg = ws::read_text(&mut reader, End::Server, IDLE_TIMEOUT, |opcode, payload| {
                let _ = ws_tx.send(WsOut::RawFrame(encode_frame(opcode, payload, None)));
            }) => match msg {
                Ok(Some(text)) => {
                    if let Ok(value) = serde_json::from_str::<Value>(&text) {
                        server::spawn_request(daemon.clone(), outbox.clone(), conn, value);
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    tracing::debug!(conn, "remote ws read ended: {e}");
                    break;
                }
            },
            () = ws_tx.closed() => break,
            changed = auth_rx.changed() => {
                let _ = changed;
                let _ = ws_tx.send(WsOut::RawFrame(encode_frame(OP_CLOSE, b"", None)));
                break;
            }
            () = daemon.shutdown.notified() => {
                let _ = ws_tx.send(WsOut::RawFrame(encode_frame(OP_CLOSE, b"", None)));
                break;
            }
        }
    }

    drop(outbox);
    drop(ws_tx);
    let _ = writer_handle.await;
    daemon.remote.unregister_conn(conn);
    daemon.disconnect(conn);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn battery_idle_expires_and_input_renews_it() {
        let now = Instant::now();
        let later = now + Duration::from_secs(60);
        let mut battery = Some((later, external_power(br#"  "ExternalConnected" = No"#)));
        let stale = now - Duration::from_secs(1800);
        assert_eq!(battery_policy(stale, &mut battery).await, (false, later));
        assert_eq!(
            battery_policy(now, &mut battery).await,
            (true, now + Duration::from_secs(1800))
        );
        let mut ac = Some((later, external_power(br#"  "ExternalConnected" = Yes"#)));
        assert_eq!(battery_policy(stale, &mut ac).await, (true, later));
        assert!(external_power(b""));
    }

    #[test]
    fn background_updates_do_not_extend_the_battery_grace_period() {
        for method in [
            "dev/subscribe",
            "dev/seen",
            "dev/hippo/status",
            "dev/watch",
            "dev/top",
            "dev/roots",
        ] {
            assert!(!is_input(method));
        }
        for method in [
            "dev/interaction",
            "dev/send",
            "dev/shell/input",
            "dev/permissionReply",
        ] {
            assert!(is_input(method));
        }
    }

    #[test]
    fn a_link_goes_to_the_connections_from_the_user_s_address() {
        let ip = |text: &str| text.parse::<IpAddr>().unwrap();
        let conns = |list: &[(u64, &str)]| -> HashMap<u64, IpAddr> {
            list.iter().map(|(conn, at)| (*conn, ip(at))).collect()
        };
        let mac_and_phone = conns(&[(1, "10.0.0.2"), (2, "10.0.0.3"), (3, "10.0.0.2")]);
        assert_eq!(those_from(&mac_and_phone, Some(ip("10.0.0.2"))), [1, 3]);
        assert_eq!(those_from(&mac_and_phone, Some(ip("::ffff:10.0.0.3"))), [2]);
        assert!(those_from(&mac_and_phone, Some(ip("10.0.0.9"))).is_empty());
        assert!(those_from(&mac_and_phone, None).is_empty());
        // One address alone follows: the user's, reached by another route.
        let mac = conns(&[(1, "10.0.0.2"), (2, "10.0.0.2")]);
        assert_eq!(those_from(&mac, Some(ip("192.168.1.5"))), [1, 2]);
        assert_eq!(those_from(&mac, None), [1, 2]);
        assert!(those_from(&conns(&[]), Some(ip("10.0.0.2"))).is_empty());
    }
}

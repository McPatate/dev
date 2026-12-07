//! A thin language server that relays `dev/*` messages between the editor and dev-daemon.

use std::collections::HashSet;
use std::io::{self, BufReader, BufWriter, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use lsp_server::{Connection, ErrorCode, Message, Request, RequestId, Response};
use lsp_types::{InitializeResult, ServerCapabilities, ServerInfo};

type Error = Box<dyn std::error::Error + Send + Sync>;

/// Sends a message to the editor; wraps lsp-server's channel so it can be shared with threads.
type ToEditor = Arc<dyn Fn(Message) + Send + Sync>;

const SPAWN_TIMEOUT: Duration = Duration::from_secs(5);

fn socket_path() -> io::Result<PathBuf> {
    if let Some(path) = std::env::var_os("DEV_SOCKET").filter(|p| !p.is_empty()) {
        return Ok(path.into());
    }
    let state = match std::env::var_os("XDG_STATE_HOME").filter(|p| !p.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(
            std::env::var_os("HOME").ok_or_else(|| io::Error::other("HOME is not set"))?,
        )
        .join(".local/state"),
    };
    Ok(state.join("dev/daemon.sock"))
}

fn main() -> Result<(), Error> {
    let (connection, io_threads) = Connection::stdio();
    let (id, _params) = connection.initialize_start()?;
    let result = InitializeResult {
        capabilities: ServerCapabilities::default(),
        server_info: Some(ServerInfo {
            name: "dev-ls".into(),
            version: Some(env!("CARGO_PKG_VERSION").into()),
        }),
    };
    connection.initialize_finish(id, serde_json::to_value(result)?)?;

    let sender = connection.sender.clone();
    let relay = Relay {
        socket: socket_path()?,
        editor: Arc::new(move |message| {
            let _ = sender.send(message);
        }),
        shared: Arc::default(),
    };
    run(&connection, &relay)?;
    // Reader threads hold editor senders; they must end before the writer thread can.
    relay.close();
    drop(relay);
    drop(connection);
    io_threads.join()?;
    Ok(())
}

fn run(connection: &Connection, relay: &Relay) -> Result<(), Error> {
    for message in &connection.receiver {
        match message {
            Message::Request(request) => {
                if connection.handle_shutdown(&request)? {
                    return Ok(());
                }
                if request.method.starts_with("dev/") {
                    relay.request(request);
                } else {
                    (relay.editor)(error(
                        request.id,
                        ErrorCode::MethodNotFound,
                        format!("dev-ls does not handle {}", request.method),
                    ));
                }
            }
            Message::Notification(notification) if notification.method == "exit" => {
                return Ok(());
            }
            Message::Notification(notification) if notification.method.starts_with("dev/") => {
                let _ = relay.send(None, &notification.into());
            }
            Message::Notification(_) => {}
            Message::Response(response) => {
                let _ = relay.send(None, &response.into());
            }
        }
    }
    Ok(())
}

fn error(id: RequestId, code: ErrorCode, message: String) -> Message {
    Response::new_err(id, code as i32, message).into()
}

struct Relay {
    socket: PathBuf,
    editor: ToEditor,
    shared: Arc<Mutex<Shared>>,
}

#[derive(Default)]
struct Shared {
    link: Option<Link>,
    generation: u64,
    in_flight: HashSet<RequestId>,
}

struct Link {
    generation: u64,
    stream: UnixStream,
}

fn lock(shared: &Mutex<Shared>) -> MutexGuard<'_, Shared> {
    shared
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Relay {
    fn request(&self, request: Request) {
        let id = request.id.clone();
        if let Err(message) = self.send(Some(id.clone()), &request.into()) {
            (self.editor)(error(id, ErrorCode::InternalError, message));
        }
    }

    /// Writes `message` to the daemon, connecting (and spawning it) first if needed.
    /// A request's `id` is tracked so it gets an error if the daemon goes away.
    fn send(&self, id: Option<RequestId>, message: &Message) -> Result<(), String> {
        let mut shared = lock(&self.shared);
        if shared.link.is_none() {
            let stream = connect(&self.socket).map_err(|e| {
                format!("cannot reach dev-daemon at {}: {e}", self.socket.display())
            })?;
            shared.generation += 1;
            let generation = shared.generation;
            let reader = stream.try_clone().map_err(|e| e.to_string())?;
            let (shared_ref, editor) = (self.shared.clone(), self.editor.clone());
            thread::spawn(move || read_daemon(reader, generation, &shared_ref, &editor));
            shared.link = Some(Link { generation, stream });
        }
        if let Some(id) = &id {
            shared.in_flight.insert(id.clone());
        }
        let link = shared.link.as_ref().expect("link was just established");
        let mut writer = BufWriter::new(&link.stream);
        let written = message.write(&mut writer).and_then(|()| writer.flush());
        drop(writer);
        if let Err(e) = written {
            if let Some(id) = &id {
                shared.in_flight.remove(id);
            }
            if let Some(link) = shared.link.take() {
                let _ = link.stream.shutdown(Shutdown::Both);
            }
            return Err(format!("lost connection to dev-daemon: {e}"));
        }
        Ok(())
    }

    fn close(&self) {
        if let Some(link) = lock(&self.shared).link.take() {
            let _ = link.stream.shutdown(Shutdown::Both);
        }
    }
}

/// Forwards everything the daemon sends to the editor until the link drops,
/// then fails the requests still waiting on it.
fn read_daemon(stream: UnixStream, generation: u64, shared: &Mutex<Shared>, editor: &ToEditor) {
    let mut reader = BufReader::new(stream);
    while let Ok(Some(message)) = Message::read(&mut reader) {
        if let Message::Response(response) = &message {
            lock(shared).in_flight.remove(&response.id);
        }
        editor(message);
    }
    let orphans = {
        let mut shared = lock(shared);
        if shared
            .link
            .as_ref()
            .is_some_and(|link| link.generation == generation)
        {
            shared.link = None;
        }
        std::mem::take(&mut shared.in_flight)
    };
    for id in orphans {
        editor(error(
            id,
            ErrorCode::InternalError,
            "dev-daemon connection dropped".into(),
        ));
    }
}

fn connect(socket: &Path) -> io::Result<UnixStream> {
    if let Ok(stream) = UnixStream::connect(socket) {
        return Ok(stream);
    }
    spawn_daemon()?;
    let deadline = Instant::now() + SPAWN_TIMEOUT;
    loop {
        thread::sleep(Duration::from_millis(50));
        match UnixStream::connect(socket) {
            Ok(stream) => return Ok(stream),
            Err(e) if Instant::now() >= deadline => return Err(e),
            Err(_) => {}
        }
    }
}

/// Starts dev-daemon in its own process group, detached from the editor's stdio.
fn spawn_daemon() -> io::Result<()> {
    let sibling = std::env::current_exe()?.with_file_name("dev-daemon");
    let program = if sibling.is_file() {
        sibling
    } else {
        PathBuf::from("dev-daemon")
    };
    let mut child = Command::new(program)
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?;
    thread::spawn(move || child.wait());
    Ok(())
}

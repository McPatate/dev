mod registry;
mod server;
mod session;
mod snapshot;
mod state;
mod turn;
mod wire;

use std::fs::{DirBuilder, File, OpenOptions};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use tokio::net::UnixListener;
use tokio::signal::unix::{SignalKind, signal};
use tracing_subscriber::fmt::writer::MakeWriterExt;

use crate::registry::Registry;
use crate::state::Daemon;

fn socket_path() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("DEV_SOCKET").filter(|p| !p.is_empty()) {
        return Ok(path.into());
    }
    let state = match std::env::var_os("XDG_STATE_HOME").filter(|p| !p.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => {
            PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?).join(".local/state")
        }
    };
    Ok(state.join("dev/daemon.sock"))
}

fn main() -> Result<()> {
    let foreground = match std::env::args().nth(1).as_deref() {
        None => false,
        Some("--foreground") => true,
        Some(other) => bail!("unknown argument {other}; usage: dev-daemon [--foreground]"),
    };
    let socket = socket_path()?;
    let dir = socket.parent().context("socket path has no parent")?;
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;

    // Held for the life of the process: whoever holds it owns the socket path,
    // which closes the race between two editors spawning a daemon at once.
    let lock = File::create(socket.with_extension("lock"))?;
    if lock.try_lock().is_err() || std::os::unix::net::UnixStream::connect(&socket).is_ok() {
        bail!(
            "another dev-daemon is already running on {}",
            socket.display()
        );
    }

    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("daemon.log"))?;
    let log = Mutex::new(log);
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_target(false);
    if foreground {
        subscriber.with_writer(log.and(std::io::stderr)).init();
    } else {
        subscriber.with_writer(log).init();
    }

    let runtime = tokio::runtime::Runtime::new()?;
    let result = runtime.block_on(run(&socket));
    let _ = std::fs::remove_file(&socket);
    drop(lock);
    runtime.shutdown_background();
    result
}

async fn run(socket: &Path) -> Result<()> {
    let _ = std::fs::remove_file(socket);
    let listener = UnixListener::bind(socket)
        .with_context(|| format!("cannot listen on {}", socket.display()))?;
    tracing::info!(socket = %socket.display(), pid = std::process::id(), "dev-daemon listening");

    let daemon = Arc::new(Daemon::new(Registry::from_env()));
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    tokio::select! {
        () = server::serve(daemon.clone(), listener) => {}
        _ = terminate.recv() => {}
        _ = interrupt.recv() => {}
    }
    tracing::info!("shutting down");
    for root in daemon.roots() {
        root.reset();
    }
    Ok(())
}

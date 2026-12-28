mod changes;
mod compaction;
mod contexts;
mod conversation;
mod files;
mod handover;
mod images;
mod isolation;
mod lsp;
mod mcp;
mod messages;
mod mirror;
mod notify;
mod options;
mod peers;
mod plugins;
mod pwa;
mod registry;
mod remote;
mod replay;
mod root;
mod rules;
mod server;
mod session;
mod sessions;
mod shell;
mod snapshot;
mod spend;
mod state;
mod store;
mod tree;
mod turn;
mod version;
mod wire;
mod workspaces;
mod ws;

use std::fs::{DirBuilder, File, OpenOptions, TryLockError};
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::net::UnixListener;
use tokio::signal::unix::{SignalKind, signal};
use tracing_subscriber::fmt::writer::MakeWriterExt;

use crate::registry::Registry;
use crate::state::Daemon;

fn main() -> Result<()> {
    let foreground = match std::env::args().nth(1).as_deref() {
        None => false,
        Some("--foreground") => true,
        Some(other) => bail!("unknown argument {other}; usage: dev-daemon [--foreground]"),
    };
    let socket = dev_socket::socket_path()?;
    let dir = socket.parent().context("socket path has no parent")?;
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;

    // Held for the life of the process: whoever holds it owns the socket path,
    // which closes the race between two editors spawning a daemon at once.
    let running = || std::os::unix::net::UnixStream::connect(&socket).is_ok();
    let lock = File::create(socket.with_extension("lock"))?;
    let lock = match lock.try_lock() {
        Ok(()) => Some(lock),
        // The lock of a daemon that just exited can stay held a few milliseconds
        // after it is gone (seen on macOS).
        Err(TryLockError::WouldBlock) if !running() => locked_within(lock, Duration::from_secs(1)),
        Err(_) => None,
    };
    if lock.is_none() || running() {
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
    if result.is_ok()
        && let Some(error) = version::restart()
    {
        bail!("cannot start the daemon again: {error}");
    }
    result
}

/// `lock` once locked, if that happens within `timeout`.
fn locked_within(lock: File, timeout: Duration) -> Option<File> {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        if lock.lock().is_ok() {
            let _ = sender.send(lock);
        }
    });
    receiver.recv_timeout(timeout).ok()
}

/// How long an agent may sit idle with nobody subscribed before it is stopped:
/// `$DEV_IDLE_STOP_SECS` (`0` never stops it), else 10 minutes.
fn idle_stop() -> Option<Duration> {
    const DEFAULT: u64 = 600;
    let seconds = match std::env::var("DEV_IDLE_STOP_SECS") {
        Ok(value) => value.trim().parse().unwrap_or_else(|_| {
            tracing::warn!("ignoring DEV_IDLE_STOP_SECS={value}: not a number of seconds");
            DEFAULT
        }),
        Err(_) => DEFAULT,
    };
    (seconds > 0).then(|| Duration::from_secs(seconds))
}

async fn run(socket: &Path) -> Result<()> {
    let _ = std::fs::remove_file(socket);
    let listener = UnixListener::bind(socket)
        .with_context(|| format!("cannot listen on {}", socket.display()))?;
    tracing::info!(socket = %socket.display(), pid = std::process::id(), "dev-daemon listening");

    let sessions = socket.with_file_name("sessions");
    store::preserve_images(&sessions).context("cannot preserve session images")?;
    let data = contexts::data_dir()?;
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&data)?;
    // Git writes worktree paths resolved: so must they be here, to compare.
    let data = data
        .canonicalize()
        .with_context(|| format!("cannot resolve {}", data.display()))?;
    let config = dev_socket::config_path().ok();
    version::started();
    let daemon = Arc::new(Daemon::new(
        Registry::load(config.as_deref()),
        compaction::Policy::load(config.as_deref()),
        sessions,
        data,
        idle_stop(),
    ));
    std::thread::spawn(store::back_up);
    daemon.remote.start_configured().await;
    daemon.peers.reload(&daemon);
    tokio::spawn(contexts::clone::complete_all(daemon.data.clone()));
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    tokio::select! {
        () = server::serve(daemon.clone(), listener) => {}
        () = remote::serve(daemon.clone()) => {}
        () = remote::keepalive(daemon.clone()) => {}
        () = daemon.broadcast_summary() => {}
        () = daemon.recount_stale() => {}
        () = contexts::poll::run(daemon.clone()) => {}
        _ = terminate.recv() => {}
        _ = interrupt.recv() => {}
    }
    tracing::info!("shutting down");
    for root in daemon.roots() {
        root.shutdown();
    }
    Ok(())
}

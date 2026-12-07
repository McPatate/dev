//! Where dev-daemon listens, shared by the daemon and its clients.

use std::io;
use std::path::PathBuf;

/// The daemon's socket: `$DEV_SOCKET` if set, else `dev/daemon.sock` under
/// `$XDG_STATE_HOME` (default `~/.local/state`).
pub fn socket_path() -> io::Result<PathBuf> {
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

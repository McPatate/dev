//! Which build the running daemon is, and whether the one installed is still that one.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::SystemTime;

use serde_json::{Value, json};

struct Start {
    at: u64,
    /// The daemon's executable and when it was written, as the daemon started.
    binary: Option<(PathBuf, SystemTime)>,
}

static START: OnceLock<Start> = OnceLock::new();

fn written(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// Notes when the daemon started and from which executable: called once, at startup.
pub fn started() {
    START.get_or_init(|| Start {
        at: crate::state::now(),
        binary: std::env::current_exe()
            .ok()
            .and_then(|path| written(&path).map(|at| (path, at))),
    });
}

/// `dev/version`: the daemon's `version` and `commit`, when it `started`, and `replaced`: its
/// executable was written again since, so that a restart runs another build.
pub fn report() -> Value {
    let start = START.get();
    let replaced = start
        .and_then(|s| s.binary.as_ref())
        .is_some_and(|(path, at)| written(path).is_some_and(|now| now != *at));
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "commit": dev_socket::COMMIT,
        "started": start.map(|s| s.at),
        "replaced": replaced,
    })
}

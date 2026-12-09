//! The session options (model, effort…) each agent last listed, in any
//! session, kept in `<state dir>/options.json`: what a session whose agent has
//! not run yet shows, and checks a picked value against.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use serde_json::Value;

use crate::store;

const FILE: &str = "options.json";

struct Known {
    path: PathBuf,
    by_agent: Mutex<BTreeMap<String, Vec<Value>>>,
}

static KNOWN: OnceLock<Known> = OnceLock::new();

/// Reads what is known from the state directory `state`; without it, nothing
/// is learnt.
pub fn init(state: &Path) {
    let path = state.join(FILE);
    let by_agent = std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    let _ = KNOWN.set(Known {
        path,
        by_agent: Mutex::new(by_agent),
    });
}

/// Keeps `options` as those of `agent`.
pub fn learn(agent: &str, options: &[Value]) {
    let Some(known) = KNOWN.get() else {
        return;
    };
    let mut by_agent = known.by_agent.lock().unwrap_or_else(|e| e.into_inner());
    if by_agent.get(agent).map(Vec::as_slice) == Some(options) {
        return;
    }
    by_agent.insert(agent.to_owned(), options.to_vec());
    if let Ok(bytes) = serde_json::to_vec(&*by_agent)
        && let Err(error) = store::write_private(&known.path, &bytes)
    {
        tracing::warn!("cannot store the agents' options: {error}");
    }
}

/// The options `agent` last listed.
pub fn of(agent: &str) -> Option<Vec<Value>> {
    let by_agent = KNOWN
        .get()?
        .by_agent
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    by_agent.get(agent).cloned()
}

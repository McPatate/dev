//! When the daemon has an agent compact its context without being asked, as
//! Claude Code does by itself: an agent that offers `/compact` runs it
//!
//! - once a turn leaves its context past `threshold`, or past `max_tokens`
//!   whatever its window (Claude Code compacts a 1M window at 400k), and
//! - once it has sat idle for `idle_minutes` with a context past
//!   `idle_threshold`: just before its provider forgets the cached context,
//!   so that the compaction reads it cheaply and the next prompt, which reads
//!   it at full price, reads a small one.
//!
//! A session forked from one whose context is past `fork_threshold` does not
//! get that whole context by the agent's own fork, which every turn of the
//! fork would pay for again: it gets the bounded handover (see
//! [`crate::handover`]).
//!
//! All are set in the `[compaction]` table of dev's config file. A threshold
//! is a share of the context window, or tokens when above 1; `0` turns it off.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;

use crate::conversation::Conversation;
use crate::root::Root;
use crate::state::Daemon;
use crate::turn;

#[derive(Deserialize)]
struct ConfigFile {
    #[serde(default)]
    compaction: Policy,
}

#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Policy {
    threshold: f64,
    idle_minutes: u64,
    idle_threshold: f64,
    fork_threshold: f64,
    max_tokens: u64,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            threshold: 0.8,
            idle_minutes: 50,
            idle_threshold: 0.3,
            fork_threshold: 0.3,
            max_tokens: 400_000,
        }
    }
}

impl Policy {
    /// What the config file at `config` sets, over the defaults.
    pub fn load(config: Option<&Path>) -> Self {
        let Some(path) = config else {
            return Self::default();
        };
        let Ok(text) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        match toml_edit::de::from_str::<ConfigFile>(&text) {
            Ok(parsed) => parsed.compaction,
            Err(error) => {
                tracing::warn!("{}: its compaction is ignored: {error}", path.display());
                Self::default()
            }
        }
    }
}

impl Policy {
    /// Whether a context of `used` tokens in a window of `size` is too large
    /// to be forked whole.
    pub fn forks_summarised(&self, used: u64, size: u64) -> bool {
        past(self.fork_threshold, used, size)
    }
}

/// Whether a context of `used` tokens in a window of `size` is past `limit`.
fn past(limit: f64, used: u64, size: u64) -> bool {
    #[expect(
        clippy::cast_precision_loss,
        reason = "token counts are far below 2^52"
    )]
    let (used, size) = (used as f64, size as f64);
    limit > 0.0 && used >= if limit <= 1.0 { limit * size } else { limit }
}

/// `1234567` tokens as `1.2M`, `164000` as `164k`.
fn tokens(count: u64) -> String {
    match count {
        1_000_000.. => format!("{}.{}M", count / 1_000_000, count % 1_000_000 / 100_000),
        1000.. => format!("{}k", count / 1000),
        _ => count.to_string(),
    }
}

fn why(used: u64, size: u64, idle: Option<u64>) -> String {
    let context = format!(
        "context at {}% ({} of {})",
        used * 100 / size,
        tokens(used),
        tokens(size)
    );
    match idle {
        Some(minutes) => format!("{context}, idle for {minutes} min: compacting it"),
        None => format!("{context}: compacting it"),
    }
}

/// Called once a turn of `root`, a session of `context`, ended: has its agent
/// compact a context past the threshold, else arms the compaction of one
/// left idle.
pub async fn after_turn(daemon: &Arc<Daemon>, context: &Arc<Root>, root: &Arc<Conversation>) {
    let policy = &daemon.compaction;
    let (used, size, turns) = {
        let mut state = root.state();
        if let Some(timer) = state.compact_timer.take() {
            timer.abort();
        }
        let Some((used, size)) = state.compactable() else {
            return;
        };
        (used, size, state.saved.turns)
    };
    if past(policy.threshold, used, size) || (policy.max_tokens > 0 && used >= policy.max_tokens) {
        turn::compact(daemon, context, root, why(used, size, None)).await;
        return;
    }
    if policy.idle_minutes == 0 || !past(policy.idle_threshold, used, size) {
        return;
    }
    let minutes = policy.idle_minutes;
    let (daemon, context, idle) = (daemon.clone(), context.clone(), root.clone());
    let timer = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(minutes * 60)).await;
        let still = {
            let mut state = idle.state();
            state.compact_timer = None;
            (state.saved.turns == turns)
                .then(|| state.compactable())
                .flatten()
        };
        if let Some((used, size)) = still {
            turn::compact(&daemon, &context, &idle, why(used, size, Some(minutes))).await;
        }
    });
    root.state().compact_timer = Some(timer.abort_handle());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_threshold_is_a_share_or_tokens() {
        assert!(past(0.8, 160_000, 200_000));
        assert!(!past(0.8, 159_999, 200_000));
        assert!(past(150_000.0, 150_000, 1_000_000));
        assert!(!past(150_000.0, 149_999, 1_000_000));
        assert!(!past(0.0, 200_000, 200_000));
    }

    #[test]
    fn the_reason_tells_the_context() {
        assert_eq!(
            why(164_000, 200_000, None),
            "context at 82% (164k of 200k): compacting it"
        );
        assert_eq!(
            why(350_000, 1_000_000, Some(50)),
            "context at 35% (350k of 1.0M), idle for 50 min: compacting it"
        );
    }
}

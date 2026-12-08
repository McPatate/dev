//! What the daemon and its clients share: where dev-daemon listens, and the
//! short names of subagents.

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

const ADJECTIVES: [&str; 32] = [
    "amber", "bold", "brave", "bright", "calm", "clever", "cosmic", "curious", "eager", "fancy",
    "gentle", "glad", "golden", "happy", "humble", "jolly", "keen", "kind", "lively", "lucky",
    "merry", "misty", "nimble", "proud", "quick", "quiet", "rapid", "shy", "sunny", "swift",
    "witty", "zesty",
];

const ANIMALS: [&str; 32] = [
    "badger", "beaver", "bison", "crane", "dingo", "dolphin", "eagle", "falcon", "ferret", "finch",
    "gecko", "heron", "ibis", "koala", "lemur", "lynx", "marten", "moose", "newt", "otter", "owl",
    "panda", "puffin", "quokka", "raven", "seal", "sparrow", "tapir", "toucan", "walrus", "wombat",
    "yak",
];

/// The short name of the subagent run by tool call `id`, as `brave-otter`:
/// the same for the same id everywhere, but not unique (see [`unique_name`]).
pub fn subagent_name(id: &str) -> String {
    // FNV-1a: stable across builds and platforms, unlike std's hashers.
    let hash = id.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    });
    let adjective = ADJECTIVES[(hash % 32) as usize];
    let animal = ANIMALS[(hash / 32 % 32) as usize];
    format!("{adjective}-{animal}")
}

/// [`subagent_name`] of `id`, with `-2`, `-3`, … appended while `taken` says
/// another subagent has it.
pub fn unique_name(id: &str, taken: impl Fn(&str) -> bool) -> String {
    let name = subagent_name(id);
    if !taken(&name) {
        return name;
    }
    (2..)
        .map(|n| format!("{name}-{n}"))
        .find(|name| !taken(name))
        .expect("some suffix is free")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_stable_and_made_unique() {
        assert_eq!(subagent_name("toolu_01"), subagent_name("toolu_01"));
        assert_ne!(subagent_name("toolu_01"), subagent_name("toolu_02"));
        let name = subagent_name("toolu_01");
        let (adjective, animal) = name.split_once('-').unwrap();
        assert!(ADJECTIVES.contains(&adjective) && ANIMALS.contains(&animal));
        let taken = [name.clone(), format!("{name}-2")];
        assert_eq!(
            unique_name("toolu_01", |n| taken.iter().any(|t| t == n)),
            format!("{name}-3")
        );
    }
}

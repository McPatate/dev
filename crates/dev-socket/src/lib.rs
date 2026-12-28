//! What the daemon and its clients share: where dev-daemon listens, and the
//! short names of sessions and subagents.

pub mod qr;
pub mod ws;

use std::io;
use std::path::PathBuf;

/// The commit this build is made from, when it was built in a git checkout.
pub const COMMIT: Option<&str> = option_env!("DEV_COMMIT");

/// This build, as shown to the user: its version, then its commit when known.
pub fn build() -> String {
    match COMMIT {
        Some(commit) => format!("{} ({commit})", env!("CARGO_PKG_VERSION")),
        None => env!("CARGO_PKG_VERSION").to_owned(),
    }
}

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

/// dev's config file: `$DEV_CONFIG` if set, else `dev/config.toml` under
/// `$XDG_CONFIG_HOME` (default `~/.config`).
pub fn config_path() -> io::Result<PathBuf> {
    if let Some(path) = std::env::var_os("DEV_CONFIG").filter(|p| !p.is_empty()) {
        return Ok(path.into());
    }
    let config = match std::env::var_os("XDG_CONFIG_HOME").filter(|p| !p.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(
            std::env::var_os("HOME").ok_or_else(|| io::Error::other("HOME is not set"))?,
        )
        .join(".config"),
    };
    Ok(config.join("dev/config.toml"))
}

/// Where `dev remote service install` puts what makes the daemon a service of
/// the user's: a launchd agent on macOS, a systemd user unit elsewhere.
pub fn service_path() -> io::Result<PathBuf> {
    let home =
        PathBuf::from(std::env::var_os("HOME").ok_or_else(|| io::Error::other("HOME is not set"))?);
    if cfg!(target_os = "macos") {
        return Ok(home.join(format!("Library/LaunchAgents/{SERVICE_LABEL}.plist")));
    }
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|p| !p.is_empty())
        .map_or_else(|| home.join(".config"), PathBuf::from);
    Ok(config.join(format!("systemd/user/{SERVICE_UNIT}")))
}

/// The daemon's launchd label and its systemd unit.
pub const SERVICE_LABEL: &str = "io.dev.daemon";
pub const SERVICE_UNIT: &str = "dev-daemon.service";

/// A command line of the config split into its arguments, with no shell:
/// on whitespace, where a `'…'` or `"…"` span keeps its whitespace and loses
/// its quotes. Nothing is escaped or expanded. `None` for an unclosed quote.
pub fn split_command(line: &str) -> Option<Vec<String>> {
    let mut args = Vec::new();
    let mut arg: Option<String> = None;
    let mut quote = None;
    for c in line.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => arg.get_or_insert_default().push(c),
            None if c == '\'' || c == '"' => {
                quote = Some(c);
                arg.get_or_insert_default();
            }
            None if c.is_whitespace() => args.extend(arg.take()),
            None => arg.get_or_insert_default().push(c),
        }
    }
    if quote.is_some() {
        return None;
    }
    args.extend(arg);
    Some(args)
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

/// The names given to new sessions, in the order they are given: one word,
/// unlike a subagent's two.
const TREES: [&str; 32] = [
    "oak", "cedar", "birch", "maple", "pine", "elm", "ash", "willow", "alder", "aspen", "beech",
    "cypress", "fir", "hazel", "juniper", "larch", "linden", "poplar", "rowan", "spruce", "yew",
    "holly", "hemlock", "sequoia", "redwood", "acacia", "baobab", "olive", "palm", "magnolia",
    "sumac", "tamarack",
];

/// The name of the main session of a context, which every context has.
pub const MAIN_SESSION: &str = "main";

/// The first tree name `taken` does not say is taken, then `oak2`, `cedar2`, …
pub fn session_name(taken: impl Fn(&str) -> bool) -> String {
    (1..)
        .flat_map(|round: u32| {
            TREES.iter().map(move |tree| match round {
                1 => (*tree).to_owned(),
                n => format!("{tree}{n}"),
            })
        })
        .find(|name| !taken(name))
        .expect("some name is free")
}

/// Why `name` cannot name a session the user creates or renames, if it cannot:
/// it is a directory-safe single word, never `main`, and not all digits, which
/// is how a session's id reads.
pub fn invalid_session_name(name: &str) -> Option<&'static str> {
    if name.is_empty() || name.chars().count() > 32 {
        Some("a session name has 1 to 32 characters")
    } else if name == MAIN_SESSION {
        Some("main is the name of the context's main session")
    } else if name == "." || name == ".." {
        Some("a session name cannot be . or ..")
    } else if name.bytes().all(|b| b.is_ascii_digit()) {
        Some("a session name is not all digits, as session ids are")
    } else if name
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || c == '/')
    {
        Some("a session name has no whitespace nor /")
    } else {
        None
    }
}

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

/// The file name of a stored image, generated by [`ws::new_token`].
pub fn valid_image_id(id: &str) -> bool {
    id.len() == 43
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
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

    #[test]
    fn session_names_are_trees_and_never_a_subagents() {
        assert_eq!(session_name(|_| false), "oak");
        assert_eq!(session_name(|name| name == "oak"), "cedar");
        assert_eq!(session_name(|name| TREES.contains(&name)), "oak2");
        assert!(TREES.iter().all(|tree| !tree.contains('-')));
        assert!(invalid_session_name("oak").is_none());
        for bad in ["", "main", "a b", "a/b", "..", "12", &"x".repeat(33)] {
            assert!(invalid_session_name(bad).is_some(), "{bad:?}");
        }
    }

    #[test]
    fn commands_split_without_a_shell() {
        let split = |line| split_command(line).unwrap();
        assert_eq!(
            split("hippo --agent  connect {harness}"),
            ["hippo", "--agent", "connect", "{harness}"]
        );
        assert_eq!(
            split(r#"a "b c" 'd "e"' f"g h"i ''"#),
            ["a", "b c", "d \"e\"", "fg hi", ""]
        );
        assert_eq!(split("$HOME/x \\y"), ["$HOME/x", "\\y"]);
        assert!(split("  ").is_empty());
        assert!(split_command("a 'b").is_none());
    }
}

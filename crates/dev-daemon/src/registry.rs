use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use serde::Deserialize;
use serde_json::{Value, json};

pub struct AgentSpec {
    pub id: String,
    pub name: String,
    pub command: Vec<String>,
    /// Set in the agent's environment.
    pub env: Vec<(String, String)>,
    /// The agent has no permission mode of its own besides asking, so the
    /// daemon offers its `approvals` option to accept every request.
    pub approvals: bool,
    /// How a prompt sent while its turn runs reaches that turn.
    pub steering: Steering,
}

/// How an agent takes a prompt into its running turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Steering {
    /// The `_session/steering` extension, when the agent advertises it in
    /// `initialize` (`_meta.steering.supported`), as Claude Code's adapter does.
    Extension,
    /// Another `session/prompt` while the turn runs, as agy takes it: the
    /// running prompt is answered at once (`end_turn`) and the turn goes on
    /// under the new one, whose answer ends it; refused at once (an error)
    /// while a permission or question waits.
    Prompt,
    /// None: a prompt waits for the running turn to end.
    None,
}

impl Steering {
    /// `extension`, `prompt` or `none`.
    fn parse(value: &str) -> Option<Self> {
        match value {
            "extension" => Some(Self::Extension),
            "prompt" => Some(Self::Prompt),
            "none" => Some(Self::None),
            _ => None,
        }
    }
}

pub struct Registry {
    agents: Vec<AgentSpec>,
    custom: bool,
}

const BUILTIN: &[(&str, &str, &[&str])] = &[
    ("claude", "Claude Code", &["claude-agent-acp"]),
    ("opencode", "OpenCode", &["opencode", "acp"]),
    ("gemini", "Gemini CLI", &["gemini", "--acp"]),
    (
        "copilot",
        "GitHub Copilot",
        &["copilot", "--acp", "--stdio"],
    ),
    ("codex", "Codex", &["codex-acp"]),
    ("pi", "pi", &["pi-acp"]),
    // Asks per its own modes and `permissions` settings, like Claude Code.
    ("agy", "Antigravity", &["agy", "acp"]),
];

/// OpenCode allows every tool by default and has no classifier: ask for all
/// but reads (`.env` files still ask, as in its defaults). OpenCode merges it
/// after the user's config files, so it shadows their permission rules (the
/// last matching rule wins); a daemon started with `OPENCODE_CONFIG_CONTENT`
/// set, even to `{}`, passes that on instead.
const OPENCODE_ASK: &str = r#"{"permissions":[
{"action":"*","resource":"*","effect":"ask"},
{"action":"read","resource":"*","effect":"allow"},
{"action":"read","resource":"*.env","effect":"ask"},
{"action":"read","resource":"*.env.*","effect":"ask"},
{"action":"read","resource":"*.env.example","effect":"allow"},
{"action":"glob","resource":"*","effect":"allow"},
{"action":"grep","resource":"*","effect":"allow"},
{"action":"question","resource":"*","effect":"allow"}]}"#;

/// What dev's config file says of the agents: `[agents.ID]` tables.
#[derive(Default, Deserialize)]
struct ConfigFile {
    #[serde(default)]
    agents: BTreeMap<String, Configured>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Configured {
    /// Arguments added to the agent's command line.
    #[serde(default)]
    args: Vec<String>,
}

impl Registry {
    /// [`Registry::from_env`], each agent run with the `args` that the config
    /// file at `config` gives it, if any: `[agents.agy] args = ["--sandbox"]`.
    pub fn load(config: Option<&Path>) -> Self {
        let mut registry = Self::from_env();
        let Some(path) = config else { return registry };
        let Ok(text) = std::fs::read_to_string(path) else {
            return registry;
        };
        let parsed: ConfigFile = toml_edit::de::from_str(&text).unwrap_or_else(|error| {
            tracing::warn!("{}: its agents are ignored: {error}", path.display());
            ConfigFile::default()
        });
        for (id, configured) in parsed.agents {
            match registry.agents.iter_mut().find(|agent| agent.id == id) {
                Some(agent) => agent.command.extend(configured.args),
                None => tracing::warn!("{}: no agent named {id}", path.display()),
            }
        }
        registry
    }

    /// The built-in agents, and `custom` when `$DEV_AGENT_CMD` gives its
    /// command; `$DEV_AGENT_APPROVALS=1` gives it the `approvals` option, and
    /// `$DEV_AGENT_STEERING` (`extension`, the default, `prompt` or `none`) its
    /// [`Steering`].
    fn from_env() -> Self {
        let mut agents: Vec<AgentSpec> = BUILTIN
            .iter()
            .map(|(id, name, command)| AgentSpec {
                id: (*id).into(),
                name: (*name).into(),
                command: command.iter().map(|s| (*s).into()).collect(),
                env: builtin_env(id),
                approvals: *id == "opencode",
                steering: if *id == "agy" {
                    Steering::Prompt
                } else {
                    Steering::Extension
                },
            })
            .collect();
        let custom = std::env::var("DEV_AGENT_CMD")
            .ok()
            .map(|cmd| cmd.split_whitespace().map(String::from).collect::<Vec<_>>())
            .filter(|command| !command.is_empty());
        let has_custom = custom.is_some();
        if let Some(command) = custom {
            agents.push(AgentSpec {
                id: "custom".into(),
                name: "Custom ($DEV_AGENT_CMD)".into(),
                command,
                env: Vec::new(),
                approvals: std::env::var_os("DEV_AGENT_APPROVALS").is_some_and(|v| v == "1"),
                steering: std::env::var("DEV_AGENT_STEERING")
                    .ok()
                    .and_then(|value| Steering::parse(&value))
                    .unwrap_or(Steering::Extension),
            });
        }
        Self {
            agents,
            custom: has_custom,
        }
    }

    pub fn get(&self, id: &str) -> Option<&AgentSpec> {
        self.agents.iter().find(|agent| agent.id == id)
    }

    /// The ids of its agents: the harnesses.
    pub fn ids(&self) -> Vec<String> {
        self.agents.iter().map(|agent| agent.id.clone()).collect()
    }

    pub fn default_id(&self) -> Option<&str> {
        if self.custom {
            return Some("custom");
        }
        self.agents
            .iter()
            .find(|agent| is_available(&agent.command[0]))
            .map(|agent| agent.id.as_str())
    }

    pub fn to_json(&self) -> Value {
        let agents: Vec<Value> = self
            .agents
            .iter()
            .map(|agent| {
                json!({
                    "id": agent.id,
                    "name": agent.name,
                    "command": agent.command,
                    "available": is_available(&agent.command[0]),
                })
            })
            .collect();
        json!({ "agents": agents, "default": self.default_id() })
    }
}

/// Claude Code reads the `CLAUDE.md` of the additional directories of a
/// workspace (its other trees) only when told to.
const CLAUDE_ADDED_MD: &str = "CLAUDE_CODE_ADDITIONAL_DIRECTORIES_CLAUDE_MD";

fn builtin_env(id: &str) -> Vec<(String, String)> {
    const CONTENT: &str = "OPENCODE_CONFIG_CONTENT";
    if id == "opencode" && std::env::var_os(CONTENT).is_none() {
        return vec![(CONTENT.into(), OPENCODE_ASK.into())];
    }
    if id == "claude" && std::env::var_os(CLAUDE_ADDED_MD).is_none() {
        return vec![(CLAUDE_ADDED_MD.into(), "1".into())];
    }
    Vec::new()
}

fn is_executable(path: &Path) -> bool {
    path.metadata()
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

/// Whether `program` resolves to an executable the way `execvp` would look it up.
pub fn is_available(program: &str) -> bool {
    if program.contains('/') {
        return is_executable(Path::new(program));
    }
    std::env::var_os("PATH").is_some_and(|path| {
        std::env::split_paths(&path).any(|dir| is_executable(&dir.join(program)))
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_config_file_adds_arguments_to_an_agent() {
        let path = std::env::temp_dir().join(format!("dev-registry-{}.toml", std::process::id()));
        let text = "[plugins]\n[agents.agy]\nargs = [\"--sandbox\", \"-x\"]\n[agents.nobody]\n";
        std::fs::write(&path, text).unwrap();
        let registry = super::Registry::load(Some(&path));
        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            registry.get("agy").unwrap().command,
            ["agy", "acp", "--sandbox", "-x"]
        );
        assert_eq!(
            registry.get("claude").unwrap().command,
            ["claude-agent-acp"]
        );
    }

    #[test]
    fn the_opencode_rules_are_json() {
        let rules: serde_json::Value = serde_json::from_str(super::OPENCODE_ASK).unwrap();
        assert_eq!(rules["permissions"][0]["effect"], "ask");
    }
}

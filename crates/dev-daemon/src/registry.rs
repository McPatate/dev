use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use serde_json::{Value, json};

pub struct AgentSpec {
    pub id: String,
    pub name: String,
    pub command: Vec<String>,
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
];

impl Registry {
    pub fn from_env() -> Self {
        let mut agents: Vec<AgentSpec> = BUILTIN
            .iter()
            .map(|(id, name, command)| AgentSpec {
                id: (*id).into(),
                name: (*name).into(),
                command: command.iter().map(|s| (*s).into()).collect(),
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

//! "Always allow" rules of the daemon's own, for the permission requests whose
//! agent offers no `allow_always` option: the daemon then adds one, and a rule
//! the user makes with it answers the same request with its `allow_once`
//! option from then on. A rule is deliberately narrow: one workspace, one
//! agent, one tool, and for a shell tool the exact command, for a file tool the
//! exact path. Generalising (command prefixes, patterns) is left to the
//! harnesses. Kept in `rules.json` in the state dir.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::state::{lock, now};
use crate::store;

const FILE: &str = "rules.json";

/// The option id of the `allow_always` option the daemon adds.
pub const ALWAYS: &str = "dev:always";

/// The shell tools, by their name, whose rules hold one command.
const SHELL_TOOLS: [&str; 3] = ["Bash", "Shell", "shell"];
/// The file tools, by their name, whose rules hold one path.
const FILE_TOOLS: [&str; 6] = [
    "Edit",
    "MultiEdit",
    "Write",
    "Read",
    "NotebookEdit",
    "Delete",
];

/// What a rule covers: a tool, with the exact command or path for a shell
/// or file tool.
#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct Subject {
    pub tool: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

impl Subject {
    /// What a permission request is about, as far as a rule can cover it:
    /// the tool's name (`tool_name`, an MCP tool's whole name) or else its
    /// kind for a shell or file call, its input and its locations. `None` when
    /// no narrow rule fits: a shell call without its command, a file call
    /// without its path, another call without a tool name.
    pub fn of(
        tool_name: Option<&str>,
        kind: Option<&str>,
        input: Option<&Value>,
        locations: &[String],
    ) -> Option<Self> {
        let field = |keys: &[&str]| {
            keys.iter()
                .find_map(|key| input?.get(*key)?.as_str())
                .filter(|value| !value.trim().is_empty())
                .map(str::to_owned)
        };
        if let Some(name) = tool_name.filter(|name| name.starts_with("mcp__")) {
            return Some(Self::tool(name));
        }
        let shell = tool_name.is_some_and(|name| SHELL_TOOLS.contains(&name))
            || (tool_name.is_none() && kind == Some("execute"));
        let file = tool_name.is_some_and(|name| FILE_TOOLS.contains(&name))
            || (tool_name.is_none() && matches!(kind, Some("edit" | "delete" | "move" | "read")));
        let tool = tool_name.or(kind)?.to_owned();
        if shell {
            let command = field(&["command", "cmd"])?;
            return Some(Self {
                command: Some(command),
                ..Self::tool(&tool)
            });
        }
        if file {
            let path = field(&["file_path", "path", "notebook_path"])
                .or_else(|| locations.first().cloned())?;
            return Some(Self {
                path: Some(path),
                ..Self::tool(&tool)
            });
        }
        tool_name.map(Self::tool)
    }

    fn tool(tool: &str) -> Self {
        Self {
            tool: tool.to_owned(),
            command: None,
            path: None,
        }
    }

    /// It in words: `Bash: cargo test`, `edit: /src/main.rs`, `WebFetch`.
    pub fn describe(&self) -> String {
        match (&self.command, &self.path) {
            (Some(command), _) => format!("{}: {command}", self.tool),
            (None, Some(path)) => format!("{}: {path}", self.tool),
            (None, None) => self.tool.clone(),
        }
    }

    /// The option the daemon adds to a request about it.
    pub fn option(&self, agent: &str) -> Value {
        json!({
            "id": ALWAYS,
            "name": format!(
                "Always allow {} (in this workspace, for {agent})",
                self.describe()
            ),
            "kind": "allow_always",
            "dev_rule": self,
        })
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Rule {
    pub id: u64,
    /// The workspace's home.
    pub home: PathBuf,
    pub agent: String,
    #[serde(flatten)]
    pub subject: Subject,
    pub created: u64,
}

impl Rule {
    fn entry(&self) -> Value {
        let mut entry = serde_json::to_value(self).unwrap_or(Value::Null);
        entry["description"] = self.subject.describe().into();
        entry
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Kept {
    #[serde(default)]
    last: u64,
    #[serde(default)]
    rules: Vec<Rule>,
}

/// Every workspace's rules.
pub struct Rules {
    file: PathBuf,
    kept: Mutex<Kept>,
}

impl Rules {
    /// What is kept in `state`, the daemon's state dir.
    pub fn load(state: &Path) -> Self {
        let file = state.join(FILE);
        let kept = match std::fs::read(&file) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|error| {
                tracing::warn!("cannot read {}: {error}", file.display());
                Kept::default()
            }),
            Err(_) => Kept::default(),
        };
        Self {
            file,
            kept: Mutex::new(kept),
        }
    }

    fn keep(&self, kept: &Kept) {
        let bytes = serde_json::to_vec_pretty(kept).expect("rules serialize");
        if let Err(error) = store::write_private(&self.file, &bytes) {
            tracing::warn!("cannot keep the rules in {}: {error}", self.file.display());
        }
    }

    /// The rule of the workspace at `home` and `agent` that covers `subject`.
    pub fn find(&self, home: &Path, agent: &str, subject: &Subject) -> Option<u64> {
        let kept = lock(&self.kept);
        kept.rules
            .iter()
            .find(|r| r.home == home && r.agent == agent && r.subject == *subject)
            .map(|r| r.id)
    }

    /// Adds the rule that `agent` may always do `subject` in the workspace at
    /// `home`, unless it exists; its id.
    pub fn add(&self, home: &Path, agent: &str, subject: Subject) -> u64 {
        if let Some(id) = self.find(home, agent, &subject) {
            return id;
        }
        let mut kept = lock(&self.kept);
        kept.last += 1;
        let id = kept.last;
        kept.rules.push(Rule {
            id,
            home: home.to_path_buf(),
            agent: agent.to_owned(),
            subject,
            created: now(),
        });
        self.keep(&kept);
        id
    }

    /// The rules of the workspace at `home`, as `dev/rules` lists them.
    pub fn of(&self, home: &Path) -> Vec<Value> {
        let kept = lock(&self.kept);
        kept.rules
            .iter()
            .filter(|r| r.home == home)
            .map(Rule::entry)
            .collect()
    }

    /// Removes the rule `id` of the workspace at `home`; whether it was there.
    pub fn remove(&self, home: &Path, id: u64) -> bool {
        let mut kept = lock(&self.kept);
        let before = kept.rules.len();
        kept.rules.retain(|r| !(r.home == home && r.id == id));
        let removed = kept.rules.len() != before;
        if removed {
            self.keep(&kept);
        }
        removed
    }

    /// Removes every rule of the workspace at `home`; how many there were.
    pub fn clear(&self, home: &Path) -> usize {
        let mut kept = lock(&self.kept);
        let before = kept.rules.len();
        kept.rules.retain(|r| r.home != home);
        let removed = before - kept.rules.len();
        if removed > 0 {
            self.keep(&kept);
        }
        removed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subjects_are_narrow() {
        let bash = json!({ "command": "cargo test" });
        let subject = Subject::of(Some("Bash"), Some("execute"), Some(&bash), &[]).unwrap();
        assert_eq!(subject.describe(), "Bash: cargo test");
        assert!(Subject::of(Some("Bash"), None, None, &[]).is_none());
        let located = ["/r/a.rs".to_owned()];
        let edit = Subject::of(None, Some("edit"), None, &located).unwrap();
        assert_eq!(edit.describe(), "edit: /r/a.rs");
        let mcp = Subject::of(Some("mcp__dev__send_message"), Some("other"), None, &[]);
        assert_eq!(mcp.unwrap().describe(), "mcp__dev__send_message");
        assert!(Subject::of(None, Some("other"), None, &[]).is_none());
        assert!(Subject::of(None, Some("execute"), None, &[]).is_none());
    }
}

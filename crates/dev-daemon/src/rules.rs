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
        // Keys match whatever their case and underscores: Claude Code's
        // `file_path`, Antigravity's `CommandLine` and `Path`.
        let field = |keys: &[&str]| {
            let members = input?.as_object()?;
            let normal = |key: &str| key.replace('_', "").to_ascii_lowercase();
            keys.iter()
                .find_map(|key| {
                    members
                        .iter()
                        .find(|(name, _)| normal(name) == *key)
                        .and_then(|(_, value)| value.as_str())
                })
                .filter(|value| !value.trim().is_empty())
                .map(str::to_owned)
        };
        if let Some(name) = tool_name.filter(|name| name.starts_with("mcp__")) {
            return Some(Self::tool(name));
        }
        // The kind counts whatever the name: a shell or file tool the lists
        // miss is never covered whole.
        let shell =
            tool_name.is_some_and(|name| SHELL_TOOLS.contains(&name)) || kind == Some("execute");
        let file = tool_name.is_some_and(|name| FILE_TOOLS.contains(&name))
            || matches!(kind, Some("edit" | "delete" | "move" | "read"));
        let tool = tool_name.or(kind)?.to_owned();
        if shell {
            let command = field(&["command", "cmd", "commandline"])?;
            return Some(Self {
                command: Some(command),
                ..Self::tool(&tool)
            });
        }
        if file {
            let path = field(&["filepath", "path", "notebookpath"])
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

    /// [`Subject::describe`] cut to a line of 120 characters at most, for a
    /// note an editor collapses with others of the same rule.
    pub fn short(&self) -> String {
        const MOST: usize = 120;
        let line = self.describe().replace(['\n', '\r'], " ");
        if line.chars().count() <= MOST {
            return line;
        }
        let kept: String = line.chars().take(MOST - 1).collect();
        format!("{kept}…")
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
        // Not narrowed, never covered: a shell or file call by a name the
        // lists miss, a command that is no string or is blank.
        let unknown_shell = json!({ "cmd_line": "rm -rf /" });
        let shell = Subject::of(Some("Terminal"), Some("execute"), Some(&unknown_shell), &[]);
        assert!(shell.is_none());
        let named = json!({ "command": "ls" });
        let shell = Subject::of(Some("Terminal"), Some("execute"), Some(&named), &[]).unwrap();
        assert_eq!(shell.describe(), "Terminal: ls");
        assert!(Subject::of(Some("Writer"), Some("edit"), None, &[]).is_none());
        let argv = json!({ "command": ["bash", "-lc", "ls"] });
        assert!(Subject::of(Some("Bash"), Some("execute"), Some(&argv), &[]).is_none());
        let blank = json!({ "command": "  " });
        assert!(Subject::of(Some("Bash"), Some("execute"), Some(&blank), &[]).is_none());
    }

    /// As Antigravity (`agy acp` 1.5.26) asks: no tool name, its own input keys.
    #[test]
    fn antigravity_requests_are_narrowed() {
        let run =
            json!({ "CommandLine": "echo hi", "WaitMsBeforeAsync": 5000, "toolSummary": "Echo" });
        let shell = Subject::of(None, Some("execute"), Some(&run), &[]).unwrap();
        assert_eq!(shell.describe(), "execute: echo hi");
        let write = json!({ "Content": "hi\n", "Overwrite": true, "Path": "/r/a.txt" });
        let file = Subject::of(None, Some("edit"), Some(&write), &[]).unwrap();
        assert_eq!(file.describe(), "edit: /r/a.txt");
        let summary_only = json!({ "toolSummary": "Echo" });
        assert!(Subject::of(None, Some("execute"), Some(&summary_only), &[]).is_none());
        assert!(Subject::of(None, Some("fetch"), Some(&summary_only), &[]).is_none());
    }

    #[test]
    fn short_descriptions_are_one_bounded_line() {
        let long = json!({ "command": format!("echo {}\nrm x", "a".repeat(300)) });
        let subject = Subject::of(Some("Bash"), None, Some(&long), &[]).unwrap();
        let short = subject.short();
        assert_eq!(short.chars().count(), 120);
        assert!(short.starts_with("Bash: echo aaa") && short.ends_with('…'));
        assert!(!short.contains('\n'));
    }
}

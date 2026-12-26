use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use serde_json::Value;

const BOLD: &str = "1";
const DIM: &str = "2";
const RED: &str = "31";
const GREEN: &str = "32";
const YELLOW: &str = "33";
const ACCENT: &str = "36";

const THOUGHT: &str = "┊ ";

/// The tools whose calls run a subagent (Claude Code's).
const SUBAGENT_TOOLS: [&str; 2] = ["Agent", "Task"];

#[derive(Clone, Copy, PartialEq)]
enum Stream {
    Message,
    Thought,
}

/// What the last lines written were, so prose and tool lines are set apart.
#[derive(Clone, Copy, PartialEq)]
enum Block {
    Other,
    Text,
    Tools,
}

/// Whose activity a [`Renderer`] prints.
pub enum View {
    /// The main agent's, each subagent being one line.
    Main,
    /// Only the subagent of this call id.
    Subagent(String),
}

struct Tool {
    id: String,
    kind: String,
    title: String,
    locations: Vec<Value>,
    status: String,
    subagent: bool,
    /// Its line was printed while it ran.
    announced: bool,
}

/// A subagent seen in the updates: a call of one of [`SUBAGENT_TOOLS`].
struct Subagent {
    id: String,
    /// Its short name: the one the daemon logged with its call, else made as
    /// the daemon makes one.
    name: String,
    /// What it was asked to do: its call's title.
    task: String,
    tools: u64,
    /// Its call returned and it went on working.
    background: bool,
    done: bool,
}

/// The subagents of the updates seen, in the order they started.
#[derive(Default)]
pub struct Subagents(Vec<Subagent>);

impl Subagents {
    /// Follows the subagents through one `dev/update` payload.
    pub fn track(&mut self, update: &Value) {
        let text = |key: &str| update[key].as_str();
        if text("kind") == Some("tool_call")
            && let Some(parent) = text("parent")
            && let Some(subagent) = self.0.iter_mut().find(|s| s.id == parent)
        {
            subagent.tools += 1;
            subagent.background |= subagent.done;
        }
        let Some(id) = text("id") else { return };
        let subagent = match self.0.iter_mut().position(|s| s.id == id) {
            Some(index) => &mut self.0[index],
            None if text("kind") == Some("tool_call")
                && text("tool_name").is_some_and(|name| SUBAGENT_TOOLS.contains(&name)) =>
            {
                let name = text("name").map_or_else(
                    || {
                        dev_socket::unique_name(id, |name| {
                            self.0.iter().any(|s| !s.done && s.name == name)
                        })
                    },
                    str::to_owned,
                );
                self.0.push(Subagent {
                    id: id.to_owned(),
                    name,
                    task: String::new(),
                    tools: 0,
                    background: false,
                    done: false,
                });
                self.0.last_mut().expect("just pushed")
            }
            None => return,
        };
        if let Some(title) = text("title") {
            subagent.task = flatten(title);
        }
        subagent.done |= matches!(text("status"), Some("completed" | "failed"));
    }

    /// The call id of the subagent called `name`, else of the one whose name
    /// alone starts with it, else of the latest one whose task starts with it,
    /// case aside. Of subagents sharing a name, the latest.
    pub fn find(&self, name: &str) -> Result<String> {
        let wanted = name.to_lowercase();
        let latest = |pred: &dyn Fn(&Subagent) -> bool| self.0.iter().rev().find(|s| pred(s));
        if let Some(subagent) = latest(&|s| s.name == wanted) {
            return Ok(subagent.id.clone());
        }
        let mut prefixed: Vec<&Subagent> = Vec::new();
        for subagent in self.0.iter().rev().filter(|s| s.name.starts_with(&wanted)) {
            if !prefixed.iter().any(|s| s.name == subagent.name) {
                prefixed.push(subagent);
            }
        }
        match prefixed[..] {
            [subagent] => return Ok(subagent.id.clone()),
            [_, _, ..] => {
                prefixed.reverse();
                bail!("{name} names several subagents:\n{}", pairs(&prefixed));
            }
            [] => {}
        }
        if let Some(subagent) = latest(&|s| s.task.to_lowercase().starts_with(&wanted)) {
            return Ok(subagent.id.clone());
        }
        if self.0.is_empty() {
            bail!("no subagent named {name}: the log has none");
        }
        let all: Vec<&Subagent> = self.0.iter().collect();
        bail!("no subagent named {name}; the log has:\n{}", pairs(&all))
    }

    fn get(&self, id: &str) -> Option<&Subagent> {
        self.0.iter().find(|s| s.id == id)
    }
}

/// `subagents` as `name  task` lines, the names aligned.
fn pairs(subagents: &[&Subagent]) -> String {
    let width = subagents.iter().map(|s| s.name.len()).max().unwrap_or(0);
    subagents
        .iter()
        .map(|s| {
            format!("  {:width$}  {}", s.name, s.task)
                .trim_end()
                .to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

impl Tool {
    fn done(&self) -> bool {
        matches!(self.status.as_str(), "completed" | "failed")
    }

    /// Its first location relative to `root`, with the number of the others, else
    /// the title on one line, else its id.
    fn label(&self, root: &Path) -> String {
        let Some(location) = self.locations.first() else {
            let title = flatten(&self.title);
            return if title.is_empty() {
                self.id.clone()
            } else {
                title
            };
        };
        let path = Path::new(location["path"].as_str().unwrap_or_default());
        let path = path.strip_prefix(root).unwrap_or(path).display();
        let mut label = match location["line"].as_u64() {
            Some(line) => format!("{path}:{line}"),
            None => path.to_string(),
        };
        if self.locations.len() > 1 {
            label.push_str(&format!(" +{}", self.locations.len() - 1));
        }
        label
    }
}

/// Turns `dev/update` payloads into terminal text as they arrive.
pub struct Renderer<W: Write> {
    out: W,
    color: bool,
    truecolor: bool,
    root: PathBuf,
    view: View,
    /// The subagents of the replayed updates, then of the live ones too.
    subagents: Subagents,
    /// The streamed text the cursor is in, if the last write was a chunk.
    stream: Option<Stream>,
    at_line_start: bool,
    printed: bool,
    block: Block,
    /// The current turn's tool calls, in the order they started.
    tools: Vec<Tool>,
}

impl<W: Write> Renderer<W> {
    /// `subagents` has followed the updates to replay already.
    pub fn new(out: W, color: bool, root: PathBuf, view: View, subagents: Subagents) -> Self {
        Self {
            out,
            color,
            truecolor: matches!(
                std::env::var("COLORTERM").as_deref(),
                Ok("truecolor" | "24bit")
            ),
            root,
            view,
            subagents,
            stream: None,
            at_line_start: true,
            printed: false,
            block: Block::Other,
            tools: Vec::new(),
        }
    }

    /// Renders one update; `live` ones also announce tool calls as they start.
    pub fn update(&mut self, update: &Value, live: bool) -> io::Result<()> {
        if live {
            self.subagents.track(update);
        }
        let parent = update["parent"].as_str();
        let shown = match &self.view {
            View::Main => parent.is_none(),
            View::Subagent(id) => parent == Some(id.as_str()),
        };
        if !shown {
            return Ok(());
        }
        let text = |key: &str| update[key].as_str().unwrap_or_default();
        match text("kind") {
            "turn_started" => {
                self.tools.clear();
                self.prompt(update)
            }
            "steered" => self.prompt(update),
            "message" => self.chunk(Stream::Message, text("text")),
            "thought" => self.chunk(Stream::Thought, text("text")),
            "tool_call" => {
                self.tools.push(Tool {
                    id: text("id").to_owned(),
                    kind: text("tool_kind").to_owned(),
                    title: text("title").to_owned(),
                    locations: update["locations"].as_array().cloned().unwrap_or_default(),
                    status: text("status").to_owned(),
                    subagent: SUBAGENT_TOOLS.contains(&text("tool_name")),
                    announced: false,
                });
                let index = self.tools.len() - 1;
                let tool = &self.tools[index];
                if tool.subagent && !tool.done() {
                    self.announce(index, live)
                } else if live || tool.done() {
                    self.tool_line(index)
                } else {
                    Ok(())
                }
            }
            "tool_call_update" => self.tool_call_update(update, live),
            "compaction" => self.compaction(update, live),
            "queued" => {
                let mut line = format!("+ queued #{} ({})", update["id"], text("mode"));
                if !text("note").is_empty() {
                    line.push_str(&format!(": {}", flatten(text("note"))));
                }
                self.line(&self.paint(DIM, &line))
            }
            "unqueued" => {
                let mut line = format!("- unqueued #{}", update["id"]);
                if !text("error").is_empty() {
                    line.push_str(&format!(": {}", flatten(text("error"))));
                }
                self.line(&self.paint(DIM, &line))
            }
            "error" => {
                let line = format!("error: {}", flatten(text("message")));
                self.line(&self.paint(RED, &line))
            }
            "note" => self.line(&self.paint(DIM, &flatten(text("text")))),
            "message_sent" | "message_received" => {
                let line = message_line(update);
                self.end_line()?;
                self.line(&self.paint(ACCENT, &line))
            }
            "message_released" | "message_dropped" | "draft_taken" => {
                let what = match text("kind") {
                    "message_released" => "released",
                    "message_dropped" => "dropped",
                    _ => "taken into the input",
                };
                let line = format!("◆ message #{} {what}", update["message"]);
                self.line(&self.paint(DIM, &line))
            }
            "turn_ended" => match text("stop_reason") {
                "end_turn" => self.end_line(),
                reason => self.line(&self.paint(YELLOW, &format!("turn ended: {reason}"))),
            },
            _ => Ok(()),
        }
    }

    /// Announces the tool calls of the current turn that have not finished.
    pub fn running_tools(&mut self) -> io::Result<()> {
        for index in 0..self.tools.len() {
            if !self.tools[index].done() && !self.tools[index].announced {
                self.tool_line(index)?;
            }
        }
        Ok(())
    }

    /// Announces a compaction running.
    pub fn compacting(&mut self) -> io::Result<()> {
        let line = self.paint(DIM, "compacting…");
        self.line(&line)
    }

    /// Renders a compaction once it ends, and as it starts when `live`; never its summary.
    fn compaction(&mut self, update: &Value, live: bool) -> io::Result<()> {
        let line = match update["status"].as_str() {
            Some("started") if live => return self.compacting(),
            Some("completed") => {
                let size = |key: &str| update[key].as_u64().map(tokens);
                let sizes = match (size("before"), size("after")) {
                    (Some(before), Some(after)) => format!("  {before} → {after}"),
                    (None, Some(after)) => format!("  → {after}"),
                    _ => String::new(),
                };
                self.paint(DIM, &format!("context compacted{sizes}"))
            }
            Some("failed") => {
                let mut line = "compaction failed".to_owned();
                if let Some(error) = update["error"].as_str() {
                    line.push_str(&format!(": {}", flatten(error)));
                }
                self.paint(RED, &line)
            }
            Some("cancelled") => self.paint(YELLOW, "compaction cancelled"),
            _ => return Ok(()),
        };
        self.line(&line)
    }

    /// Renders a pending `dev/permission` request.
    pub fn permission(&mut self, permission: &Value) -> io::Result<()> {
        let title = flatten(permission["title"].as_str().unwrap_or_default());
        let line = self.paint(YELLOW, &format!("? permission requested: {title}"));
        self.block_line(Block::Tools, &line)
    }

    pub fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }

    /// Ends a streamed line left open and flushes.
    pub fn finish(&mut self) -> io::Result<()> {
        self.end_line()?;
        self.out.flush()
    }

    fn prompt(&mut self, update: &Value) -> io::Result<()> {
        self.end_line()?;
        if self.printed {
            writeln!(self.out)?;
        }
        let marker = self.paint(ACCENT, "❯");
        let note = update["note"].as_str().filter(|n| !n.trim().is_empty());
        let stat = update["diff_stat"]
            .as_str()
            .and_then(|stat| stat.lines().rev().map(str::trim).find(|l| !l.is_empty()));
        let Some(note) = note else {
            let line = match stat {
                Some(stat) => format!("{marker} sketch  {}", self.paint(DIM, stat)),
                None => format!("{marker} sketch"),
            };
            return self.line(&line);
        };
        for (i, line) in note.trim_end().lines().enumerate() {
            if line.is_empty() {
                self.line("")?;
                continue;
            }
            let lead = if i == 0 { &marker } else { " " };
            let line = format!("{lead} {}", self.paint(BOLD, line));
            self.line(&line)?;
        }
        if let Some(stat) = stat {
            self.line(&format!(
                "  {}",
                self.paint(DIM, &format!("sketch: {stat}"))
            ))?;
        }
        Ok(())
    }

    fn tool_call_update(&mut self, update: &Value, live: bool) -> io::Result<()> {
        let id = update["id"].as_str().unwrap_or_default();
        let index = match self.tools.iter().position(|t| t.id == id) {
            Some(index) => index,
            None => {
                self.tools.push(Tool {
                    id: id.to_owned(),
                    kind: "other".into(),
                    title: String::new(),
                    locations: Vec::new(),
                    status: String::new(),
                    subagent: false,
                    announced: false,
                });
                self.tools.len() - 1
            }
        };
        let tool = &mut self.tools[index];
        let was_done = tool.done();
        if let Some(title) = update["title"].as_str() {
            tool.title = title.to_owned();
        }
        if let Some(locations) = update["locations"].as_array() {
            tool.locations.clone_from(locations);
        }
        if let Some(status) = update["status"].as_str() {
            tool.status = status.to_owned();
        }
        if !was_done && tool.done() {
            self.tool_line(index)?;
        } else if tool.subagent && !tool.done() {
            self.announce(index, live)?;
        }
        Ok(())
    }

    /// Prints the line of the running subagent of tool call `index` once it has a
    /// name, as it starts: live, or in a replay where it has not finished since.
    fn announce(&mut self, index: usize, live: bool) -> io::Result<()> {
        let tool = &self.tools[index];
        let named =
            !flatten(&tool.title).is_empty() && !SUBAGENT_TOOLS.contains(&tool.title.as_str());
        let finished = self.subagents.get(&tool.id).is_some_and(|s| s.done);
        if tool.announced || !named || (!live && finished) {
            return Ok(());
        }
        self.tools[index].announced = true;
        self.tool_line(index)
    }

    fn tool_line(&mut self, index: usize) -> io::Result<()> {
        let tool = &self.tools[index];
        let mut label = tool.label(&self.root);
        let (kind, detail) = match self.subagents.get(&tool.id).filter(|_| tool.subagent) {
            Some(subagent) => {
                label = format!("{} · {label}", subagent.name);
                ("subagent", subagent_detail(subagent))
            }
            None => (tool.kind.as_str(), String::new()),
        };
        let line = match tool.status.as_str() {
            "completed" => format!("{} {kind}  {label}{detail}", self.paint(GREEN, "✓")),
            "failed" => format!("{} {kind}  {label} failed{detail}", self.paint(RED, "✗")),
            _ => self.paint(DIM, &format!("▸ {kind}  {label}")),
        };
        self.block_line(Block::Tools, &line)
    }

    /// Writes streamed text, prefixing each thought line so it stays apart from
    /// messages. Text resuming after another line drops its leading newlines:
    /// that line already broke it.
    fn chunk(&mut self, stream: Stream, mut text: &str) -> io::Result<()> {
        if self.stream != Some(stream) {
            self.end_line()?;
            text = text.trim_start_matches('\n');
            if text.is_empty() {
                return Ok(());
            }
            self.separate(Block::Text)?;
        }
        if text.is_empty() {
            return Ok(());
        }
        self.stream = Some(stream);
        self.printed = true;
        for piece in text.split_inclusive('\n') {
            let (body, newline) = match piece.strip_suffix('\n') {
                Some(body) => (body, "\n"),
                None => (piece, ""),
            };
            let mut out = String::new();
            if self.at_line_start && stream == Stream::Thought {
                out.push_str(THOUGHT);
            }
            out.push_str(body);
            if stream == Stream::Thought && !out.is_empty() {
                out = self.paint(DIM, &out);
            }
            write!(self.out, "{out}{newline}")?;
            self.at_line_start = !newline.is_empty();
        }
        Ok(())
    }

    fn line(&mut self, text: &str) -> io::Result<()> {
        self.block_line(Block::Other, text)
    }

    fn block_line(&mut self, block: Block, text: &str) -> io::Result<()> {
        self.end_line()?;
        self.separate(block)?;
        writeln!(self.out, "{text}")?;
        self.printed = true;
        Ok(())
    }

    /// Starts lines of `block`, after a blank line when they follow lines of the
    /// other of text and tools.
    fn separate(&mut self, block: Block) -> io::Result<()> {
        if block != Block::Other && self.block != Block::Other && self.block != block {
            writeln!(self.out)?;
        }
        self.block = block;
        Ok(())
    }

    fn end_line(&mut self) -> io::Result<()> {
        if !self.at_line_start {
            writeln!(self.out)?;
            self.at_line_start = true;
        }
        self.stream = None;
        Ok(())
    }

    fn paint(&self, code: &str, text: &str) -> String {
        if self.color {
            let code = match (self.truecolor, code) {
                (true, ACCENT) => "38;2;255;115;153",
                (true, GREEN) => "38;2;128;255;204",
                _ => code,
            };
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_owned()
        }
    }
}

/// What a subagent's line tells besides its name: its tool calls and whether
/// it went on in the background.
fn subagent_detail(subagent: &Subagent) -> String {
    let calls = match subagent.tools {
        0 => String::new(),
        1 => "1 tool call".to_owned(),
        n => format!("{n} tool calls"),
    };
    match (calls.is_empty(), subagent.background) {
        (true, false) => String::new(),
        (true, true) => "  (in the background)".to_owned(),
        (false, false) => format!("  ({calls})"),
        (false, true) => format!("  ({calls}, in the background)"),
    }
}

/// A token count as `950`, `1.5k`, `412k` or `1.2M`.
fn tokens(count: u64) -> String {
    let count = count as f64;
    match count {
        ..1e3 => format!("{count}"),
        ..1e4 => format!("{:.1}k", count / 1e3),
        ..1e6 => format!("{:.0}k", count / 1e3),
        _ => format!("{:.1}M", count / 1e6),
    }
}

/// `text` on one line: its lines trimmed and joined with spaces.
fn flatten(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The line of a `message_sent` or `message_received` update: who to or from,
/// what became of it, and its text on one line.
fn message_line(update: &Value) -> String {
    let text = |key: &str| update[key].as_str().unwrap_or_default();
    let (peer, workspace) = if text("kind") == "message_sent" {
        (format!("sent to {}", text("to")), text("to_workspace"))
    } else {
        (
            format!("message from {}", text("from")),
            text("from_workspace"),
        )
    };
    let mut line = format!("◆ {peer}");
    if !workspace.is_empty() {
        line.push_str(&format!(" in {workspace}"));
    }
    match (text("delivery"), text("reason")) {
        ("held", "hop_cap") => line.push_str(" (held: hop cap)"),
        ("", _) => {}
        (delivery, _) => line.push_str(&format!(" ({delivery})")),
    }
    line.push_str(&format!(": {}", flatten(text("text"))));
    line
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn started(id: &str, task: &str) -> Value {
        json!({ "kind": "tool_call", "id": id, "tool_name": "Agent", "title": task })
    }

    #[test]
    fn subagents_are_found_by_name_prefix_or_task() {
        // Two ids whose names share their first letter but differ.
        let ids: Vec<String> = (0..).map(|n| format!("call-{n}")).take(200).collect();
        let (a, b) = ids
            .iter()
            .flat_map(|a| ids.iter().map(move |b| (a, b)))
            .find(|(a, b)| {
                let (x, y) = (dev_socket::subagent_name(a), dev_socket::subagent_name(b));
                x != y && x[..1] == y[..1]
            })
            .unwrap();
        let mut subagents = Subagents::default();
        subagents.track(&started(a, "Review the daemon"));
        subagents.track(&started(b, "Fix the tests"));
        let name = dev_socket::subagent_name(a);
        assert_eq!(subagents.find(&name).unwrap(), *a);
        assert_eq!(subagents.find(&name[..name.len() - 1]).unwrap(), *a);
        assert_eq!(subagents.find("fix").unwrap(), *b);
        let ambiguous = subagents.find(&name[..1]).unwrap_err().to_string();
        assert!(
            ambiguous.starts_with(&format!("{} names several subagents:\n", &name[..1])),
            "{ambiguous}"
        );
        assert!(ambiguous.contains("Review the daemon") && ambiguous.contains("Fix the tests"));
    }

    #[test]
    fn a_name_two_running_subagents_would_share_gets_a_suffix() {
        let name = dev_socket::subagent_name("call-0");
        let twin = (1..)
            .map(|n| format!("call-{n}"))
            .find(|id| dev_socket::subagent_name(id) == name)
            .unwrap();
        let mut subagents = Subagents::default();
        subagents.track(&started("call-0", "one"));
        subagents.track(&started(&twin, "two"));
        assert_eq!(subagents.find(&format!("{name}-2")).unwrap(), twin);
        assert_eq!(subagents.find(&name).unwrap(), "call-0");
    }

    #[test]
    fn the_name_the_daemon_logged_wins() {
        let name = dev_socket::subagent_name("call-0");
        let mut subagents = Subagents::default();
        let mut call = started("call-0", "one");
        call["name"] = format!("{name}-2").into();
        subagents.track(&call);
        assert_eq!(subagents.find(&format!("{name}-2")).unwrap(), "call-0");
    }

    #[test]
    fn messages_read_as_one_line() {
        let sent = serde_json::json!({
            "kind": "message_sent", "to": "main", "text": "found it\nin parser.rs",
            "delivery": "queued",
        });
        assert_eq!(
            message_line(&sent),
            "◆ sent to main (queued): found it in parser.rs"
        );
        let held = serde_json::json!({
            "kind": "message_received", "from": "oak", "from_workspace": "other",
            "text": "x", "delivery": "held", "reason": "hop_cap",
        });
        assert_eq!(
            message_line(&held),
            "◆ message from oak in other (held: hop cap): x"
        );
    }
}

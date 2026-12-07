use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde_json::Value;

const BOLD: &str = "1";
const DIM: &str = "2";
const RED: &str = "31";
const GREEN: &str = "32";
const YELLOW: &str = "33";
const CYAN: &str = "36";

const THOUGHT: &str = "┊ ";

#[derive(Clone, Copy, PartialEq)]
enum Stream {
    Message,
    Thought,
}

struct Tool {
    id: String,
    kind: String,
    title: String,
    locations: Vec<Value>,
    status: String,
}

impl Tool {
    fn done(&self) -> bool {
        matches!(self.status.as_str(), "completed" | "failed")
    }

    /// The title on one line, else its first location relative to `root`, else its id.
    fn label(&self, root: &Path) -> String {
        let title = flatten(&self.title);
        if !title.is_empty() {
            return title;
        }
        let Some(location) = self.locations.first() else {
            return self.id.clone();
        };
        let path = Path::new(location["path"].as_str().unwrap_or_default());
        let path = path.strip_prefix(root).unwrap_or(path).display();
        match location["line"].as_u64() {
            Some(line) => format!("{path}:{line}"),
            None => path.to_string(),
        }
    }
}

/// Turns `dev/update` payloads into terminal text as they arrive.
pub struct Renderer<W: Write> {
    out: W,
    color: bool,
    root: PathBuf,
    /// The streamed text the cursor is in, if the last write was a chunk.
    stream: Option<Stream>,
    at_line_start: bool,
    printed: bool,
    /// The current turn's tool calls, in the order they started.
    tools: Vec<Tool>,
}

impl<W: Write> Renderer<W> {
    pub fn new(out: W, color: bool, root: PathBuf) -> Self {
        Self {
            out,
            color,
            root,
            stream: None,
            at_line_start: true,
            printed: false,
            tools: Vec::new(),
        }
    }

    /// Renders one update; `live` ones also announce tool calls as they start.
    pub fn update(&mut self, update: &Value, live: bool) -> io::Result<()> {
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
                });
                let index = self.tools.len() - 1;
                if live || self.tools[index].done() {
                    self.tool_line(index)
                } else {
                    Ok(())
                }
            }
            "tool_call_update" => self.tool_call_update(update),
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
            if !self.tools[index].done() {
                self.tool_line(index)?;
            }
        }
        Ok(())
    }

    /// Renders a pending `dev/permission` request.
    pub fn permission(&mut self, permission: &Value) -> io::Result<()> {
        let title = flatten(permission["title"].as_str().unwrap_or_default());
        self.line(&self.paint(YELLOW, &format!("? permission requested: {title}")))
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
        let marker = self.paint(CYAN, "❯");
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

    fn tool_call_update(&mut self, update: &Value) -> io::Result<()> {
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
        }
        Ok(())
    }

    fn tool_line(&mut self, index: usize) -> io::Result<()> {
        let tool = &self.tools[index];
        let label = tool.label(&self.root);
        let line = match tool.status.as_str() {
            "completed" => format!("{} {}  {label}", self.paint(GREEN, "✓"), tool.kind),
            "failed" => format!("{} {}  {label} failed", self.paint(RED, "✗"), tool.kind),
            _ => self.paint(DIM, &format!("▸ {}  {label}", tool.kind)),
        };
        self.line(&line)
    }

    /// Writes streamed text, prefixing each thought line so it stays apart from
    /// messages. Text resuming after another line drops its leading newlines:
    /// that line already broke it.
    fn chunk(&mut self, stream: Stream, mut text: &str) -> io::Result<()> {
        if self.stream != Some(stream) {
            self.end_line()?;
            text = text.trim_start_matches('\n');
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
        self.end_line()?;
        writeln!(self.out, "{text}")?;
        self.printed = true;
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
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_owned()
        }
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

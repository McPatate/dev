//! `dev mcp`: the MCP server dev-daemon gives each agent session, over stdio
//! (newline-delimited JSON-RPC), started by the harness. Its tools let the
//! agent see the sessions of its workspace (or of others) and send them
//! messages, and see the trees of its workspace, add one for a branch and
//! open that branch's PR; it talks to the daemon on `$DEV_SOCKET`, as the session
//! `$DEV_SESSION` of the workspace `$DEV_ROOT`, and connects only once a tool
//! is called.
//!
//! The few methods a tools-only server needs (`initialize`, `tools/list`,
//! `tools/call`, `ping`) are implemented here rather than with the official
//! SDK, which would bring an async runtime and a schema generator into a
//! process every agent starts.

use std::io::{self, BufRead, Write};

use anyhow::{Result, anyhow};
use serde_json::{Value, json};

use crate::Daemon;

const VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];

const INSTRUCTIONS: &str = "dev runs several agent sessions side by side in a workspace. \
list_sessions shows them; send_message hands another session a message, which runs there as \
a prompt, or reaches its running turn at the agent's next step (mode queue waits for that turn \
to end instead), never returning its reply: tell it in the message what to send back, and to \
whom.\n\n\
A workspace holds git trees: checkouts, each on a branch that is often a pull request's, which \
the user reviews there. workspace shows them and which one you work in. Keep a tree on its \
branch: work that does not belong to that branch or its PR (an unrelated fix, a change for a \
PR of its own) goes in a tree of its own, which add_tree makes, never by switching branches or \
checking another one out in a tree that exists. create_pr pushes such a tree's branch and \
opens its draft PR, which the user then finds in the workspace.\n\n\
The trees are shared with the user, who reads and edits them as you do: none is theirs alone \
or yours alone. A branch is changed in the tree that has it checked out, by commits on that \
local branch, pushed from there: the user sees them in their own git before GitHub does. \
Never build commits elsewhere (a detached HEAD, another tree) and push them to a branch a \
tree has checked out: that tree no longer matches GitHub. Commits you did not make in a tree \
are the user's or another session's (git log tells whose): build on them. Uncommitted \
changes that are not yours are the user's work in progress: ask before you change or move \
that tree.\n\n\
In a stack of pull requests, once you committed to a branch that has others above it, \
restack pushes it and moves the branches above onto it in one step, and dev brings the \
trees on them along: do not rebase and push those by hand. It names the trees it left as \
they were: tell the user of each.\n\n\
The user follows what happens to the branches they review. When you rewrite commits that are \
pushed (amend, rebase, force push), say in your reply which branch and why.";

/// Who the server speaks for.
struct Caller {
    root: String,
    session: String,
}

pub fn serve() -> Result<()> {
    let var = |name: &str| {
        std::env::var(name)
            .ok()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow!("{name} is not set: dev mcp is started by dev-daemon's agents"))
    };
    let caller = Caller {
        root: var("DEV_ROOT")?,
        session: var("DEV_SESSION")?,
    };
    let mut daemon: Option<Daemon> = None;
    let stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();
    for line in stdin.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(message) => handle(&caller, &mut daemon, &message),
            Err(error) => Some(json!({
                "jsonrpc": "2.0",
                "id": null,
                "error": { "code": -32700, "message": format!("parse error: {error}") },
            })),
        };
        if let Some(reply) = reply {
            serde_json::to_writer(&mut stdout, &reply)?;
            stdout.write_all(b"\n")?;
            stdout.flush()?;
        }
    }
    Ok(())
}

/// The reply to `message`; `None` for a notification.
fn handle(caller: &Caller, daemon: &mut Option<Daemon>, message: &Value) -> Option<Value> {
    let id = message.get("id")?.clone();
    let method = message["method"].as_str().unwrap_or_default();
    let params = &message["params"];
    let result = match method {
        "initialize" => {
            let asked = params["protocolVersion"].as_str().unwrap_or_default();
            let version = VERSIONS
                .into_iter()
                .find(|v| *v == asked)
                .unwrap_or(VERSIONS[0]);
            Ok(json!({
                "protocolVersion": version,
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "dev", "version": env!("CARGO_PKG_VERSION") },
                "instructions": INSTRUCTIONS,
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tools() })),
        "tools/call" => Ok(call(caller, daemon, params)),
        _ => Err(json!({ "code": -32601, "message": format!("method not found: {method}") })),
    };
    Some(match result {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err(error) => json!({ "jsonrpc": "2.0", "id": id, "error": error }),
    })
}

fn tools() -> Value {
    json!([
        {
            "name": "list_sessions",
            "description": "List the agent sessions of your workspace (or of another, or all): \
                each one's name, agent, state (idle, working, waiting for the user, closed), \
                where it works (a tree shared with the others, or its own worktree and branch) \
                and what it does or was last asked.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "workspace": {
                        "type": "string",
                        "description": "Another workspace, by name or home path; \"*\" for all. \
                            Default: yours.",
                    },
                },
            },
            "annotations": { "readOnlyHint": true },
        },
        {
            "name": "workspace",
            "description": "Show the workspace you work in: its git trees, each with its path, \
                the branch checked out, its pull request if it has one, whether it has \
                uncommitted changes or stands apart from its remote branch, and which one is \
                your working directory. Look at it before \
                starting work that may belong to another branch than the one you are on.",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": { "readOnlyHint": true },
        },
        {
            "name": "add_tree",
            "description": "Add a git tree to your workspace for a branch: a checkout of its \
                own, in a new directory, beside the trees that exist. The branch is made from \
                base when it does not exist yet. Use it for work that does not belong to the \
                branch of the tree you are in (an unrelated fix, a separate PR), not git \
                checkout or git switch there: that tree and its PR stay as the user reviews \
                them. Returns the new tree's path: work there with absolute paths.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "branch": { "type": "string", "description": "The branch to check out, made if new." },
                    "base": {
                        "type": "string",
                        "description": "The branch a new one starts from and its PR targets. \
                            Default: the repository's default branch.",
                    },
                    "repo": {
                        "type": "string",
                        "description": "owner/name on GitHub. Default: the repository of the \
                            tree you work in.",
                    },
                },
                "required": ["branch"],
            },
        },
        {
            "name": "restack",
            "description": "After you committed to the branch of a pull request that has others \
                above it in a stack of GitHub's: push that branch and, in the same push, the \
                branches above it with their commits made again on top of it. The trees on \
                those branches then follow, but for those with uncommitted changes or commits \
                of their own, which are named: tell the user of them. Nothing is pushed when a \
                commit does not apply; it says which.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tree": {
                        "type": "string",
                        "description": "The path of the tree whose branch you committed to, as workspace gave it.",
                    },
                },
                "required": ["tree"],
            },
        },
        {
            "name": "create_pr",
            "description": "Push the branch of a tree of your workspace and open a draft pull \
                request of it against its base. Commit first. The tree becomes that PR's, and \
                the user finds it in the workspace to review. Not for a tree that has a PR.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tree": {
                        "type": "string",
                        "description": "The tree's path, as workspace or add_tree gave it.",
                    },
                    "title": { "type": "string" },
                    "body": { "type": "string" },
                },
                "required": ["tree", "title"],
            },
        },
        {
            "name": "send_message",
            "description": "Send a message to another session, as a prompt that says it is \
                from you. By default (mode now) it goes as the user's prompts do: it starts a turn \
                there if the session is idle (a closed one is opened), and if it is at work its \
                agent reads it at its next step, without waiting for its turn to end (or after \
                that turn when its agent cannot take it mid-turn). Mode queue always waits for \
                the running turn to end, not to interrupt it; mode draft offers it to the user in \
                that session's input instead. Returns what happened, never the reply: ask in the \
                message for an answer by send_message if you need one. Long chains of sessions \
                messaging each other without the user are held for the user.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "to": {
                        "type": "string",
                        "description": "A session of your workspace by name or id (main, oak), \
                            or of another as <workspace>/<session>.",
                    },
                    "message": { "type": "string" },
                    "mode": { "type": "string", "enum": ["now", "queue", "draft"] },
                },
                "required": ["to", "message"],
            },
        },
    ])
}

/// The result of `tools/call`: a tool's failure is its result, `isError`.
fn call(caller: &Caller, daemon: &mut Option<Daemon>, params: &Value) -> Value {
    let arguments = &params["arguments"];
    let outcome = match params["name"].as_str().unwrap_or_default() {
        "list_sessions" => list(caller, daemon, arguments["workspace"].as_str()),
        "send_message" => send(caller, daemon, arguments),
        "workspace" => workspace(caller, daemon),
        "add_tree" => add_tree(caller, daemon, arguments),
        "create_pr" => create_pr(daemon, arguments),
        "restack" => restack(daemon, arguments),
        other => Err(anyhow!("unknown tool {other}")),
    };
    match outcome {
        Ok(text) => json!({ "content": [{ "type": "text", "text": text }] }),
        Err(error) => json!({
            "content": [{ "type": "text", "text": format!("{error:#}") }],
            "isError": true,
        }),
    }
}

/// Calls the daemon, connecting on first use and once more if it went away.
fn request(daemon: &mut Option<Daemon>, method: &str, params: Value) -> Result<Value> {
    for attempt in 0..2 {
        if daemon.is_none() {
            *daemon = Some(Daemon::connect()?);
        }
        let connected = daemon.as_mut().expect("connected above");
        match connected.request(method, params.clone()) {
            Err(error) if attempt == 0 && gone(&error) => {
                *daemon = None;
            }
            result => return result,
        }
    }
    unreachable!("the second attempt returns")
}

/// Whether `error` is the daemon's connection lost before it read the request.
fn gone(error: &anyhow::Error) -> bool {
    let error = error.to_string();
    error.starts_with("lost connection") || error == "dev-daemon closed the connection"
}

fn list(caller: &Caller, daemon: &mut Option<Daemon>, workspace: Option<&str>) -> Result<String> {
    let groups: Vec<Value> = match workspace.map(str::trim).filter(|w| !w.is_empty()) {
        Some("*" | "all") => {
            let all = request(daemon, "dev/sessions/all", json!({}))?;
            all["workspaces"].as_array().cloned().unwrap_or_default()
        }
        Some(workspace) => vec![request(
            daemon,
            "dev/session/list",
            json!({ "root": workspace }),
        )?],
        None => vec![request(
            daemon,
            "dev/session/list",
            json!({ "root": caller.root }),
        )?],
    };
    let mut text = String::new();
    for group in &groups {
        let root = group["root"].as_str().unwrap_or_default();
        let mine = root == caller.root;
        match group["workspace"].as_str() {
            Some(name) => text.push_str(&format!("workspace {name} ({root}):\n")),
            None => text.push_str(&format!("workspace at {root}:\n")),
        }
        for session in group["sessions"].as_array().into_iter().flatten() {
            text.push_str(&line(
                session,
                mine && session["id"] == caller.session.as_str(),
            ));
            text.push('\n');
        }
    }
    Ok(text.trim_end().to_owned())
}

/// A session of `dev/session/list` as one line.
fn line(session: &Value, you: bool) -> String {
    let text = |key: &str| session[key].as_str().unwrap_or_default();
    let mut line = format!("- {}", text("name"));
    if you {
        line.push_str(" (you)");
    }
    let state = match text("state") {
        "waiting" => "waiting for the user",
        state => state,
    };
    line.push_str(&format!(
        ": {}, {state}",
        session["agent"].as_str().unwrap_or("no agent yet")
    ));
    match session["isolated"]["tree"].as_str() {
        Some(tree) => line.push_str(&format!(
            ", in its own worktree {tree} on branch {}",
            session["isolated"]["branch"].as_str().unwrap_or_default()
        )),
        None => {
            if let Some(cwd) = session["cwd"].as_str() {
                line.push_str(&format!(", in the shared tree {cwd}"));
            }
        }
    }
    if let Some(held) = session["held"].as_u64() {
        line.push_str(&format!(", {held} message(s) held for the user"));
    }
    if !text("activity").is_empty() {
        line.push_str(&format!("; doing: {}", text("activity")));
    } else if !text("last_prompt").is_empty() {
        line.push_str(&format!("; last prompt: {}", text("last_prompt")));
    }
    line
}

fn send(caller: &Caller, daemon: &mut Option<Daemon>, arguments: &Value) -> Result<String> {
    let to = arguments["to"]
        .as_str()
        .map(str::trim)
        .filter(|to| !to.is_empty())
        .ok_or_else(|| anyhow!("give to: the session to send the message to"))?;
    let message = arguments["message"]
        .as_str()
        .ok_or_else(|| anyhow!("give message: the text to send"))?;
    let mode = arguments["mode"].as_str();
    // A session name has no `/`: what precedes the last one names a workspace.
    let (root, session) = match to.rsplit_once('/') {
        Some((workspace, session)) if !workspace.is_empty() => (workspace, session),
        _ => (caller.root.as_str(), to),
    };
    let mut params = json!({
        "root": root,
        "session": session,
        "from_root": caller.root,
        "from": caller.session,
        "message": message,
    });
    // Absent, the daemon's default applies.
    if let Some(mode) = mode {
        params["mode"] = mode.into();
    }
    let told = request(daemon, "dev/session/tell", params)?;
    Ok(told["text"].as_str().unwrap_or("sent").to_owned())
}

/// The caller's workspace as `dev/workspaces` lists it.
fn mine(caller: &Caller, daemon: &mut Option<Daemon>) -> Result<Value> {
    let listed = request(daemon, "dev/workspaces", json!({}))?;
    let root = caller.root.as_str();
    listed["workspaces"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|workspace| {
            workspace["home"] == root
                || workspace["trees"]
                    .as_array()
                    .is_some_and(|trees| trees.iter().any(|tree| tree["path"] == root))
        })
        .cloned()
        .ok_or_else(|| anyhow!("{root} is not in a workspace dev lists"))
}

/// A tree of `dev/workspaces` as one line.
fn tree_line(tree: &Value) -> String {
    let text = |key: &str| tree[key].as_str().unwrap_or_default();
    let mut line = format!("- {}", text("path"));
    if tree["cwd"] == true {
        line.push_str(" (your working directory)");
    }
    match text("branch") {
        "" => line.push_str(": no branch checked out"),
        branch => line.push_str(&format!(": on branch {branch}")),
    }
    if !text("repo").is_empty() {
        line.push_str(&format!(" of {}", text("repo")));
    }
    for link in tree["stack"].as_array().into_iter().flatten() {
        let Some(number) = link["pr"].as_u64() else {
            continue;
        };
        let branch = link["branch"].as_str().unwrap_or_default();
        let state = match (link["state"].as_str(), link["draft"].as_bool()) {
            (Some("OPEN") | None, Some(true)) => "draft".to_owned(),
            (Some(state), _) => state.to_lowercase(),
            (None, _) => "open".to_owned(),
        };
        line.push_str(&format!("; PR #{number} ({state}) is of branch {branch}"));
    }
    if tree["dirty"] == true {
        line.push_str("; has uncommitted changes");
    }
    let count = |key: &str| tree[key].as_u64().unwrap_or(0);
    match (count("ahead"), count("behind")) {
        (0, 0) => {}
        (ahead, 0) => line.push_str(&format!("; {ahead} commit(s) not pushed")),
        (0, behind) => line.push_str(&format!("; {behind} commit(s) behind its remote branch")),
        (ahead, behind) => line.push_str(&format!(
            "; apart from its remote branch: {ahead} commit(s) here, {behind} there"
        )),
    }
    line
}

fn workspace(caller: &Caller, daemon: &mut Option<Daemon>) -> Result<String> {
    let workspace = mine(caller, daemon)?;
    let text = |key: &str| workspace[key].as_str().unwrap_or_default();
    let mut out = format!("workspace {} ({}):\n", text("name"), text("home"));
    let trees = workspace["trees"].as_array().map_or(&[][..], Vec::as_slice);
    if trees.is_empty() {
        out.push_str("no git tree yet\n");
    }
    for tree in trees {
        out.push_str(&tree_line(tree));
        out.push('\n');
    }
    Ok(out.trim_end().to_owned())
}

fn add_tree(caller: &Caller, daemon: &mut Option<Daemon>, arguments: &Value) -> Result<String> {
    let given = |key: &str| {
        arguments[key]
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    let branch = given("branch").ok_or_else(|| anyhow!("give branch: the branch to check out"))?;
    let workspace = mine(caller, daemon)?;
    let trees = workspace["trees"].as_array().map_or(&[][..], Vec::as_slice);
    let repo = match given("repo") {
        Some(repo) => repo.to_owned(),
        None => trees
            .iter()
            .filter(|tree| tree["cwd"] == true)
            .chain(trees)
            .find_map(|tree| tree["repo"].as_str())
            .ok_or_else(|| anyhow!("give repo: no tree of the workspace has a GitHub repository"))?
            .to_owned(),
    };
    let mut params = json!({ "workspace": workspace["home"], "repo": repo, "branch": branch });
    if let Some(base) = given("base") {
        params["base"] = base.into();
    }
    let added = request(daemon, "dev/workspace/addTree", params)?;
    let tree = added["tree"].as_str().unwrap_or_default();
    Ok(if added["attached"] == true {
        format!("the workspace already has {branch} checked out, in {tree}: work there")
    } else {
        format!("{branch} of {repo} is checked out in {tree}: work there, with absolute paths")
    })
}

fn restack(daemon: &mut Option<Daemon>, arguments: &Value) -> Result<String> {
    let tree = arguments["tree"]
        .as_str()
        .map(str::trim)
        .filter(|tree| !tree.is_empty())
        .ok_or_else(|| anyhow!("give tree: the path of the tree whose branch changed"))?;
    let done = request(daemon, "dev/stack/restack", json!({ "root": tree }))?;
    Ok(crate::stack::told(&done))
}

fn create_pr(daemon: &mut Option<Daemon>, arguments: &Value) -> Result<String> {
    let given = |key: &str| {
        arguments[key]
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    let tree = given("tree").ok_or_else(|| anyhow!("give tree: the path of the tree"))?;
    let title = given("title").ok_or_else(|| anyhow!("give title: the PR's title"))?;
    // The harness asked the user before this call: that is the confirmation.
    let params = json!({
        "root": tree,
        "title": title,
        "body": arguments["body"].as_str().unwrap_or_default(),
        "confirm": true,
    });
    let created = request(daemon, "dev/context/createPr", params)?;
    let url = created["url"].as_str().unwrap_or_default();
    Ok(match created["number"].as_u64() {
        Some(number) => format!("draft PR #{number} opened: {url}"),
        None => "the draft PR was opened".to_owned(),
    })
}

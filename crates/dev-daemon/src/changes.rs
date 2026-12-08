//! Change sets for the review tour: a chain of commits at `refs/dev/changes`, each
//! holding a snapshot of the work tree, so that a commit's diff to its parent is one
//! segment of work by the agent or by the user. The chain's first commit is its
//! starting point, not a segment. `refs/dev/toured` is the last segment reviewed.
//!
//! A segment's message is its title (`user edits` for the user's) followed by the
//! trailers `Dev-Author: agent|user` and, for the agent's, `Dev-Agent: <id>` and
//! `Dev-Turn: <n>`.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use anyhow::{Result, bail};
use serde_json::{Value, json};
use tokio::sync::OwnedMutexGuard;

use crate::snapshot::Repo;
use crate::state::Root;
use crate::wire::RpcError;

const CHAIN: &str = "changes";
const TOURED: &str = "toured";
const LISTED: &str = "200";
const LARGE: u64 = 2 << 20;
const TITLE: usize = 80;

/// Commits are made as this, whatever the user's git config says.
const IDENTITY: [(&str, &str); 4] = [
    ("GIT_AUTHOR_NAME", "dev"),
    ("GIT_AUTHOR_EMAIL", "dev@localhost"),
    ("GIT_COMMITTER_NAME", "dev"),
    ("GIT_COMMITTER_EMAIL", "dev@localhost"),
];

/// The agent turn running on a root, which the work tree's changes are attributed to.
#[derive(Clone)]
pub struct Running {
    pub agent: String,
    pub turn: u64,
    pub title: String,
}

/// A segment title from a send's note: the first line of its own prose, cut to
/// [`TITLE`] chars. Fenced blocks, blockquotes and `path:12-30` references are what
/// the editor adds around a selection; the first line is taken when there is nothing else.
pub fn title(note: Option<&str>) -> String {
    let note = note.unwrap_or_default();
    let line = prose(note)
        .or_else(|| note.lines().map(str::trim).find(|line| !line.is_empty()))
        .unwrap_or("sketch");
    let line: String = line
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if line.chars().count() <= TITLE {
        return line;
    }
    let mut cut: String = line.chars().take(TITLE - 1).collect();
    cut.push('…');
    cut
}

/// The first non-blank line of `note` outside fenced blocks, blockquotes and
/// reference lines.
fn prose(note: &str) -> Option<&str> {
    let mut fence: Option<(char, usize)> = None;
    for line in note.lines().map(str::trim) {
        let marker = line.chars().next().filter(|c| *c == '`' || *c == '~');
        let run = marker.map_or(0, |c| line.chars().take_while(|&x| x == c).count());
        match (fence, marker) {
            (Some((c, open)), Some(m)) if m == c && run >= open && run == line.len() => {
                fence = None;
            }
            (Some(_), _) => {}
            (None, Some(m)) if run >= 3 => fence = Some((m, run)),
            _ if line.is_empty() || line.starts_with('>') || is_reference(line) => {}
            _ => return Some(line),
        }
    }
    None
}

/// Whether `line` is a `path:line` or `path:first-last` reference.
fn is_reference(line: &str) -> bool {
    let Some((path, lines)) = line.rsplit_once(':') else {
        return false;
    };
    let mut bounds = lines.splitn(2, '-');
    !path.is_empty()
        && !path.contains(char::is_whitespace)
        && bounds.all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Serializes the snapshots and chain updates of a git dir, which roots may share.
async fn lock(repo: &Repo) -> OwnedMutexGuard<()> {
    static LOCKS: LazyLock<Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>> =
        LazyLock::new(Mutex::default);
    let lock = LOCKS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entry(repo.git_dir().to_path_buf())
        .or_default()
        .clone();
    lock.lock_owned().await
}

/// Records the user's edits since the chain's tip, up to `snapshot` when the turn
/// already took one, then attributes the work tree's changes to `running` until
/// [`turn_ended`].
pub async fn turn_started(root: &Root, repo: &Repo, running: Running, snapshot: Option<String>) {
    let _lock = lock(repo).await;
    let recorded = async {
        let tree = match snapshot {
            Some(tree) => tree,
            None => repo.snapshot().await?,
        };
        record(repo, &tree, None).await
    }
    .await;
    if let Err(error) = recorded {
        tracing::warn!("cannot record the user's changes: {error:#}");
    }
    root.state().running = Some(running);
}

/// Records the turn's changes and returns the snapshot it took.
pub async fn turn_ended(root: &Root, repo: &Repo) -> Option<String> {
    let _lock = lock(repo).await;
    let running = root.state().running.take();
    let tree = match repo.snapshot().await {
        Ok(tree) => tree,
        Err(error) => {
            tracing::warn!("cannot snapshot after turn: {error:#}");
            return None;
        }
    };
    if let Err(error) = record(repo, &tree, running.as_ref()).await {
        tracing::warn!("cannot record the turn's changes: {error:#}");
    }
    Some(tree)
}

/// `dev/saved`: during a turn, splits the user's write of `path` off the agent's work,
/// `before` being the file's content before that write.
pub async fn saved(
    root: &Root,
    repo: &Repo,
    path: &Path,
    before: Option<&str>,
) -> Result<(), RpcError> {
    let path: PathBuf = path.components().collect();
    let relative = path
        .strip_prefix(&root.path)
        .ok()
        .and_then(Path::to_str)
        .filter(|relative| !relative.is_empty())
        .ok_or_else(|| RpcError::invalid_params("path must be a file under the root"))?;
    let _lock = lock(repo).await;
    let running = root.state().running.clone();
    let Some(running) = running else {
        return Ok(());
    };
    let current = repo.snapshot().await?;
    let agent = with_content(repo, &current, relative, before).await?;
    record(repo, &agent, Some(&running)).await?;
    record(repo, &current, None).await?;
    Ok(())
}

/// `dev/changes`: the segments after the toured one, or the last ones with `all`.
/// While no turn runs, the user's edits since the tip are recorded first.
pub async fn list(root: &Root, repo: &Repo, all: bool) -> Result<Value, RpcError> {
    let _lock = lock(repo).await;
    let idle = root.state().running.is_none();
    if idle {
        record(repo, &repo.snapshot().await?, None).await?;
    }
    let chain = repo.dev_ref(CHAIN);
    let toured = repo.dev_ref(TOURED);
    if !resolves(repo, &chain).await {
        return Ok(json!({ "segments": [] }));
    }
    let range = if !all && resolves(repo, &toured).await {
        format!("{toured}..{chain}")
    } else {
        chain
    };
    let mut args = vec![
        "log",
        "--no-color",
        "--no-show-signature",
        "--no-renames",
        "--relative",
        "--min-parents=1",
        "-z",
        "--name-status",
        "--format=%x1e%H%x1f%ct%x1f%B",
    ];
    if all {
        args.extend(["-n", LISTED]);
    }
    args.extend(["--end-of-options", &range]);
    let log = repo.git(&args, &[]).await?;
    let mut segments: Vec<Value> = log.split('\x1e').filter_map(segment).collect();
    segments.reverse();
    Ok(json!({ "segments": segments }))
}

/// `dev/changeFile`: `path`'s content before and after segment `id`.
pub async fn file(repo: &Repo, id: &str, path: &str) -> Result<Value, RpcError> {
    if path.contains('\n') {
        return Err(RpcError::invalid_params("path must not contain a newline"));
    }
    let commit = commit(repo, id).await?;
    let sides = [format!("{commit}^:./{path}"), format!("{commit}:./{path}")];
    let checked = repo
        .git_stdin(
            &["cat-file", "--batch-check"],
            format!("{}\n{}\n", sides[0], sides[1]).as_bytes(),
        )
        .await?;
    let mut sizes = [None, None];
    for (size, line) in sizes.iter_mut().zip(checked.lines()) {
        if let [_, "blob", bytes] = line.split(' ').collect::<Vec<_>>()[..] {
            *size = bytes.parse::<u64>().ok();
        }
    }
    let skipped = |why| json!({ "before": null, "after": null, "skipped": why });
    if sizes.iter().flatten().any(|&size| size > LARGE) {
        return Ok(skipped("large"));
    }
    let mut contents = [None, None];
    for ((content, side), size) in contents.iter_mut().zip(&sides).zip(sizes) {
        if size.is_some() {
            let bytes = repo.git_bytes(&["cat-file", "blob", side]).await?;
            match String::from_utf8(bytes) {
                Ok(text) => *content = Some(text),
                Err(_) => return Ok(skipped("binary")),
            }
        }
    }
    let [before, after] = contents;
    Ok(json!({ "before": before, "after": after }))
}

/// `dev/toured`: marks segment `id` as the last one reviewed.
pub async fn tour(repo: &Repo, id: &str) -> Result<(), RpcError> {
    let commit = commit(repo, id).await?;
    let chain = repo.dev_ref(CHAIN);
    let _lock = lock(repo).await;
    if repo
        .git(&["merge-base", "--is-ancestor", &commit, &chain], &[])
        .await
        .is_err()
    {
        return Err(RpcError::new(format!("{id} is not a change of this root")));
    }
    repo.git(&["update-ref", &repo.dev_ref(TOURED), &commit], &[])
        .await?;
    Ok(())
}

async fn resolves(repo: &Repo, name: &str) -> bool {
    repo.git(&["rev-parse", "--verify", "-q", name], &[])
        .await
        .is_ok()
}

async fn commit(repo: &Repo, id: &str) -> Result<String, RpcError> {
    let commit = format!("{id}^{{commit}}");
    match repo
        .git(
            &["rev-parse", "--verify", "-q", "--end-of-options", &commit],
            &[],
        )
        .await
    {
        Ok(commit) => Ok(commit.trim().to_owned()),
        Err(_) => Err(RpcError::new(format!("no such change: {id}"))),
    }
}

/// Commits `tree` onto the chain as a segment by `agent`, or by the user when `None`,
/// unless it is the tip's tree. Without a chain, `tree` becomes its starting point.
async fn record(repo: &Repo, tree: &str, agent: Option<&Running>) -> Result<()> {
    let chain = repo.dev_ref(CHAIN);
    let tip = repo
        .git(
            &["for-each-ref", "--format=%(objectname) %(tree)", &chain],
            &[],
        )
        .await?;
    let tip: Vec<&str> = tip.split_whitespace().collect();
    let (parent, subject, trailers) = match (tip.as_slice(), agent) {
        ([], _) => (None, "starting point".to_owned(), String::new()),
        ([_, tip_tree], _) if tip_tree == &tree => return Ok(()),
        ([tip, _], Some(agent)) => (
            Some(*tip),
            agent.title.clone(),
            format!(
                "Dev-Author: agent\nDev-Agent: {}\nDev-Turn: {}",
                agent.agent, agent.turn
            ),
        ),
        ([tip, _], None) => (
            Some(*tip),
            "user edits".to_owned(),
            "Dev-Author: user".to_owned(),
        ),
        _ => bail!("unexpected {chain}: {tip:?}"),
    };
    let mut args = vec!["commit-tree", "--no-gpg-sign", tree, "-m", &subject];
    if let Some(parent) = parent {
        args.extend(["-p", parent, "-m", &trailers]);
    }
    let env = IDENTITY.map(|(key, value)| (key, OsStr::new(value)));
    let commit = repo.git(&args, &env).await?;
    let commit = commit.trim();
    repo.git(
        &["update-ref", &chain, commit, parent.unwrap_or_default()],
        &[],
    )
    .await?;
    if parent.is_none() {
        repo.git(&["update-ref", &repo.dev_ref(TOURED), commit], &[])
            .await?;
    }
    Ok(())
}

/// `tree` with the file at `path` (relative to the root) set to `content`, or
/// removed when `None`. Files the tree does not track are left alone.
async fn with_content(
    repo: &Repo,
    tree: &str,
    path: &str,
    content: Option<&str>,
) -> Result<String> {
    let entry = repo
        .git(&["ls-tree", "-z", "--full-name", tree, "--", path], &[])
        .await?;
    let Some((meta, full_path)) = entry.trim_end_matches('\0').split_once('\t') else {
        return Ok(tree.to_owned());
    };
    let [mode, "blob", _] = meta.split(' ').collect::<Vec<_>>()[..] else {
        return Ok(tree.to_owned());
    };
    let index = repo.temp_index();
    let env = [("GIT_INDEX_FILE", index.as_os_str())];
    let result = async {
        repo.git(&["read-tree", tree], &env).await?;
        match content {
            Some(content) => {
                let path = format!("--path={path}");
                let blob = repo
                    .git_stdin(&["hash-object", "-w", "--stdin", &path], content.as_bytes())
                    .await?;
                // `--cacheinfo` takes the path from the top of the work tree.
                let info = format!("{mode},{},{full_path}", blob.trim());
                repo.git(&["update-index", "--add", "--cacheinfo", &info], &env)
                    .await?;
            }
            None => {
                repo.git(&["update-index", "--force-remove", "--", path], &env)
                    .await?;
            }
        }
        Ok(repo.git(&["write-tree"], &env).await?.trim().to_owned())
    }
    .await;
    let _ = std::fs::remove_file(&index);
    result
}

/// One commit of the `git log` in [`list`], `None` when no file under the root changed.
fn segment(entry: &str) -> Option<Value> {
    let (header, files) = entry.split_once('\0')?;
    let mut fields = header.splitn(3, '\x1f');
    let (id, time, message) = (fields.next()?, fields.next()?, fields.next()?);
    let mut names = files.trim_start_matches('\n').split('\0');
    let mut files = Vec::new();
    while let (Some(status), Some(path)) = (names.next(), names.next()) {
        let status = match status {
            "A" | "D" => status,
            _ => "M",
        };
        files.push(json!({ "path": path, "status": status }));
    }
    if files.is_empty() {
        return None;
    }
    let trailer = |key: &str| {
        message
            .lines()
            .skip(1)
            .find_map(|line| line.strip_prefix(key)?.strip_prefix(": "))
    };
    let mut segment = json!({
        "id": id,
        "author": trailer("Dev-Author")?,
        "time": time.parse::<u64>().ok()?,
        "files": files,
    });
    if segment["author"] == "agent" {
        segment["agent"] = trailer("Dev-Agent")?.into();
        segment["turn"] = trailer("Dev-Turn")?.parse::<u64>().ok()?.into();
        segment["title"] = message.lines().next()?.into();
    }
    Some(segment)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_skip_what_the_editor_adds() {
        assert_eq!(title(Some("\n  fix it  \nmore")), "fix it");
        assert_eq!(title(None), "sketch");
        let hunk = "```diff\n--- a/x\n+++ b/x\n-old\n```\n\nwhy is this here?";
        assert_eq!(title(Some(hunk)), "why is this here?");
        let selection = "about this:\n\nsrc/q.lua:1-2\n````lua\n```x```\n````\n";
        assert_eq!(title(Some(selection)), "about this:");
        let after = "src/q.lua:1-2\n````lua\ns = [[\n```x```\n````\n\nexplain";
        assert_eq!(title(Some(after)), "explain");
        assert_eq!(
            title(Some("> quoted\n>\n> text\nsrc/a.rs:3\nreply")),
            "reply"
        );
        assert_eq!(title(Some("```diff\n-a\n```")), "```diff");
        assert_eq!(title(Some("> only a quote")), "> only a quote");
        assert_eq!(
            title(Some("see main.rs:12 for it")),
            "see main.rs:12 for it"
        );
    }
}

//! The pieces of `changes.rs` the PR review shares with the review of change sets:
//! copies of its private `net`, `total`, `sizes`, `edit_tree`, `approve_files`,
//! `relative` and `changed_lines`, until it exposes them.

use std::collections::HashMap;
use std::path::{Component, Path};

use anyhow::{Result, bail};
use serde::Deserialize;

use crate::snapshot::Repo;
use crate::wire::RpcError;

/// Files above this size are not shown.
pub const LARGE: u64 = 2 << 20;

/// Commits are made as this, whatever the user's git config says.
pub const IDENTITY: [(&str, &str); 4] = [
    ("GIT_AUTHOR_NAME", "dev"),
    ("GIT_AUTHOR_EMAIL", "dev@localhost"),
    ("GIT_COMMITTER_NAME", "dev"),
    ("GIT_COMMITTER_EMAIL", "dev@localhost"),
];

/// A file that differs under the root between two trees.
pub struct Change {
    /// Relative to the root.
    pub path: String,
    pub status: &'static str,
    /// The hunks of its diff, one at least.
    pub hunks: u64,
    pub binary: bool,
    /// Its blob on each side, if any.
    pub blobs: [Option<String>; 2],
    /// Its mode in the second tree.
    pub mode: String,
}

/// The files that differ under the root from tree `from` to tree `to`.
pub async fn net(repo: &Repo, from: &str, to: &str) -> Result<Vec<Change>> {
    let out = repo
        .git_bytes(&[
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--submodule=short",
            "--no-renames",
            "--relative",
            "--raw",
            "--no-abbrev",
            "--patch",
            "-U0",
            "-z",
            from,
            to,
        ])
        .await?;
    let mut changes = Vec::new();
    let mut typechanges = Vec::new();
    let mut rest = &out[..];
    while let Some(entry) = rest.strip_prefix(b":") {
        let mut fields = entry.splitn(3, |&b| b == 0);
        let (Some(meta), Some(path), Some(after)) = (fields.next(), fields.next(), fields.next())
        else {
            bail!("unexpected git diff output");
        };
        let meta = String::from_utf8_lossy(meta);
        let [_, mode, old, new, status] = meta.split(' ').collect::<Vec<_>>()[..] else {
            bail!("unexpected git diff entry: {meta}");
        };
        let blob = |id: &str| (!id.bytes().all(|b| b == b'0')).then(|| id.to_owned());
        typechanges.push(status.starts_with('T'));
        changes.push(Change {
            path: String::from_utf8_lossy(path).into_owned(),
            status: match status {
                "A" => "A",
                "D" => "D",
                _ => "M",
            },
            hunks: 0,
            binary: false,
            blobs: [blob(old), blob(new)],
            mode: mode.to_owned(),
        });
        rest = after;
    }
    let patch = rest.strip_prefix(b"\0").unwrap_or(rest);
    let mut sections = Vec::new();
    for line in patch.split(|&b| b == b'\n') {
        if line.starts_with(b"diff --git ") {
            sections.push((0, false));
        } else if let Some((hunks, binary)) = sections.last_mut() {
            *hunks += u64::from(line.starts_with(b"@@ "));
            *binary |= line.starts_with(b"Binary files ");
        }
    }
    let mut sections = sections.into_iter();
    for (change, typechange) in changes.iter_mut().zip(typechanges) {
        for (hunks, binary) in sections.by_ref().take(if typechange { 2 } else { 1 }) {
            change.hunks += hunks;
            change.binary |= binary;
        }
        change.hunks = change.hunks.max(1);
    }
    Ok(changes)
}

pub fn total(changes: &[Change]) -> u64 {
    changes.iter().map(|change| change.hunks).sum()
}

/// The sizes of the blobs `ids`.
pub async fn sizes<'a>(repo: &Repo, ids: &[&'a str]) -> Result<HashMap<&'a str, u64>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let input: String = ids.iter().map(|id| format!("{id}\n")).collect();
    let checked = repo
        .git_stdin(&["cat-file", "--batch-check"], input.as_bytes())
        .await?;
    Ok(ids
        .iter()
        .zip(checked.lines())
        .filter_map(|(id, line)| Some((*id, line.rsplit(' ').next()?.parse().ok()?)))
        .collect())
}

/// A file of a tree to set to a blob, `(mode, id)`, or to remove.
pub struct Edit {
    /// From the top of the work tree.
    pub path: String,
    pub blob: Option<(String, String)>,
}

/// `tree` with `edits` made, through a private index.
pub async fn edit_tree(repo: &Repo, tree: &str, edits: &[Edit]) -> Result<String> {
    if edits.is_empty() {
        return Ok(tree.to_owned());
    }
    let none = "0".repeat(tree.len());
    let mut info = Vec::new();
    for edit in edits {
        let (mode, id) = match &edit.blob {
            Some((mode, id)) => (mode.as_str(), id.as_str()),
            None => ("0", none.as_str()),
        };
        info.extend_from_slice(format!("{mode} {id}\t{}\0", edit.path).as_bytes());
    }
    let index = repo.temp_index();
    let env = [("GIT_INDEX_FILE", index.as_os_str())];
    let result = async {
        repo.git(&["read-tree", tree], &env).await?;
        repo.git_stdin_bytes(&["update-index", "-z", "--index-info"], &info, &env)
            .await?;
        Ok(repo.git(&["write-tree"], &env).await?.trim().to_owned())
    }
    .await;
    let _ = std::fs::remove_file(&index);
    result
}

/// `path` if it names a path under the root: relative, without `.`, `..` or newlines.
pub fn relative(path: &str) -> Result<&str, RpcError> {
    let plain = !path.is_empty()
        && !path.contains('\n')
        && Path::new(path)
            .components()
            .all(|c| matches!(c, Component::Normal(_)));
    if plain {
        Ok(path)
    } else {
        Err(RpcError::invalid_params(
            "path must be relative to the root",
        ))
    }
}

/// The ranges `(start, count)` of the lines of `after` that differ from the blob
/// `ids[0]`: all of them when there is none.
pub async fn changed_lines(
    repo: &Repo,
    ids: &[Option<String>; 2],
    after: &str,
) -> Result<Vec<(u64, u64)>> {
    let [Some(before), Some(id)] = ids else {
        let count = after.lines().count() as u64;
        return Ok(if count > 0 {
            vec![(1, count)]
        } else {
            Vec::new()
        });
    };
    let diff = repo
        .git(
            &[
                "diff",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "--text",
                "-U0",
                before,
                id,
            ],
            &[],
        )
        .await?;
    let mut changed = Vec::new();
    for header in diff.lines().filter_map(|line| line.strip_prefix("@@ ")) {
        let Some(added) = header.split(' ').find_map(|part| part.strip_prefix('+')) else {
            continue;
        };
        let (start, count) = added.split_once(',').unwrap_or((added, "1"));
        if let (Ok(start), Ok(count)) = (start.parse::<u64>(), count.parse::<u64>())
            && count > 0
        {
            changed.push((start, count));
        }
    }
    Ok(changed)
}

/// A file's approved content; `None` removes it.
#[derive(Deserialize)]
pub struct Approved {
    path: String,
    content: Option<String>,
}

impl Approved {
    pub fn path(&self) -> &str {
        &self.path
    }
}

/// `tree` with `files` set to their content, hashed as the work tree's files at
/// their path are. A file keeps its mode in the work tree, else in `tree`.
pub async fn approve_files(
    repo: &Repo,
    tree: &str,
    snapshot: &str,
    files: &[Approved],
) -> Result<String, RpcError> {
    if files.is_empty() {
        return Ok(tree.to_owned());
    }
    let mut modes = HashMap::new();
    for source in [tree, snapshot] {
        let mut args = vec!["ls-tree", "-z", "--full-name", source, "--"];
        args.extend(files.iter().map(|file| file.path.as_str()));
        let listed = repo.git(&args, &[]).await?;
        for entry in listed.split_terminator('\0') {
            if let Some((meta, path)) = entry.split_once('\t') {
                modes.insert(
                    path.to_owned(),
                    meta.split(' ').next().unwrap_or_default().to_owned(),
                );
            }
        }
    }
    let mut edits = Vec::new();
    for file in files {
        let path = format!("{}{}", repo.prefix(), file.path);
        let mode = modes.get(&path).map_or("100644", String::as_str);
        if !matches!(mode, "100644" | "100755" | "120000") {
            return Err(RpcError::invalid_params(format!(
                "{} is not a file",
                file.path
            )));
        }
        let blob = match &file.content {
            Some(content) => {
                let at = format!("--path={}", file.path);
                let id = repo
                    .git_stdin(&["hash-object", "-w", "--stdin", &at], content.as_bytes())
                    .await?;
                Some((mode.to_owned(), id.trim().to_owned()))
            }
            None => None,
        };
        edits.push(Edit { path, blob });
    }
    Ok(edit_tree(repo, tree, &edits).await?)
}

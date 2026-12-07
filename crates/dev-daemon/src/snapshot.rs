use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

const BASELINE_REF: &str = "refs/dev/baseline";

/// Keeps the user's hooks out of the daemon's git runs (`post-index-change` on the
/// private index, `reference-transaction` on `refs/dev/*`).
const NO_HOOKS: [&str; 2] = ["-c", "core.hooksPath=/dev/null"];

/// A git work tree containing a workspace root.
pub struct Repo {
    root: PathBuf,
    git_dir: PathBuf,
    /// Where this work tree's `refs/dev/*` refs go: linked worktrees share their
    /// main one's refs, so each gets its own namespace under `refs/dev/worktrees/`.
    refs: String,
}

impl Repo {
    /// Fails if `root` is not inside a git work tree.
    pub async fn open(root: &Path) -> Result<Self> {
        let out = git(
            root,
            &[
                "rev-parse",
                "--is-inside-work-tree",
                "--absolute-git-dir",
                "--path-format=absolute",
                "--git-common-dir",
            ],
            &[],
        )
        .await
        .with_context(|| format!("{} is not inside a git work tree", root.display()))?;
        let mut lines = out.lines();
        if lines.next() != Some("true") {
            bail!("{} is not inside a git work tree", root.display());
        }
        let git_dir: PathBuf = lines.next().context("git did not report a git dir")?.into();
        let common_dir = Path::new(lines.next().context("git did not report a common dir")?);
        let refs = match git_dir.file_name() {
            Some(name) if git_dir != common_dir => {
                format!("refs/dev/worktrees/{}", name.to_string_lossy())
            }
            _ => "refs/dev".to_owned(),
        };
        Ok(Self {
            root: root.to_path_buf(),
            git_dir,
            refs,
        })
    }

    pub fn git_dir(&self) -> &Path {
        &self.git_dir
    }

    /// The full name of this work tree's ref `refs/dev/<name>`.
    pub fn dev_ref(&self, name: &str) -> String {
        format!("{}/{name}", self.refs)
    }

    /// Runs git in the root.
    pub async fn git(&self, args: &[&str], env: &[(&str, &OsStr)]) -> Result<String> {
        git(&self.root, args, env).await
    }

    pub async fn git_bytes(&self, args: &[&str]) -> Result<Vec<u8>> {
        output(&self.root, args, &[]).await
    }

    pub async fn git_stdin(&self, args: &[&str], input: &[u8]) -> Result<String> {
        git_stdin(&self.root, args, input).await
    }

    /// A path for a private index, unique to this call; the caller removes it.
    pub fn temp_index(&self) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        self.git_dir.join(format!(
            "dev-snapshot-{}-{}.index",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ))
    }

    /// HEAD's tree, or the empty tree when there are no commits yet.
    pub async fn head_tree(&self) -> Result<String> {
        match self
            .git(&["rev-parse", "--verify", "-q", "HEAD^{tree}"], &[])
            .await
        {
            Ok(tree) => Ok(tree.trim().to_owned()),
            Err(_) => {
                let tree = self
                    .git_stdin(&["hash-object", "-t", "tree", "-w", "--stdin"], b"")
                    .await?;
                Ok(tree.trim().to_owned())
            }
        }
    }

    /// Writes the whole working tree (respecting ignores) as a tree object,
    /// through a temporary index so the user's index is untouched.
    pub async fn snapshot(&self) -> Result<String> {
        let index = self.temp_index();
        let env = [("GIT_INDEX_FILE", index.as_os_str())];
        let result = async {
            if self
                .git(&["rev-parse", "--verify", "-q", "HEAD"], &[])
                .await
                .is_ok()
            {
                self.git(&["read-tree", "HEAD"], &env).await?;
            }
            self.git(&["add", "-A"], &env).await?;
            Ok(self.git(&["write-tree"], &env).await?.trim().to_owned())
        }
        .await;
        let _ = std::fs::remove_file(&index);
        result
    }

    pub async fn diff(&self, from: &str, to: &str) -> Result<String> {
        self.git(
            &[
                "diff",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                from,
                to,
            ],
            &[],
        )
        .await
    }

    pub async fn diff_stat(&self, from: &str, to: &str) -> Result<String> {
        self.git(
            &[
                "diff",
                "--no-color",
                "--stat=80",
                "--stat-count=20",
                from,
                to,
            ],
            &[],
        )
        .await
    }

    /// Points `refs/dev/baseline` at `tree` so gc keeps it.
    pub async fn keep(&self, tree: &str) -> Result<()> {
        self.git(&["update-ref", BASELINE_REF, tree], &[])
            .await
            .map(drop)
    }
}

async fn git(cwd: &Path, args: &[&str], env: &[(&str, &OsStr)]) -> Result<String> {
    let out = output(cwd, args, env).await?;
    Ok(String::from_utf8_lossy(&out).into_owned())
}

async fn output(cwd: &Path, args: &[&str], env: &[(&str, &OsStr)]) -> Result<Vec<u8>> {
    let mut command = Command::new("git");
    command
        .current_dir(cwd)
        .args(NO_HOOKS)
        .args(args)
        .stdin(Stdio::null());
    for (key, value) in env {
        command.env(key, value);
    }
    finish(args, command.output().await?)
}

async fn git_stdin(cwd: &Path, args: &[&str], input: &[u8]) -> Result<String> {
    let mut child = Command::new("git")
        .current_dir(cwd)
        .args(NO_HOOKS)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().context("git stdin")?;
    stdin.write_all(input).await?;
    drop(stdin);
    let out = finish(args, child.wait_with_output().await?)?;
    Ok(String::from_utf8_lossy(&out).into_owned())
}

fn finish(args: &[&str], output: std::process::Output) -> Result<Vec<u8>> {
    if !output.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output.stdout)
}

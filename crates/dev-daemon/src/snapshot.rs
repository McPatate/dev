use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

const BASELINE_REF: &str = "refs/dev/baseline";

/// A git work tree containing a workspace root.
pub struct Repo {
    root: PathBuf,
    git_dir: PathBuf,
}

impl Repo {
    /// Fails if `root` is not inside a git work tree.
    pub async fn open(root: &Path) -> Result<Self> {
        let out = git(
            root,
            &["rev-parse", "--is-inside-work-tree", "--absolute-git-dir"],
            &[],
        )
        .await
        .with_context(|| format!("{} is not inside a git work tree", root.display()))?;
        let mut lines = out.lines();
        if lines.next() != Some("true") {
            bail!("{} is not inside a git work tree", root.display());
        }
        let git_dir = lines.next().context("git did not report a git dir")?.into();
        Ok(Self {
            root: root.to_path_buf(),
            git_dir,
        })
    }

    async fn git(&self, args: &[&str], env: &[(&str, &Path)]) -> Result<String> {
        git(&self.root, args, env).await
    }

    /// HEAD's tree, or the empty tree when there are no commits yet.
    pub async fn head_tree(&self) -> Result<String> {
        match self
            .git(&["rev-parse", "--verify", "-q", "HEAD^{tree}"], &[])
            .await
        {
            Ok(tree) => Ok(tree.trim().to_owned()),
            Err(_) => {
                let tree = git_stdin(
                    &self.root,
                    &["hash-object", "-t", "tree", "-w", "--stdin"],
                    b"",
                )
                .await?;
                Ok(tree.trim().to_owned())
            }
        }
    }

    /// Writes the whole working tree (respecting ignores) as a tree object,
    /// through a temporary index so the user's index is untouched.
    pub async fn snapshot(&self) -> Result<String> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let index = self.git_dir.join(format!(
            "dev-snapshot-{}-{}.index",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let env = [("GIT_INDEX_FILE", index.as_path())];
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

async fn git(cwd: &Path, args: &[&str], env: &[(&str, &Path)]) -> Result<String> {
    let mut command = Command::new("git");
    command.current_dir(cwd).args(args).stdin(Stdio::null());
    for (key, value) in env {
        command.env(key, value);
    }
    finish(args, command.output().await?)
}

async fn git_stdin(cwd: &Path, args: &[&str], input: &[u8]) -> Result<String> {
    let mut child = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().context("git stdin")?;
    stdin.write_all(input).await?;
    drop(stdin);
    finish(args, child.wait_with_output().await?)
}

fn finish(args: &[&str], output: std::process::Output) -> Result<String> {
    if !output.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

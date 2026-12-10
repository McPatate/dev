use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

const BASELINE_REF: &str = "refs/dev/baseline";

/// Nobody sees a terminal prompt of the daemon's git (credentials for a fetch,
/// a partial clone's lazy fetch included): it would hang the request.
const NO_PROMPT: (&str, &str) = ("GIT_TERMINAL_PROMPT", "0");

/// Nor a window asking the passphrase of an ssh key, on a desktop nobody may
/// be at: a key that is not unlocked fails the fetch.
const NO_ASKPASS: (&str, &str) = ("SSH_ASKPASS_REQUIRE", "never");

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
    /// The root's path from the top of the work tree, with a trailing `/` unless empty.
    prefix: String,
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
                "--show-prefix",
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
        let prefix = lines.next().unwrap_or_default().to_owned();
        Ok(Self {
            root: root.to_path_buf(),
            git_dir,
            refs,
            prefix,
        })
    }

    /// Runs git in `dir` (a bare repository, or any directory of one) without
    /// a work tree's details: for commands that need neither a work tree nor
    /// this work tree's `refs/dev/*`.
    pub fn at(dir: &Path) -> Self {
        Self {
            root: dir.to_path_buf(),
            git_dir: dir.to_path_buf(),
            refs: "refs/dev".to_owned(),
            prefix: String::new(),
        }
    }

    /// The directory git runs in.
    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn git_dir(&self) -> &Path {
        &self.git_dir
    }

    pub fn prefix(&self) -> &str {
        &self.prefix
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
        let out = git_stdin(&self.root, args, input, &[]).await?;
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    pub async fn git_stdin_bytes(
        &self,
        args: &[&str],
        input: &[u8],
        env: &[(&str, &OsStr)],
    ) -> Result<Vec<u8>> {
        git_stdin(&self.root, args, input, env).await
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

    /// Writes the whole working tree (respecting ignores) as HEAD's tree plus the
    /// work tree's changes, leaving the user's index untouched. It works on a copy
    /// of a private index kept at `<git dir>/dev/index`, whose stat cache spares
    /// `add -A` from hashing unchanged files, and replaces that index with the
    /// copy once done. A kept index git cannot use is dropped and rebuilt.
    pub async fn snapshot(&self) -> Result<String> {
        let dir = self.git_dir.join("dev");
        let kept = dir.join("index");
        let index = self.temp_index();
        let reused = std::fs::copy(&kept, &index).is_ok();
        let mut result = self.write_snapshot(&index).await;
        if result.is_err() && reused {
            let _ = std::fs::remove_file(&index);
            result = self.write_snapshot(&index).await;
        }
        let kept_now = result.is_ok()
            && std::fs::create_dir_all(&dir).is_ok()
            && std::fs::rename(&index, &kept).is_ok();
        if !kept_now {
            let _ = std::fs::remove_file(&index);
        }
        result
    }

    /// Resets `index` to HEAD (keeping the stat data of the entries HEAD has),
    /// adds the work tree and writes the tree. `--reset`, as `-m` would refuse
    /// an entry whose file changed since, dropping the whole stat cache.
    async fn write_snapshot(&self, index: &Path) -> Result<String> {
        let env = [("GIT_INDEX_FILE", index.as_os_str())];
        if let Err(error) = self.git(&["read-tree", "--reset", "HEAD"], &env).await {
            if self
                .git(&["rev-parse", "--verify", "-q", "HEAD"], &[])
                .await
                .is_ok()
            {
                return Err(error);
            }
            self.git(&["read-tree", "--empty"], &env).await?;
        }
        self.git(&["add", "-A"], &env).await?;
        Ok(self.git(&["write-tree"], &env).await?.trim().to_owned())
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

/// The git to run: on macOS `/usr/bin/git` is a shim that looks up the
/// developer tools on each run, doubling the cost of a spawn, so the binary it
/// runs is found once from `git --exec-path`. Elsewhere, or failing that, `git`.
fn program() -> &'static Path {
    static PROGRAM: OnceLock<PathBuf> = OnceLock::new();
    PROGRAM.get_or_init(|| {
        let real = std::process::Command::new("git")
            .arg("--exec-path")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|output| cfg!(target_os = "macos") && output.status.success())
            .map(|output| Path::new(String::from_utf8_lossy(&output.stdout).trim()).join("git"))
            .filter(|git| git.is_file());
        real.unwrap_or_else(|| "git".into())
    })
}

/// A git command in `cwd`, with the daemon's settings: no hooks, no prompt.
pub fn command(cwd: &Path) -> Command {
    let mut command = Command::new(program());
    command
        .current_dir(cwd)
        .args(NO_HOOKS)
        .env(NO_PROMPT.0, NO_PROMPT.1)
        .env(NO_ASKPASS.0, NO_ASKPASS.1);
    command
}

async fn git(cwd: &Path, args: &[&str], env: &[(&str, &OsStr)]) -> Result<String> {
    let out = output(cwd, args, env).await?;
    Ok(String::from_utf8_lossy(&out).into_owned())
}

async fn output(cwd: &Path, args: &[&str], env: &[(&str, &OsStr)]) -> Result<Vec<u8>> {
    let mut command = command(cwd);
    command.args(args).stdin(Stdio::null());
    for (key, value) in env {
        command.env(key, value);
    }
    finish(args, command.output().await?)
}

async fn git_stdin(
    cwd: &Path,
    args: &[&str],
    input: &[u8],
    env: &[(&str, &OsStr)],
) -> Result<Vec<u8>> {
    let mut command = command(cwd);
    command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in env {
        command.env(key, value);
    }
    let mut child = command.spawn()?;
    let mut stdin = child.stdin.take().context("git stdin")?;
    let (written, out) = tokio::join!(
        async {
            let written = stdin.write_all(input).await;
            drop(stdin);
            written
        },
        child.wait_with_output()
    );
    let out = finish(args, out?)?;
    written?;
    Ok(out)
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

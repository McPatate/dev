//! PR contexts and the PR review, against local bare repositories playing GitHub
//! (`gh/acme/widget.git` the base, `gh/alice/widget.git` a fork) and a fake `gh`
//! answering from canned JSON and recording what it was asked.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    let dir = std::env::temp_dir().join(format!("dev-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

/// Git with the fixture's own global config, none of the user's.
fn git_command(home: &Path, dir: &Path, args: &[&str]) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", home.join("gitconfig"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(args)
        .stdin(Stdio::null());
    command
}

fn build_fake_agent() -> PathBuf {
    let output = Command::new(env!("CARGO"))
        .args([
            "build",
            "--example",
            "fake_agent",
            "--message-format=json",
            "--manifest-path",
        ])
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"))
        .stderr(Stdio::inherit())
        .output()
        .unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find_map(|m| {
            m["executable"]
                .as_str()
                .filter(|e| e.ends_with("fake_agent"))
                .map(PathBuf::from)
        })
        .expect("cargo did not report the fake_agent executable")
}

fn fake_agent() -> &'static Path {
    static AGENT: OnceLock<PathBuf> = OnceLock::new();
    AGENT.get_or_init(build_fake_agent)
}

struct Client {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    next_id: u64,
}

impl Client {
    fn connect(socket: &Path) -> Self {
        let deadline = Instant::now() + Duration::from_secs(10);
        let stream = loop {
            match UnixStream::connect(socket) {
                Ok(stream) => break stream,
                Err(e) if Instant::now() > deadline => panic!("daemon did not start: {e}"),
                Err(_) => std::thread::sleep(Duration::from_millis(50)),
            }
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        Self {
            reader: BufReader::new(stream.try_clone().unwrap()),
            writer: stream,
            next_id: 0,
        }
    }

    fn send(&mut self, method: &str, params: Value) -> u64 {
        self.next_id += 1;
        let body =
            json!({ "jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params })
                .to_string();
        write!(self.writer, "Content-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        self.writer.flush().unwrap();
        self.next_id
    }

    fn read(&mut self) -> Value {
        let mut length = 0;
        loop {
            let mut line = String::new();
            assert!(
                self.reader.read_line(&mut line).unwrap() > 0,
                "daemon closed the connection"
            );
            let line = line.trim_end();
            if line.is_empty() {
                break;
            }
            if let Some(value) = line.strip_prefix("Content-Length: ") {
                length = value.parse().unwrap();
            }
        }
        let mut body = vec![0; length];
        self.reader.read_exact(&mut body).unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    /// Calls `method` and returns its whole response, an error one too.
    fn call_raw(&mut self, method: &str, params: Value) -> Value {
        let id = self.send(method, params);
        loop {
            let message = self.read();
            if message["id"] == id {
                return message;
            }
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        let response = self.call_raw(method, params);
        assert!(
            response.get("error").is_none(),
            "{method} failed: {response}"
        );
        response["result"].clone()
    }

    fn error(&mut self, method: &str, params: Value) -> String {
        let response = self.call_raw(method, params);
        response["error"]["message"]
            .as_str()
            .unwrap_or_else(|| panic!("{method} did not fail: {response}"))
            .to_owned()
    }

    /// Runs a `dev/send` turn, allowing the permission the fake agent asks for.
    fn turn(&mut self, root: &str, note: &str) {
        let send = self.send(
            "dev/send",
            json!({ "root": root, "raw": true, "note": note }),
        );
        loop {
            let message = self.read();
            if message["id"] == send {
                assert!(message.get("error").is_none(), "{message}");
                return;
            }
            if message["method"] == "dev/permission" {
                let permission = &message["params"];
                let option = permission["options"][0]["id"].clone();
                self.send(
                    "dev/permissionReply",
                    json!({ "root": root, "id": permission["id"], "option_id": option }),
                );
            }
        }
    }
}

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A fixture: GitHub as bare repositories, the user's clone of the base, a fake
/// `gh` and a daemon.
struct Hub {
    dir: PathBuf,
    base: PathBuf,
    fork: PathBuf,
    clone: PathBuf,
    /// The fake `gh`'s answers, and its `argv` record.
    answers: PathBuf,
    socket: PathBuf,
    daemon: Option<Daemon>,
}

/// Lines of `lib.txt` on the base branch.
const LIB: &str = "l1\nl2\nl3\nl4\nl5\n";

impl Hub {
    fn new(tag: &str) -> Self {
        let dir = temp_dir(tag);
        std::fs::write(
            dir.join("gitconfig"),
            "[user]\n\tname = test\n\temail = test@example.com\n[init]\n\tdefaultBranch = main\n\
             [commit]\n\tgpgsign = false\n[protocol \"file\"]\n\tallow = always\n\
             [advice]\n\tdetachedHead = false\n",
        )
        .unwrap();
        let base = dir.join("gh/acme/widget.git");
        let fork = dir.join("gh/alice/widget.git");
        let seed = dir.join("seed");
        let clone = dir.join("clone");
        let answers = dir.join("answers");
        let bin = dir.join("bin");
        for made in [&base, &seed, &answers, &bin] {
            std::fs::create_dir_all(made).unwrap();
        }
        let hub = Self {
            base,
            fork,
            clone,
            answers,
            socket: dir.join("d.sock"),
            daemon: None,
            dir,
        };
        hub.git(&hub.base, &["init", "-q", "--bare"]);
        hub.git(&seed, &["init", "-q"]);
        std::fs::write(seed.join("README"), "hello\n").unwrap();
        std::fs::write(seed.join("lib.txt"), LIB).unwrap();
        hub.commit(&seed, "Root", "init");
        let base_url = hub.base.to_str().unwrap();
        hub.git(&seed, &["push", "-q", base_url, "main"]);
        hub.git(
            &hub.dir,
            &[
                "clone",
                "-q",
                "--bare",
                base_url,
                hub.fork.to_str().unwrap(),
            ],
        );

        // #1, same repository: `feature`, by Ada then Bob.
        hub.git(&seed, &["checkout", "-q", "-b", "feature"]);
        std::fs::write(seed.join("lib.txt"), LIB.replace("l2", "L2 feature")).unwrap();
        std::fs::write(seed.join("feature.txt"), "f1\n").unwrap();
        hub.commit(&seed, "Ada", "add feature");
        std::fs::write(seed.join("feature.txt"), "f1\nf2\n").unwrap();
        hub.commit(&seed, "Bob", "more feature");
        hub.git(
            &seed,
            &[
                "push",
                "-q",
                base_url,
                "feature",
                "feature:refs/pull/1/head",
            ],
        );

        // #2, from alice's fork, which maintainers can push to: `patch`.
        let fork_url = hub.fork.to_str().unwrap();
        hub.git(&seed, &["checkout", "-q", "-b", "patch", "main"]);
        std::fs::write(seed.join("README"), "hello, patched\n").unwrap();
        hub.commit(&seed, "Alice", "patch it");
        hub.git(&seed, &["push", "-q", fork_url, "patch"]);
        hub.git(&seed, &["push", "-q", base_url, "patch:refs/pull/2/head"]);

        // #3, from alice's fork's `main`, which maintainers cannot push to.
        hub.git(&seed, &["checkout", "-q", "-b", "fork-main", "main"]);
        std::fs::write(seed.join("fork.txt"), "from the fork\n").unwrap();
        hub.commit(&seed, "Alice", "fork change");
        hub.git(&seed, &["push", "-q", fork_url, "fork-main:main"]);
        hub.git(
            &seed,
            &["push", "-q", base_url, "fork-main:refs/pull/3/head"],
        );

        hub.git(&hub.dir, &["clone", "-q", base_url, "clone"]);

        let view = |head: &str, owner: &str, cross: bool, modify: bool| {
            json!({
                "headRefName": head,
                "headRepository": { "id": "R_1", "name": "widget" },
                "headRepositoryOwner": { "id": "U_1", "login": owner },
                "isCrossRepository": cross,
                "maintainerCanModify": modify,
                "baseRefName": "main",
                "headRefOid": "0000000000000000000000000000000000000000",
            })
        };
        hub.answer("view-1", &view("feature", "acme", false, false));
        hub.answer("view-2", &view("patch", "alice", true, true));
        hub.answer("view-3", &view("main", "alice", true, false));
        hub.answer("view-4", &view("topic", "acme", false, false));

        // Each answer is `<key>.json`; `fail-<key>` makes that call fail with its text.
        let gh = format!(
            "#!/bin/sh\nd='{}'\nprintf '%s\\n' \"$*\" >> \"$d/argv\"\n\
             case \"$*\" in *'--input -'*) {{ cat; echo; }} >> \"$d/stdin\" ;; esac\n\
             if [ -f \"$d/fail\" ]; then cat \"$d/fail\" >&2; exit \"$(cat \"$d/fail-code\")\"; fi\n\
             case \"$*\" in\n\
             *'--author @me'*) k=mine ;;\n\
             *'review-requested:@me'*) k=review ;;\n\
             'pr view --json number') k=current ;;\n\
             'pr view '*) k=\"view-$3\" ;;\n\
             *'-f threads=t1'*) k=threads-2 ;;\n\
             *reviewThreads*) k=threads ;;\n\
             *'node(id:'*) k=comments-2 ;;\n\
             *'ReviewThread(input'*) k=resolve ;;\n\
             'api graphql --input -') k=replies ;;\n\
             'api --method POST '*'/events --input -') k=submitted ;;\n\
             'api --method POST '*) k=draft ;;\n\
             'api --method DELETE '*) k=deleted ;;\n\
             'api graphql '*) k=graphql ;;\n\
             *) echo \"unexpected gh $*\" >&2; exit 1 ;;\n\
             esac\n\
             if [ -f \"$d/fail-$k\" ]; then cat \"$d/fail-$k\" >&2; exit 1; fi\n\
             cat \"$d/$k.json\"\n",
            hub.answers.display()
        );
        let script = bin.join("gh");
        std::fs::write(&script, gh).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        let mut hub = hub;
        hub.start(&path);
        hub
    }

    fn start(&mut self, path: &str) {
        let child = Command::new(env!("CARGO_BIN_EXE_dev-daemon"))
            .env("DEV_SOCKET", &self.socket)
            .env("DEV_AGENT_CMD", fake_agent())
            .env("PATH", path)
            .env("GIT_CONFIG_GLOBAL", self.dir.join("gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("DEV_IDLE_STOP_SECS")
            .env_remove("DEV_AGENT_APPROVALS")
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        self.daemon = Some(Daemon(child));
    }

    fn restart(&mut self, path: &str) {
        self.client().call("dev/shutdown", json!({}));
        if let Some(mut daemon) = self.daemon.take() {
            daemon.0.wait().unwrap();
        }
        self.start(path);
    }

    fn client(&self) -> Client {
        Client::connect(&self.socket)
    }

    fn root(&self) -> &str {
        self.clone.to_str().unwrap()
    }

    fn git(&self, dir: &Path, args: &[&str]) -> String {
        let output = git_command(&self.dir, dir, args).output().unwrap();
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn commit(&self, dir: &Path, author: &str, message: &str) {
        self.git(dir, &["add", "-A"]);
        let name = format!("user.name={author}");
        self.git(dir, &["-c", &name, "commit", "-q", "-m", message]);
    }

    fn answer(&self, name: &str, value: &Value) {
        std::fs::write(self.answers.join(format!("{name}.json")), value.to_string()).unwrap();
    }

    /// What `gh` was asked, one invocation per line.
    fn asked(&self) -> Vec<String> {
        std::fs::read_to_string(self.answers.join("argv"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn context(&self, number: u64) -> PathBuf {
        self.clone.join(format!(".dev/pr-{number}"))
    }

    fn open(&self, client: &mut Client, number: u64) -> PathBuf {
        let opened = client.call(
            "dev/context/open",
            json!({ "root": self.root(), "number": number }),
        );
        PathBuf::from(opened["path"].as_str().unwrap())
    }

    fn exclude(&self) -> String {
        std::fs::read_to_string(self.clone.join(".git/info/exclude")).unwrap_or_default()
    }

    fn config(&self, key: &str) -> String {
        self.git(&self.clone, &["config", "--get", key])
            .trim()
            .to_owned()
    }
}

impl Drop for Hub {
    fn drop(&mut self) {
        self.daemon.take();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn dev_lines(exclude: &str) -> usize {
    exclude.lines().filter(|line| line.contains(".dev")).count()
}

#[test]
fn dev_is_excluded_once_and_shared_by_worktrees() {
    let mut hub = Hub::new("ctx-exclude");
    let mut client = hub.client();
    let root = hub.root().to_owned();
    client.call("dev/contexts", json!({ "root": root }));
    assert!(hub.exclude().ends_with("/.dev/\n"), "{}", hub.exclude());
    client.call("dev/contexts", json!({ "root": root }));
    let path = std::env::var("PATH").unwrap();
    hub.restart(&path);
    let mut client = hub.client();
    client.call("dev/contexts", json!({ "root": root }));
    assert_eq!(dev_lines(&hub.exclude()), 1);
    let log = std::fs::read_to_string(hub.dir.join("daemon.log")).unwrap();
    assert_eq!(log.matches(".dev/ is now ignored").count(), 1, "{log}");

    // A linked worktree shares the main clone's exclude.
    let linked = hub.dir.join("linked");
    hub.git(
        &hub.clone,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "other",
            linked.to_str().unwrap(),
        ],
    );
    client.call("dev/contexts", json!({ "root": linked }));
    assert_eq!(dev_lines(&hub.exclude()), 1);
    hub.git(&linked, &["check-ignore", "-q", ".dev/"]);

    // An ignore the user has is enough, wherever it is.
    let other = hub.dir.join("other");
    std::fs::create_dir(&other).unwrap();
    hub.git(&other, &["init", "-q"]);
    std::fs::write(other.join(".gitignore"), "target/\n.dev\n").unwrap();
    client.call("dev/contexts", json!({ "root": other }));
    let exclude = std::fs::read_to_string(other.join(".git/info/exclude")).unwrap();
    assert_eq!(dev_lines(&exclude), 0);
    assert_eq!(
        std::fs::read_to_string(other.join(".gitignore")).unwrap(),
        "target/\n.dev\n"
    );
    let third = hub.dir.join("third");
    std::fs::create_dir(&third).unwrap();
    hub.git(&third, &["init", "-q"]);
    std::fs::write(third.join(".git/info/exclude"), "*.log\n.dev/").unwrap();
    client.call("dev/contexts", json!({ "root": third }));
    let exclude = std::fs::read_to_string(third.join(".git/info/exclude")).unwrap();
    assert_eq!(exclude, "*.log\n.dev/");
}

fn listed(number: u64, title: &str, author: &str, updated: &str) -> Value {
    json!({
        "number": number,
        "title": title,
        "author": { "id": "U", "is_bot": false, "login": author, "name": author },
        "headRefName": format!("branch-{number}"),
        "baseRefName": "main",
        "isDraft": number == 3,
        "updatedAt": updated,
        "url": format!("https://github.com/acme/widget/pull/{number}"),
    })
}

#[test]
fn prs_merges_mine_and_review_requests() {
    let hub = Hub::new("ctx-prs");
    let mut client = hub.client();
    hub.answer(
        "mine",
        &json!([
            listed(1, "Feature", "me", "2026-12-01T10:00:00Z"),
            listed(3, "Draft", "me", "2026-11-01T10:00:00Z"),
        ]),
    );
    hub.answer(
        "review",
        &json!([
            listed(2, "Patch", "alice", "2026-12-05T10:00:00Z"),
            listed(3, "Draft", "me", "2026-11-01T10:00:00Z"),
        ]),
    );
    hub.open(&mut client, 1);
    let prs = client.call("dev/prs", json!({ "root": hub.root() }));
    let summary: Vec<(u64, bool, bool, bool)> = prs["prs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|pr| {
            (
                pr["number"].as_u64().unwrap(),
                pr["mine"].as_bool().unwrap(),
                pr["review_requested"].as_bool().unwrap(),
                pr["draft"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        [
            (2, false, true, false),
            (1, true, false, false),
            (3, true, true, true)
        ]
    );
    assert_eq!(
        prs["prs"][1],
        json!({
            "number": 1,
            "title": "Feature",
            "author": "me",
            "branch": "branch-1",
            "base": "main",
            "draft": false,
            "mine": true,
            "review_requested": false,
            "updated": "2026-12-01T10:00:00Z",
            "url": "https://github.com/acme/widget/pull/1",
            "context": hub.context(1),
        })
    );
    assert!(prs["prs"][0].get("context").is_none());
    let fields = "--json number,title,author,headRefName,baseRefName,isDraft,updatedAt,url";
    // Both lists are asked at once.
    let mut asked = hub.asked();
    asked[1..].sort();
    assert_eq!(
        asked[1..],
        [
            format!("pr list --state open --limit 100 --author @me {fields}"),
            format!("pr list --state open --limit 100 --search review-requested:@me {fields}"),
        ]
    );
}

#[test]
fn contexts_follow_their_pr_for_pull_and_push() {
    let hub = Hub::new("ctx-open");
    let mut client = hub.client();

    // Same repository.
    let one = hub.open(&mut client, 1);
    assert_eq!(one, hub.context(1));
    assert_eq!(
        hub.asked(),
        [
            "pr view 1 --json headRefName,headRepository,headRepositoryOwner,isCrossRepository,maintainerCanModify,baseRefName"
        ]
    );
    assert_eq!(
        hub.git(&one, &["symbolic-ref", "--short", "HEAD"]),
        "feature\n"
    );
    assert_eq!(hub.config("branch.feature.remote"), "origin");
    assert_eq!(hub.config("branch.feature.merge"), "refs/heads/feature");
    assert_eq!(hub.config("branch.feature.gh-merge-base"), "main");
    std::fs::write(one.join("new.txt"), "from the context\n").unwrap();
    hub.commit(&one, "Me", "from the context");
    hub.git(&one, &["push", "-q"]);
    assert_eq!(
        hub.git(&hub.base, &["rev-parse", "feature"]),
        hub.git(&one, &["rev-parse", "HEAD"])
    );
    let other = hub.dir.join("other");
    hub.git(
        &hub.dir,
        &[
            "clone",
            "-q",
            "-b",
            "feature",
            hub.base.to_str().unwrap(),
            "other",
        ],
    );
    std::fs::write(other.join("other.txt"), "pushed elsewhere\n").unwrap();
    hub.commit(&other, "Someone", "elsewhere");
    hub.git(&other, &["push", "-q"]);
    hub.git(&one, &["pull", "-q", "--ff-only"]);
    assert!(one.join("other.txt").exists());

    // Opened again, it is there already: no network.
    assert_eq!(hub.open(&mut client, 1), one);
    assert_eq!(hub.asked().len(), 1);

    // A fork maintainers can push to: pushes go to the fork.
    let two = hub.open(&mut client, 2);
    assert_eq!(two, hub.context(2));
    assert_eq!(
        hub.git(&two, &["symbolic-ref", "--short", "HEAD"]),
        "patch\n"
    );
    assert_eq!(hub.config("remote.alice.url"), hub.fork.to_str().unwrap());
    assert_eq!(hub.config("branch.patch.remote"), "alice");
    assert_eq!(hub.config("branch.patch.pushRemote"), "alice");
    assert_eq!(hub.config("branch.patch.merge"), "refs/heads/patch");
    std::fs::write(two.join("README"), "hello, patched twice\n").unwrap();
    hub.commit(&two, "Me", "fix the patch");
    hub.git(&two, &["push", "-q"]);
    assert_eq!(
        hub.git(&hub.fork, &["rev-parse", "patch"]),
        hub.git(&two, &["rev-parse", "HEAD"])
    );
    assert_eq!(hub.git(&two, &["rev-list", "--count", "@{u}..HEAD"]), "0\n");

    // A fork maintainers cannot push to, from its `main`: pulls follow the PR's ref.
    let three = hub.open(&mut client, 3);
    assert_eq!(
        hub.git(&three, &["symbolic-ref", "--short", "HEAD"]),
        "alice/main\n"
    );
    assert_eq!(hub.config("branch.alice/main.remote"), "origin");
    assert_eq!(hub.config("branch.alice/main.merge"), "refs/pull/3/head");
    assert!(three.join("fork.txt").exists());
    let seed = hub.dir.join("seed");
    std::fs::write(seed.join("fork.txt"), "from the fork, again\n").unwrap();
    hub.commit(&seed, "Alice", "again");
    hub.git(
        &seed,
        &[
            "push",
            "-q",
            hub.base.to_str().unwrap(),
            "fork-main:refs/pull/3/head",
        ],
    );
    hub.git(&three, &["pull", "-q", "--ff-only"]);
    assert_eq!(
        std::fs::read_to_string(three.join("fork.txt")).unwrap(),
        "from the fork, again\n"
    );
    // The base branch was fetched with the PR, for the merge base.
    hub.git(
        &hub.clone,
        &["rev-parse", "--verify", "refs/remotes/origin/main"],
    );

    // A PR whose branch is checked out already is where it is.
    hub.git(&hub.clone, &["checkout", "-q", "-b", "topic"]);
    assert_eq!(hub.open(&mut client, 4), hub.clone);
    assert!(!hub.context(4).exists());

    // The list: what is on disk, with its state.
    std::fs::write(one.join("lib.txt"), "dirty\n").unwrap();
    std::fs::write(two.join("unpushed.txt"), "x\n").unwrap();
    hub.commit(&two, "Me", "unpushed");
    let contexts = client.call("dev/contexts", json!({ "root": three }));
    assert_eq!(
        contexts,
        json!({
            "main": hub.clone,
            "contexts": [
                { "number": 1, "path": one, "branch": "feature", "dirty": true, "ahead": 0, "behind": 0 },
                { "number": 2, "path": two, "branch": "patch", "dirty": false, "ahead": 1, "behind": 0 },
                { "number": 3, "path": three, "branch": "alice/main", "dirty": false, "ahead": 0, "behind": 0 },
            ],
        })
    );
    assert_eq!(hub.asked().len(), 4);
}

#[test]
fn removal_keeps_work_unless_forced_and_sweep_takes_finished_prs() {
    let hub = Hub::new("ctx-remove");
    let mut client = hub.client();
    let root = hub.root().to_owned();
    let one = hub.open(&mut client, 1);
    let two = hub.open(&mut client, 2);
    let three = hub.open(&mut client, 3);

    std::fs::write(one.join("scratch.txt"), "x\n").unwrap();
    let error = client.error("dev/context/remove", json!({ "root": root, "number": 1 }));
    assert_eq!(
        error,
        "the context of PR #1 is kept: it has uncommitted changes; remove it with force to lose that"
    );
    hub.commit(&one, "Me", "local only");
    let error = client.error("dev/context/remove", json!({ "root": root, "number": 1 }));
    assert!(
        error.contains("it has 1 commit not pushed to origin/feature"),
        "{error}"
    );
    client.call(
        "dev/context/remove",
        json!({ "root": root, "number": 1, "force": true }),
    );
    assert!(!one.exists());
    // The branch it made goes with it; the PR's own refs stay.
    assert!(
        hub.git(&hub.clone, &["branch", "--list", "feature"])
            .is_empty()
    );
    hub.git(
        &hub.clone,
        &["rev-parse", "--verify", "refs/remotes/origin/feature"],
    );
    let error = client.error("dev/context/remove", json!({ "root": root, "number": 1 }));
    assert_eq!(error, "there is no context for PR #1");

    // Reopened after its removal, it is made anew.
    let one = hub.open(&mut client, 1);
    assert!(one.exists());

    // Sweep: #1 merged and clean, #2 closed with work, #3 still open.
    std::fs::write(two.join("wip.txt"), "x\n").unwrap();
    hub.answer(
        "graphql",
        &json!({ "data": { "repository": {
            "pr1": { "state": "MERGED", "headRefOid": "1111111111111111111111111111111111111111" },
            "pr2": { "state": "CLOSED", "headRefOid": "2222222222222222222222222222222222222222" },
            "pr3": { "state": "OPEN", "headRefOid": "3333333333333333333333333333333333333333" },
        } } }),
    );
    let swept = client.call("dev/context/sweep", json!({ "root": root }));
    assert_eq!(
        swept,
        json!({
            "removed": [1],
            "kept": [
                { "number": 2, "reason": "it has uncommitted changes" },
                { "number": 3, "reason": "open" },
            ],
        })
    );
    assert!(!one.exists() && two.exists() && three.exists());
    let asked = hub.asked();
    let query = asked.last().unwrap();
    assert!(
        query.starts_with("api graphql -F owner={owner} -F name={repo} -f query=query("),
        "{query}"
    );
    for number in 1..=3 {
        assert!(query.contains(&format!(
            "pr{number}: pullRequest(number: {number}) {{ state headRefOid }}"
        )));
    }

    // #3's setup is taken back: the refspec it added to origin and its ref.
    client.call("dev/context/remove", json!({ "root": root, "number": 3 }));
    let fetch = hub.git(&hub.clone, &["config", "--get-all", "remote.origin.fetch"]);
    assert_eq!(fetch, "+refs/heads/*:refs/remotes/origin/*\n");
    assert!(
        hub.git(&hub.clone, &["branch", "--list", "alice/main"])
            .is_empty()
    );
    // The fork remote it added goes once no branch uses it.
    client.call(
        "dev/context/remove",
        json!({ "root": root, "number": 2, "force": true }),
    );
    assert!(
        hub.git(&hub.clone, &["remote"])
            .lines()
            .all(|r| r != "alice")
    );
    assert_eq!(
        hub.git(&hub.clone, &["worktree", "list", "--porcelain"])
            .matches("worktree ")
            .count(),
        1
    );
}

/// The paths of a `dev/review` or `dev/pr/review` result's files, with their status and hunks.
fn files(result: &Value) -> Vec<String> {
    result["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            format!(
                "{} {} {}",
                f["status"].as_str().unwrap(),
                f["path"].as_str().unwrap(),
                f["hunks"]
            )
        })
        .collect()
}

#[test]
fn a_context_is_a_root_of_its_own() {
    let hub = Hub::new("ctx-root");
    let mut client = hub.client();
    let root = hub.root().to_owned();
    let main_review = |client: &mut Client| client.call("dev/review", json!({ "root": root }));
    assert_eq!(files(&main_review(&mut client)), Vec::<String>::new());
    let one = hub.open(&mut client, 1);
    let context = one.to_str().unwrap().to_owned();

    // The main clone does not see its contexts, nor what happens in them.
    std::fs::write(one.join("scratch.txt"), "x\n").unwrap();
    std::fs::write(hub.clone.join("main.txt"), "y\n").unwrap();
    assert_eq!(files(&main_review(&mut client)), ["A main.txt 1"]);
    let chain = hub.git(
        &hub.clone,
        &["ls-tree", "-r", "--name-only", "refs/dev/changes"],
    );
    assert!(!chain.contains(".dev"), "{chain}");
    assert!(
        hub.git(&hub.clone, &["status", "--porcelain"])
            .lines()
            .all(|l| !l.contains(".dev"))
    );

    // A session in the context reviews its own changes.
    assert_eq!(
        files(&client.call("dev/review", json!({ "root": context }))),
        Vec::<String>::new()
    );
    client.turn(&context, "[write lib.txt] agent\\n");
    assert_eq!(
        files(&client.call("dev/review", json!({ "root": context }))),
        ["A agent_output.txt 1", "M lib.txt 1"]
    );
    assert_eq!(files(&main_review(&mut client)), ["A main.txt 1"]);
    assert!(!hub.clone.join("agent_output.txt").exists());
    let refs = hub.git(
        &hub.clone,
        &["for-each-ref", "--format=%(refname)", "refs/dev/"],
    );
    assert!(refs.contains("refs/dev/changes\n"), "{refs}");
    assert!(refs.contains("refs/dev/worktrees/pr-1/changes\n"), "{refs}");
}

/// The `dev/pr/reviewFile` lines as `(start, count, origin)`.
fn attributed(file: &Value) -> Vec<(u64, u64, Value)> {
    file["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| {
            let origin = file["origins"][l["origin"].as_u64().unwrap() as usize].clone();
            (
                l["start"].as_u64().unwrap(),
                l["count"].as_u64().unwrap(),
                origin,
            )
        })
        .collect()
}

#[test]
fn the_pr_review_shows_what_was_not_viewed() {
    let hub = Hub::new("ctx-review");
    let mut client = hub.client();
    let one = hub.open(&mut client, 1);
    let root = one.to_str().unwrap().to_owned();
    let main = hub
        .git(&one, &["rev-parse", "origin/main"])
        .trim()
        .to_owned();
    let commit = |message: &str| {
        let grep = format!("--grep=^{message}$");
        let sha = hub.git(&one, &["log", "-1", "--format=%H", &grep, "HEAD"]);
        sha.trim().to_owned()
    };
    let by = |message: &str, who: &str| json!({ "author": "commit", "sha": commit(message), "title": message, "who": who });
    let user = json!({ "author": "user" });

    // Committed by Ada and Bob, and the user's edit not committed.
    std::fs::write(one.join("lib.txt"), "l1\nL2 feature\nl3\nl4 mine\nl5\n").unwrap();
    let review = client.call("dev/pr/review", json!({ "root": root }));
    assert_eq!(review["base"], main);
    assert_eq!(review["number"], 1);
    assert_eq!(files(&review), ["A feature.txt 1", "M lib.txt 2"]);
    assert_eq!(review["hunks"], 3);
    let lib = client.call(
        "dev/pr/reviewFile",
        json!({ "root": root, "path": "lib.txt" }),
    );
    assert_eq!(lib["before"], LIB);
    assert_eq!(lib["after"], "l1\nL2 feature\nl3\nl4 mine\nl5\n");
    assert_eq!(
        attributed(&lib),
        [(2, 1, by("add feature", "Ada")), (4, 1, user.clone())]
    );
    let feature = client.call(
        "dev/pr/reviewFile",
        json!({ "root": root, "path": "feature.txt" }),
    );
    assert_eq!(feature["before"], Value::Null);
    assert_eq!(
        attributed(&feature),
        [
            (1, 1, by("add feature", "Ada")),
            (2, 1, by("more feature", "Bob"))
        ]
    );
    assert_eq!(
        feature["origins"],
        json!([by("add feature", "Ada"), by("more feature", "Bob")])
    );
    let error = client.error("dev/pr/reviewFile", json!({ "root": root, "path": "../x" }));
    assert!(error.contains("relative"), "{error}");

    // What is viewed is not shown again.
    let left = client.call(
        "dev/pr/approve",
        json!({ "root": root, "files": [{ "path": "feature.txt", "content": "f1\nf2\n" }] }),
    );
    assert_eq!(left, json!({ "hunks": 2, "files": 1 }));
    let review = client.call("dev/pr/review", json!({ "root": root }));
    assert_eq!(files(&review), ["M lib.txt 2"]);
    let lib = client.call(
        "dev/pr/reviewFile",
        json!({ "root": root, "path": "lib.txt" }),
    );
    assert_eq!(lib["before"], LIB);
    // The change sets' review is another thing.
    assert_eq!(
        files(&client.call("dev/review", json!({ "root": root }))),
        Vec::<String>::new()
    );

    // The base moves and the branch is rebased on it: feature.txt, as viewed at
    // HEAD still, stays viewed; lib.txt was not viewed.
    let seed = hub.dir.join("seed");
    hub.git(&seed, &["checkout", "-q", "main"]);
    std::fs::write(seed.join("README"), "hello, base moved\n").unwrap();
    hub.commit(&seed, "Root", "move the base");
    hub.git(&seed, &["push", "-q", hub.base.to_str().unwrap(), "main"]);
    hub.commit(&one, "Me", "mine");
    hub.git(&one, &["fetch", "-q"]);
    hub.git(&one, &["rebase", "-q", "origin/main"]);
    let moved = hub
        .git(&one, &["rev-parse", "origin/main"])
        .trim()
        .to_owned();
    assert_ne!(moved, main);
    let review = client.call("dev/pr/review", json!({ "root": root }));
    assert_eq!(review["base"], moved);
    assert_eq!(files(&review), ["M lib.txt 2"]);
    let lib = client.call(
        "dev/pr/reviewFile",
        json!({ "root": root, "path": "lib.txt" }),
    );
    assert_eq!(
        attributed(&lib),
        [(2, 1, by("add feature", "Ada")), (4, 1, by("mine", "Me"))]
    );
    let left = client.call("dev/pr/approve", json!({ "root": root, "all": true }));
    assert_eq!(left, json!({ "hunks": 0, "files": 0 }));
    assert_eq!(
        files(&client.call("dev/pr/review", json!({ "root": root }))),
        Vec::<String>::new()
    );

    // The main clone, on `main`, has nothing to review against its own base.
    let review = client.call("dev/pr/review", json!({ "root": hub.root() }));
    assert_eq!((files(&review), review.get("number")), (vec![], None));
    hub.git(&hub.clone, &["checkout", "-q", "--detach"]);
    let error = client.error("dev/pr/review", json!({ "root": hub.root() }));
    assert_eq!(error, "HEAD is not on a branch: there is no PR to review");
}

#[test]
fn gh_failures_read_as_one_line() {
    let mut hub = Hub::new("ctx-gh");
    let mut client = hub.client();
    let root = hub.root().to_owned();
    std::fs::write(
        hub.answers.join("fail"),
        "To get started with GitHub CLI, please run:  gh auth login\nAlternatively, populate the GH_TOKEN environment variable with a GitHub API authentication token.\n",
    )
    .unwrap();
    std::fs::write(hub.answers.join("fail-code"), "4").unwrap();
    for (method, params) in [
        ("dev/prs", json!({ "root": root })),
        ("dev/context/open", json!({ "root": root, "number": 1 })),
    ] {
        assert_eq!(
            client.error(method, params),
            "gh is not logged in to GitHub: run `gh auth login`"
        );
    }
    assert!(!hub.context(1).exists());

    // Without gh at all: a PATH with git alone.
    let git = std::env::var("PATH")
        .unwrap()
        .split(':')
        .map(|dir| Path::new(dir).join("git"))
        .find(|git| git.is_file())
        .unwrap();
    let only_git = hub.dir.join("only-git");
    std::fs::create_dir(&only_git).unwrap();
    std::os::unix::fs::symlink(git, only_git.join("git")).unwrap();
    hub.restart(only_git.to_str().unwrap());
    let mut client = hub.client();
    assert_eq!(
        client.error("dev/prs", json!({ "root": root })),
        "the GitHub CLI `gh` is not installed: install it (https://cli.github.com), then run `gh auth login`"
    );
    // What needs no network works without it.
    client.call("dev/contexts", json!({ "root": root }));
}

impl Hub {
    /// The `PATH` the daemon starts with: the fake `gh` first.
    fn gh_path(&self) -> String {
        format!(
            "{}:{}",
            self.dir.join("bin").display(),
            std::env::var("PATH").unwrap()
        )
    }

    /// The request bodies `gh` read, one per `--input -` call.
    fn inputs(&self) -> Vec<Value> {
        std::fs::read_to_string(self.answers.join("stdin"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn fail(&self, key: &str, message: &str) {
        std::fs::write(self.answers.join(format!("fail-{key}")), message).unwrap();
    }

    fn succeed(&self, key: &str) {
        std::fs::remove_file(self.answers.join(format!("fail-{key}"))).unwrap();
    }

    /// Where the daemon stores what it keeps for `root`.
    fn stored(&self, root: &Path) -> PathBuf {
        let name = root
            .to_str()
            .unwrap()
            .replace('%', "%25")
            .replace('/', "%2F");
        self.dir.join("sessions").join(name)
    }

    /// GitHub's threads and reviews of PR #1, in two pages, one thread's
    /// comments in two as well.
    fn answer_threads(&self) {
        let comment = |id: &str, author: &str, body: &str| {
            json!({
                "id": id, "author": { "login": author }, "body": body,
                "createdAt": "2026-12-01T10:00:00Z",
                "url": format!("https://github.com/acme/widget/pull/1#discussion_{id}"),
            })
        };
        let pr = |threads: Value, reviews: Value| {
            json!({ "data": {
                "viewer": { "login": "me" },
                "repository": { "pullRequest": {
                    "url": "https://github.com/acme/widget/pull/1",
                    "reviewThreads": threads,
                    "reviews": reviews,
                } },
            } })
        };
        self.answer(
            "threads",
            &pr(
                json!({
                    "pageInfo": { "hasNextPage": true, "endCursor": "t1" },
                    "nodes": [{
                        "id": "T1", "path": "lib.txt", "line": 2, "startLine": 2,
                        "diffSide": "RIGHT", "isResolved": false, "isOutdated": false,
                        "comments": {
                            "pageInfo": { "hasNextPage": true, "endCursor": "c1" },
                            "nodes": [comment("C1", "alice", "Why L2?")],
                        },
                    }],
                }),
                json!({
                    "pageInfo": { "hasNextPage": true, "endCursor": "r1" },
                    "nodes": [
                        { "author": { "login": "alice" }, "state": "COMMENTED", "body": "A few things", "submittedAt": "2026-12-01T10:00:00Z" },
                        { "author": { "login": "bob" }, "state": "APPROVED", "body": "", "submittedAt": "2026-12-02T10:00:00Z" },
                    ],
                }),
            ),
        );
        self.answer(
            "threads-2",
            &pr(
                json!({
                    "pageInfo": { "hasNextPage": false, "endCursor": "t2" },
                    "nodes": [
                        {
                            "id": "T2", "path": "feature.txt", "line": 2, "startLine": 1,
                            "diffSide": "RIGHT", "isResolved": true, "isOutdated": false,
                            "comments": { "pageInfo": { "hasNextPage": false }, "nodes": [comment("C3", "bob", "Both lines")] },
                        },
                        {
                            "id": "T3", "path": "lib.txt", "line": null, "startLine": null,
                            "diffSide": "LEFT", "isResolved": false, "isOutdated": true,
                            "comments": { "pageInfo": { "hasNextPage": false }, "nodes": [comment("C4", "carol", "Gone")] },
                        },
                    ],
                }),
                json!({
                    "pageInfo": { "hasNextPage": false, "endCursor": "r2" },
                    "nodes": [
                        { "author": { "login": "me" }, "state": "PENDING", "body": "draft on the web", "submittedAt": null },
                        { "author": null, "state": "CHANGES_REQUESTED", "body": "Fix it", "submittedAt": "2026-12-03T10:00:00Z" },
                    ],
                }),
            ),
        );
        self.answer(
            "comments-2",
            &json!({ "data": { "node": { "comments": {
                "pageInfo": { "hasNextPage": false, "endCursor": "c2" },
                "nodes": [comment("C2", "bob", "Agreed")],
            } } } }),
        );
    }
}

#[test]
fn pr_threads_are_fetched_whole_once() {
    let hub = Hub::new("pr-threads");
    let mut client = hub.client();
    let one = hub.open(&mut client, 1);
    let root = one.to_str().unwrap().to_owned();
    hub.answer_threads();
    let before = hub.asked().len();
    let threads = client.call("dev/pr/threads", json!({ "root": root }));
    let at = |id: &str| format!("https://github.com/acme/widget/pull/1#discussion_{id}");
    assert_eq!(
        threads,
        json!({
            "number": 1,
            "url": "https://github.com/acme/widget/pull/1",
            "viewer": "me",
            "threads": [
                {
                    "id": "T1", "path": "lib.txt", "line": 2, "side": "RIGHT",
                    "resolved": false, "outdated": false,
                    "comments": [
                        { "id": "C1", "author": "alice", "body": "Why L2?", "created": "2026-12-01T10:00:00Z", "url": at("C1") },
                        { "id": "C2", "author": "bob", "body": "Agreed", "created": "2026-12-01T10:00:00Z", "url": at("C2") },
                    ],
                },
                {
                    "id": "T2", "path": "feature.txt", "line": 2, "start_line": 1, "side": "RIGHT",
                    "resolved": true, "outdated": false,
                    "comments": [{ "id": "C3", "author": "bob", "body": "Both lines", "created": "2026-12-01T10:00:00Z", "url": at("C3") }],
                },
                {
                    "id": "T3", "path": "lib.txt", "line": null, "side": "LEFT",
                    "resolved": false, "outdated": true,
                    "comments": [{ "id": "C4", "author": "carol", "body": "Gone", "created": "2026-12-01T10:00:00Z", "url": at("C4") }],
                },
            ],
            "reviews": [
                { "author": "alice", "state": "COMMENTED", "body": "A few things", "submitted": "2026-12-01T10:00:00Z" },
                { "author": "ghost", "state": "CHANGES_REQUESTED", "body": "Fix it", "submitted": "2026-12-03T10:00:00Z" },
            ],
        })
    );
    let asked = hub.asked()[before..].to_vec();
    assert_eq!(asked.len(), 3, "{asked:#?}");
    let fixed = "api graphql -F owner={owner} -F name={repo} -F number=1";
    assert!(
        asked[0].starts_with(&format!(
            "{fixed} -F withThreads=true -F withReviews=true -f query=query("
        )),
        "{}",
        asked[0]
    );
    assert!(
        asked[1].starts_with(&format!(
            "{fixed} -F withThreads=true -F withReviews=true -f threads=t1 -f reviews=r1 -f query="
        )),
        "{}",
        asked[1]
    );
    assert!(
        asked[2].starts_with("api graphql -f id=T1 -f after=c1 -f query=query("),
        "{}",
        asked[2]
    );

    // Kept: asked again, no network; refreshed, fetched again.
    assert_eq!(
        client.call("dev/pr/threads", json!({ "root": root })),
        threads
    );
    assert_eq!(hub.asked().len(), before + 3);
    client.call("dev/pr/threads", json!({ "root": root, "refresh": true }));
    assert_eq!(hub.asked().len(), before + 6);

    // The main clone's PR is its branch's, which gh looks up.
    hub.answer("current", &json!({ "number": 1 }));
    let main = client.call("dev/pr/threads", json!({ "root": hub.root() }));
    assert_eq!(main["threads"], threads["threads"]);
    assert_eq!(hub.asked()[before + 6], "pr view --json number");
}

#[test]
fn a_pending_review_is_kept_until_submitted() {
    let mut hub = Hub::new("pr-pending");
    let mut client = hub.client();
    let one = hub.open(&mut client, 1);
    let root = one.to_str().unwrap().to_owned();
    hub.answer_threads();

    // Comments on lines of the diff: changed ones and the context around them.
    let comment = |client: &mut Client, extra: Value| {
        let mut params = json!({ "root": root, "body": "Why?" });
        params
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        client.call_raw("dev/pr/comment", params)
    };
    let id = |response: Value| response["result"]["id"].as_str().unwrap().to_owned();
    assert_eq!(
        id(comment(
            &mut client,
            json!({ "path": "lib.txt", "line": 2, "body": "Rename it" })
        )),
        "p1"
    );
    assert_eq!(
        id(comment(
            &mut client,
            json!({ "path": "feature.txt", "start_line": 1, "line": 2, "side": "RIGHT" })
        )),
        "p2"
    );
    assert_eq!(
        id(comment(
            &mut client,
            json!({ "path": "lib.txt", "line": 5, "side": "LEFT" })
        )),
        "p3"
    );
    let refused = comment(&mut client, json!({ "path": "README", "line": 1 }));
    assert_eq!(
        refused["error"]["message"],
        "README:1 (head side) is not in the PR's diff: GitHub takes comments on the lines its diff shows, a range within one hunk"
    );
    let refused = comment(&mut client, json!({ "path": "feature.txt", "line": 3 }));
    assert!(refused.get("error").is_some(), "{refused}");
    let refused = comment(
        &mut client,
        json!({ "path": "feature.txt", "start_line": 2, "line": 1 }),
    );
    assert!(refused.get("error").is_some(), "{refused}");
    let refused = comment(
        &mut client,
        json!({ "path": "lib.txt", "line": 2, "body": " \n" }),
    );
    assert_eq!(
        refused["error"]["message"],
        "invalid params: the comment is empty"
    );

    // A reply to a thread, which is fetched for it.
    let reply = client.call(
        "dev/pr/reply",
        json!({ "root": root, "thread": "T1", "body": "Because" }),
    );
    assert_eq!(reply["id"], "p4");
    let error = client.error(
        "dev/pr/reply",
        json!({ "root": root, "thread": "T9", "body": "?" }),
    );
    assert_eq!(error, "PR #1 has no thread T9");
    client.call(
        "dev/pr/body",
        json!({ "root": root, "body": "Nearly there" }),
    );
    client.call(
        "dev/pr/edit",
        json!({ "root": root, "id": "p2", "body": "Both of these" }),
    );
    client.call("dev/pr/discard", json!({ "root": root, "id": "p3" }));
    let error = client.error("dev/pr/discard", json!({ "root": root, "id": "p3" }));
    assert_eq!(error, "there is no pending comment p3");

    // On disk at once, for the user alone, and there after a restart.
    let file = hub.stored(&one).join("pr-review.json");
    let mode = std::fs::metadata(&file).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let path = hub.gh_path();
    hub.restart(&path);
    let mut client = hub.client();
    let pending = json!({
        "comments": [
            { "id": "p1", "path": "lib.txt", "line": 2, "side": "RIGHT", "body": "Rename it" },
            { "id": "p2", "path": "feature.txt", "line": 2, "start_line": 1, "side": "RIGHT", "body": "Both of these" },
            { "id": "p4", "path": "lib.txt", "line": 2, "side": "RIGHT", "body": "Because", "in_reply_to": "T1" },
        ],
        "body": "Nearly there",
        "number": 1,
    });
    assert_eq!(
        client.call("dev/pr/pending", json!({ "root": root })),
        pending
    );

    // Not without confirmation, and nothing is sent.
    let asked = hub.asked().len();
    let error = client.error("dev/pr/submit", json!({ "root": root, "event": "COMMENT" }));
    assert_eq!(
        error,
        "submitting posts the review on GitHub: ask the user, then send confirm: true"
    );
    assert_eq!(hub.asked().len(), asked);

    let submit = json!({ "root": root, "event": "COMMENT", "confirm": true });
    let draft = json!({
        "id": 77, "node_id": "PRR_77",
        "html_url": "https://github.com/acme/widget/pull/1#pullrequestreview-77",
    });
    hub.answer("draft", &draft);
    hub.answer(
        "replies",
        &json!({ "data": { "r0": { "comment": { "id": "C9" } } } }),
    );
    hub.answer("submitted", &draft);
    hub.answer("deleted", &draft);

    // The draft cannot be made: nothing posted, nothing lost.
    hub.fail("draft", "gh: Unprocessable Entity (HTTP 422)");
    let error = client.error("dev/pr/submit", submit.clone());
    assert_eq!(
        error,
        "nothing was posted: gh api POST repos/{owner}/{repo}/pulls/1/reviews failed: gh: Unprocessable Entity (HTTP 422)"
    );
    hub.succeed("draft");
    // Its submission fails: the draft is deleted.
    hub.fail("submitted", "gh: Not Found (HTTP 404)");
    let error = client.error("dev/pr/submit", submit.clone());
    assert_eq!(
        error,
        "nothing was posted: gh api POST repos/{owner}/{repo}/pulls/1/reviews/77/events failed: gh: Not Found (HTTP 404)"
    );
    assert_eq!(
        hub.asked().last().unwrap(),
        "api --method DELETE repos/{owner}/{repo}/pulls/1/reviews/77"
    );
    // And the draft cannot be deleted either: the user is told where it is.
    hub.fail("deleted", "gh: Bad credentials (HTTP 401)");
    let error = client.error("dev/pr/submit", submit.clone());
    assert_eq!(
        error,
        "nothing was published, but a draft of the review is left on GitHub, visible to you alone: \
         delete it at https://github.com/acme/widget/pull/1#pullrequestreview-77 before submitting again \
         (gh api DELETE repos/{owner}/{repo}/pulls/1/reviews/77 failed: gh: Bad credentials (HTTP 401)); \
         gh api POST repos/{owner}/{repo}/pulls/1/reviews/77/events failed: gh: Not Found (HTTP 404)"
    );
    hub.succeed("deleted");
    hub.succeed("submitted");
    assert_eq!(
        client.call("dev/pr/pending", json!({ "root": root })),
        pending
    );

    // Posted as one review: a draft with the line comments and the summary, the
    // replies added to it, then submitted.
    let asked = hub.asked().len();
    let inputs = hub.inputs().len();
    let posted = client.call("dev/pr/submit", submit.clone());
    assert_eq!(
        posted,
        json!({ "url": "https://github.com/acme/widget/pull/1#pullrequestreview-77" })
    );
    let calls = hub.asked()[asked..].to_vec();
    assert_eq!(
        calls[..3],
        [
            "api --method POST repos/{owner}/{repo}/pulls/1/reviews --input -",
            "api graphql --input -",
            "api --method POST repos/{owner}/{repo}/pulls/1/reviews/77/events --input -",
        ]
    );
    // Then the threads, fetched again.
    assert!(calls[3].contains("reviewThreads"), "{calls:#?}");
    let head = hub.git(&one, &["rev-parse", "HEAD"]).trim().to_owned();
    let bodies = hub.inputs()[inputs..].to_vec();
    assert_eq!(
        bodies[0],
        json!({
            "commit_id": head,
            "body": "Nearly there",
            "comments": [
                { "path": "lib.txt", "line": 2, "side": "RIGHT", "body": "Rename it" },
                { "path": "feature.txt", "line": 2, "side": "RIGHT", "start_line": 1, "start_side": "RIGHT", "body": "Both of these" },
            ],
        })
    );
    assert_eq!(
        bodies[1],
        json!({
            "query": "mutation($review: ID!, $thread0: ID!, $body0: String!) { r0: addPullRequestReviewThreadReply(input: {pullRequestReviewId: $review, pullRequestReviewThreadId: $thread0, body: $body0}) { comment { id } } }",
            "variables": { "review": "PRR_77", "thread0": "T1", "body0": "Because" },
        })
    );
    assert_eq!(bodies[2], json!({ "event": "COMMENT" }));
    assert_eq!(
        client.call("dev/pr/pending", json!({ "root": root })),
        json!({ "comments": [] })
    );

    // Nothing to say is refused here, but an approval may be bare: one call.
    for event in ["COMMENT", "REQUEST_CHANGES"] {
        let error = client.error(
            "dev/pr/submit",
            json!({ "root": root, "event": event, "confirm": true }),
        );
        assert_eq!(
            error,
            "nothing to submit: write a comment, a reply or a summary first, or approve"
        );
    }
    let asked = hub.asked().len();
    client.call(
        "dev/pr/submit",
        json!({ "root": root, "event": "APPROVE", "confirm": true }),
    );
    assert_eq!(
        hub.asked()[asked],
        "api --method POST repos/{owner}/{repo}/pulls/1/reviews --input -"
    );
    assert_eq!(
        hub.inputs().last().unwrap(),
        &json!({ "commit_id": head, "event": "APPROVE" })
    );
}

#[test]
fn threads_are_resolved_on_confirmation() {
    let hub = Hub::new("pr-resolve");
    let mut client = hub.client();
    let one = hub.open(&mut client, 1);
    let root = one.to_str().unwrap().to_owned();
    hub.answer_threads();
    client.call("dev/pr/threads", json!({ "root": root }));
    let asked = hub.asked().len();
    let error = client.error(
        "dev/pr/resolve",
        json!({ "root": root, "thread": "T1", "resolved": true }),
    );
    assert_eq!(
        error,
        "resolving a thread changes it on GitHub: ask the user, then send confirm: true"
    );
    assert_eq!(hub.asked().len(), asked);
    hub.answer(
        "resolve",
        &json!({ "data": { "resolveReviewThread": { "thread": { "id": "T1", "isResolved": true } } } }),
    );
    client.call(
        "dev/pr/resolve",
        json!({ "root": root, "thread": "T1", "resolved": true, "confirm": true }),
    );
    assert_eq!(
        hub.asked()[asked..],
        [
            "api graphql -f id=T1 -f query=mutation($id: ID!) { resolveReviewThread(input: {threadId: $id}) { thread { id isResolved } } }"
        ]
    );
    let threads = client.call("dev/pr/threads", json!({ "root": root }));
    assert_eq!(threads["threads"][0]["resolved"], true);
    assert_eq!(hub.asked().len(), asked + 1);
    hub.answer(
        "resolve",
        &json!({ "data": { "unresolveReviewThread": { "thread": { "id": "T2", "isResolved": false } } } }),
    );
    client.call(
        "dev/pr/resolve",
        json!({ "root": root, "thread": "T2", "resolved": false, "confirm": true }),
    );
    assert!(
        hub.asked()
            .last()
            .unwrap()
            .contains("unresolveReviewThread(input")
    );
    let threads = client.call("dev/pr/threads", json!({ "root": root }));
    assert_eq!(threads["threads"][1]["resolved"], false);
}

#[test]
fn removing_a_context_ends_what_the_daemon_holds_there() {
    let hub = Hub::new("ctx-release");
    let mut client = hub.client();
    let root = hub.root().to_owned();
    let one = hub.open(&mut client, 1);
    let context = one.to_str().unwrap().to_owned();
    client.turn(&context, "[write lib.txt] agent\\n");
    hub.commit(&one, "Me", "agent's");
    hub.git(&one, &["push", "-q"]);
    let stored = hub.stored(&one);
    assert!(stored.join("meta.json").exists());

    // A turn running there keeps it.
    let send = client.send(
        "dev/send",
        json!({ "root": context, "raw": true, "note": "[ask]" }),
    );
    let permission = loop {
        let message = client.read();
        if message["method"] == "dev/permission" {
            break message["params"].clone();
        }
    };
    let remove = json!({ "root": root, "number": 1 });
    let error = client.error("dev/context/remove", remove.clone());
    assert_eq!(
        error,
        "the context of PR #1 is kept: an agent turn is running in it; remove it with force to lose that"
    );
    let mut permission = permission;
    loop {
        client.send(
            "dev/permissionReply",
            json!({ "root": context, "id": permission["id"], "option_id": "allow" }),
        );
        let message = loop {
            let message = client.read();
            if message["id"] == send || message["method"] == "dev/permission" {
                break message;
            }
        };
        if message["id"] == send {
            break;
        }
        permission = message["params"].clone();
    }
    if !hub.git(&one, &["status", "--porcelain"]).is_empty() {
        hub.commit(&one, "Me", "agent's again");
        hub.git(&one, &["push", "-q"]);
    }

    // So does a review not submitted.
    client.call(
        "dev/pr/comment",
        json!({ "root": context, "path": "feature.txt", "line": 1, "body": "Hm" }),
    );
    let error = client.error("dev/context/remove", remove.clone());
    assert_eq!(
        error,
        "the context of PR #1 is kept: it has a pending review not submitted (1 comment); remove it with force to lose that"
    );
    client.call("dev/pr/discard", json!({ "root": context, "id": "p1" }));
    let roots = client.call("dev/roots", json!({}));
    assert_eq!(roots["roots"][0]["root"], context);

    client.call("dev/context/remove", remove);
    assert!(!one.exists());
    assert!(!stored.exists());
    assert_eq!(client.call("dev/roots", json!({})), json!({ "roots": [] }));
    let log = std::fs::read_to_string(hub.dir.join("daemon.log")).unwrap();
    assert!(!log.contains("cannot"), "{log}");
}

#[test]
fn removing_a_context_with_force_ends_its_turn() {
    let hub = Hub::new("ctx-force");
    let mut client = hub.client();
    let one = hub.open(&mut client, 1);
    let context = one.to_str().unwrap().to_owned();
    let send = client.send(
        "dev/send",
        json!({ "root": context, "raw": true, "note": "[ask]" }),
    );
    while client.read()["method"] != "dev/permission" {}
    let pid = client.call("dev/top", json!({}))["roots"][0]["pid"].to_string();
    let stored = hub.stored(&one);
    assert!(stored.join("meta.json").exists());

    let remove = json!({ "root": hub.root(), "number": 1, "force": true });
    let remove = client.send("dev/context/remove", remove);
    let (mut removed, mut ended, mut answered) = (false, false, false);
    while !(removed && answered) {
        let message = client.read();
        if message["id"] == remove {
            assert!(message.get("error").is_none(), "{message}");
            removed = true;
        } else if message["id"] == send {
            answered = true;
        } else if message["params"]["update"]["kind"] == "turn_ended" {
            ended = true;
        }
    }
    assert!(ended);
    assert!(!one.exists());
    assert!(!stored.exists());
    assert_eq!(client.call("dev/roots", json!({})), json!({ "roots": [] }));
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let state = Command::new("ps")
            .args(["-o", "stat=", "-p", &pid])
            .output()
            .unwrap();
        let state = String::from_utf8_lossy(&state.stdout).trim().to_owned();
        if state.is_empty() || state.starts_with('Z') {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the agent {pid} is still {state}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    // What the turn's end leaves is not written for a root that is gone.
    assert!(!stored.exists());
    let log = std::fs::read_to_string(hub.dir.join("daemon.log")).unwrap();
    assert!(!log.contains("cannot"), "{log}");
}

#[test]
fn dev_is_excluded_when_a_root_is_first_loaded() {
    let hub = Hub::new("ctx-load");
    let mut client = hub.client();
    // Not a contexts request: any request that loads the root.
    client.call("dev/subscribe", json!({ "root": hub.root() }));
    let deadline = Instant::now() + Duration::from_secs(10);
    while !hub.exclude().ends_with("/.dev/\n") {
        assert!(Instant::now() < deadline, "{}", hub.exclude());
        std::thread::sleep(Duration::from_millis(20));
    }
    // A root that is no git work tree is fine.
    let plain = hub.dir.join("plain");
    std::fs::create_dir(&plain).unwrap();
    client.call("dev/subscribe", json!({ "root": plain }));
    client.call("dev/contexts", json!({ "root": hub.root() }));
    assert_eq!(dev_lines(&hub.exclude()), 1);
}

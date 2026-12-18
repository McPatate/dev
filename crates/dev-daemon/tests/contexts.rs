//! Contexts and the PR review, against local bare repositories playing GitHub
//! (`gh/acme/widget.git` the base, `gh/alice/widget.git` a fork) and a fake `gh`
//! answering from canned JSON and recording what it was asked. The daemon's
//! data and state dirs are the fixture's own.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

mod common;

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

/// A fixture: GitHub as bare repositories, a clone of the base the user has
/// (which contexts have nothing to do with), a fake `gh` and a daemon.
struct Hub {
    dir: PathBuf,
    base: PathBuf,
    fork: PathBuf,
    clone: PathBuf,
    /// The daemon's data dir.
    data: PathBuf,
    /// Seconds between polls of the PR list and of the contexts' PRs.
    polls: (f64, f64),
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
            data: dir.join("data"),
            polls: (3600.0, 3600.0),
            answers,
            socket: dir.join("d.sock"),
            daemon: None,
            dir,
        };
        hub.git(&hub.base, &["init", "-q", "--bare"]);
        // As GitHub does: partial clones, and their fetches of a blob by id.
        for (key, value) in [
            ("uploadpack.allowFilter", "true"),
            ("uploadpack.allowAnySHA1InWant", "true"),
        ] {
            hub.git(&hub.base, &["config", key, value]);
        }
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
        hub.git(&hub.fork, &["config", "uploadpack.allowFilter", "true"]);
        hub.git(
            &hub.fork,
            &["config", "uploadpack.allowAnySHA1InWant", "true"],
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
        hub.answer(
            "repo",
            &json!({
                "nameWithOwner": "acme/widget",
                "url": hub.base,
                "sshUrl": "git@nowhere.invalid:acme/widget.git",
                "defaultBranchRef": { "name": "main" },
            }),
        );

        // Each answer is `<key>.json`; `fail-<key>` makes that call fail with its
        // text. `api -i` is a conditional GET: `<key>.etag` is the answer's ETag,
        // and a request with it gets `304`.
        let gh = format!(
            "#!/bin/sh\nd='{}'\nprintf '%s\\n' \"$*\" >> \"$d/argv\"\n\
             case \"$*\" in *'--input -'*) {{ cat; echo; }} >> \"$d/stdin\" ;; esac\n\
             if [ -f \"$d/fail\" ]; then cat \"$d/fail\" >&2; exit \"$(cat \"$d/fail-code\")\"; fi\n\
             case \"$*\" in\n\
             'config get '*) echo https; exit 0 ;;\n\
             'api -i '*)\n\
               case \"$*\" in *'/comments'*) k=pull-comments ;; *'pulls?head='*) k=pulls-head ;; *) k=pull ;; esac\n\
               e=$(cat \"$d/$k.etag\" 2>/dev/null)\n\
               case \"$*\" in *\"If-None-Match: $e\") printf 'HTTP/2.0 304 Not Modified\\n\\n'; echo 'gh: HTTP 304' >&2; exit 1 ;; esac\n\
               printf 'HTTP/2.0 200 OK\\nEtag: %s\\n\\n' \"$e\"; cat \"$d/$k.json\"; exit 0 ;;\n\
             esac\n\
             case \"$*\" in\n\
             'repo view '*) k=repo ;;\n\
             'pr view --json number') k=current ;;\n\
             'pr view '*statusCheckRollup*) k=checks ;;\n\
             'pr view '*) k=\"view-$3\" ;;\n\
             'api repos/'*'/actions/jobs/'*) k=job ;;\n\
             'api repos/'*'/pulls/'*' --jq .stack') k=stack ;;\n\
             'api repos/'*'/stacks/'*) k=stack-prs ;;\n\
             'api repos/'*'/actions/runs?'*) k=awaiting ;;\n\
             'api --method POST '*'/approve') k=ready ;;\n\
             'run view --job '*) k=joblog ;;\n\
             *'viewerViewedState'*) k=viewed-files ;;\n\
             *diffHunk*) k=conversation ;;\n\
             *'FileAsViewed('*) k=ticked ;;\n\
             *'search(query'*) k=search ;;\n\
             *'-f threads=t1'*) k=threads-2 ;;\n\
             *reviewThreads*) k=threads ;;\n\
             *'node(id:'*) k=comments-2 ;;\n\
             'pr ready '*) k=ready ;;\n\
             'pr merge '*) k=ready ;;\n\
             'api --method PUT '*'/merge-async '*) k=merge-async ;;\n\
             'api repos/'*'/merge-async/'*) k=merge-result ;;\n\
             'run rerun '*) k=ready ;;\n\
             'api repos/{{owner}}/{{repo}}') k=settings ;;\n\
             *'ReviewThread(input'*) k=resolve ;;\n\
             'api graphql --input -') k=replies ;;\n\
             'api --method POST '*'/events --input -') k=submitted ;;\n\
             'api --method POST repos/'*'/pulls --input -') k=created ;;\n\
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
            .env("DEV_DATA_DIR", &self.data)
            .env("DEV_CONFIG", self.dir.join("config.toml"))
            .env("DEV_PRS_POLL_SECS", self.polls.0.to_string())
            .env("DEV_PR_POLL_SECS", self.polls.1.to_string())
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
        self.data.join(format!("worktrees/acme/widget/pr-{number}"))
    }

    /// The daemon's clone of `acme/widget`.
    fn bare(&self) -> PathBuf {
        self.data.join("repos/acme/widget")
    }

    fn open(&self, client: &mut Client, number: u64) -> PathBuf {
        let opened = client.call(
            "dev/context/open",
            json!({ "repo": "acme/widget", "number": number }),
        );
        PathBuf::from(opened["path"].as_str().unwrap())
    }

    fn config(&self, key: &str) -> String {
        self.git(&self.bare(), &["config", "--get", key])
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

/// A PR as GitHub's search gives it.
fn found(repo: &str, number: u64, title: &str, author: &str, updated: &str) -> Value {
    json!({
        "number": number,
        "title": title,
        "isDraft": number == 3,
        "headRefName": format!("branch-{number}"),
        "baseRefName": "main",
        "updatedAt": updated,
        "url": format!("https://github.com/{repo}/pull/{number}"),
        "author": { "login": author },
        "repository": { "nameWithOwner": repo },
    })
}

fn search(authored: Vec<Value>, requested: Vec<Value>, assigned: Vec<Value>) -> Value {
    let found = |nodes: Vec<Value>| json!({ "issueCount": nodes.len(), "nodes": nodes });
    json!({ "data": {
        "authored": found(authored),
        "review_requested": found(requested),
        "assigned": found(assigned),
    } })
}

#[test]
fn prs_are_listed_across_github_from_a_cache() {
    let hub = Hub::new("ctx-prs");
    let mut client = hub.client();
    hub.answer(
        "search",
        &search(
            vec![
                found("acme/widget", 1, "Feature", "me", "2026-12-01T10:00:00Z"),
                found("acme/widget", 3, "Draft", "me", "2026-11-01T10:00:00Z"),
            ],
            vec![
                found("bob/gadget", 2, "Patch", "bob", "2026-12-05T10:00:00Z"),
                found("acme/widget", 3, "Draft", "me", "2026-11-01T10:00:00Z"),
            ],
            vec![found(
                "acme/widget",
                3,
                "Draft",
                "me",
                "2026-11-01T10:00:00Z",
            )],
        ),
    );
    hub.open(&mut client, 1);
    let before = hub.asked().len();
    // No root: which folder the editor is in has nothing to do with it.
    let prs = client.call("dev/prs", json!({}));
    let summary: Vec<(String, u64, Value, bool)> = prs["prs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|pr| {
            (
                pr["repo"].as_str().unwrap().to_owned(),
                pr["number"].as_u64().unwrap(),
                pr["roles"].clone(),
                pr["draft"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        [
            (
                "bob/gadget".to_owned(),
                2,
                json!(["review_requested"]),
                false
            ),
            ("acme/widget".to_owned(), 1, json!(["authored"]), false),
            (
                "acme/widget".to_owned(),
                3,
                json!(["authored", "review_requested", "assigned"]),
                true
            ),
        ]
    );
    assert_eq!(
        prs["prs"][1],
        json!({
            "repo": "acme/widget",
            "number": 1,
            "title": "Feature",
            "author": "me",
            "branch": "branch-1",
            "base": "main",
            "draft": false,
            "roles": ["authored"],
            "updated": "2026-12-01T10:00:00Z",
            "url": "https://github.com/acme/widget/pull/1",
            "context": hub.context(1),
            "tree": hub.context(1),
            "workspace": hub.context(1),
        })
    );
    assert!(prs["prs"][0].get("context").is_none());
    assert!(prs["fetched"].as_u64().unwrap() > 0);
    let asked = hub.asked()[before..].to_vec();
    assert_eq!(asked.len(), 1, "{asked:#?}");
    assert!(
        asked[0].starts_with("api graphql -f query=query { authored: search(query: \"is:pr is:open archived:false author:@me"),
        "{}",
        asked[0]
    );

    // From the cache, the contexts as they are now; refreshed, fetched again.
    let three = client.call(
        "dev/context/open",
        json!({ "ref": "https://github.com/acme/widget/pull/3" }),
    );
    // Opening a context asks GitHub about its PR, then and from the poll: only
    // the searches count.
    let searches = || {
        hub.asked()
            .iter()
            .filter(|asked| asked.contains("authored: search("))
            .count()
    };
    let searched = searches();
    let prs = client.call("dev/prs", json!({}));
    assert_eq!(prs["prs"][2]["context"], three["path"]);
    assert_eq!(searches(), searched);
    client.call("dev/prs", json!({ "refresh": true }));
    assert_eq!(searches(), searched + 1);
}

#[test]
fn contexts_follow_their_pr_for_pull_and_push() {
    let hub = Hub::new("ctx-open");
    let mut client = hub.client();
    let exclude = std::fs::read_to_string(hub.clone.join(".git/info/exclude")).unwrap();

    // Same repository. The first context clones the repository.
    let one = hub.open(&mut client, 1);
    assert_eq!(one, hub.context(1));
    let mut asked = hub.asked();
    asked.sort();
    assert_eq!(
        asked,
        [
            "config get git_protocol -h github.com",
            "pr view 1 --json headRefName,headRepository,headRepositoryOwner,isCrossRepository,maintainerCanModify,baseRefName,state,isDraft",
            "repo view acme/widget --json nameWithOwner,url,sshUrl,defaultBranchRef",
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

    // Opened again, it is there already: no network, whichever way it is named.
    assert_eq!(hub.open(&mut client, 1), one);
    for reference in [
        "acme/widget#1",
        "ACME/Widget#1",
        "https://github.com/acme/widget/pull/1/files",
    ] {
        let opened = client.call("dev/context/open", json!({ "ref": reference }));
        assert_eq!(opened["path"], json!(one));
    }
    assert_eq!(hub.asked().len(), 3);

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
        &hub.bare(),
        &["rev-parse", "--verify", "refs/remotes/origin/main"],
    );

    // The list: what is on disk, with its state.
    std::fs::write(one.join("lib.txt"), "dirty\n").unwrap();
    std::fs::write(two.join("unpushed.txt"), "x\n").unwrap();
    hub.commit(&two, "Me", "unpushed");
    let contexts = client.call("dev/contexts", json!({}));
    let pr = |number: u64, path: &Path, branch: &str, dirty: bool, ahead: u64| {
        json!({
            "kind": "pr", "path": path, "repo": "acme/widget", "number": number,
            "branch": branch, "base": "main", "dirty": dirty, "ahead": ahead, "behind": 0,
        })
    };
    assert_eq!(
        contexts,
        json!({
            "contexts": [
                pr(1, &one, "feature", true, 0),
                pr(2, &two, "patch", false, 1),
                pr(3, &three, "alice/main", false, 0),
            ],
        })
    );
    assert_eq!(hub.asked().len(), 5);

    // The user's own clone is not touched.
    assert!(!hub.clone.join(".dev").exists());
    assert_eq!(
        std::fs::read_to_string(hub.clone.join(".git/info/exclude")).unwrap(),
        exclude
    );
    assert_eq!(
        hub.git(&hub.clone, &["worktree", "list"]).lines().count(),
        1
    );
}

#[test]
fn the_commits_github_rewrote_in_a_stack_are_signed_again_and_pushed() {
    let hub = Hub::new("ctx-resign");
    let mut client = hub.client();
    let one = hub.open(&mut client, 1);
    let root = one.to_str().unwrap().to_owned();
    // `feature` (#1), and `feature-top` (#9) one commit above it, as GitHub left them.
    let seed = hub.dir.join("seed");
    let base_url = hub.base.to_str().unwrap().to_owned();
    hub.git(&seed, &["checkout", "-q", "-B", "feature-top", "feature"]);
    std::fs::write(seed.join("top.txt"), "top\n").unwrap();
    hub.commit(&seed, "Carol", "the top\n\nWith a body.");
    hub.git(&seed, &["push", "-q", &base_url, "feature-top"]);
    let in_stack = |number: u64, branch: &str| {
        json!({ "number": number, "title": branch, "state": "open", "draft": false,
                "merged_at": null, "head": { "ref": branch } })
    };
    hub.answer("stack", &json!({ "number": 38, "position": 1, "size": 2 }));
    hub.answer(
        "stack-prs",
        &json!({ "number": 38, "base": { "ref": "main" },
                 "pull_requests": [in_stack(1, "feature"), in_stack(9, "feature-top")] }),
    );
    let global = |key: &str, value: &str| {
        hub.git(&hub.dir, &["config", "--global", key, value]);
    };
    let there =
        |format: &str, rev: &str| hub.git(&hub.base, &["log", &format!("--format={format}"), rev]);

    // The user's git signs nothing: nothing is to sign.
    let off = client.call("dev/pr/resign", json!({ "root": root, "confirm": true }));
    assert_eq!(off, json!({ "state": "off" }));

    // It signs, with an ssh key: first what it would do, then done once confirmed.
    let key = hub.dir.join("signing");
    let made = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&key)
        .status()
        .unwrap();
    assert!(made.success());
    global("commit.gpgsign", "true");
    global("gpg.format", "ssh");
    global(
        "user.signingkey",
        key.with_extension("pub").to_str().unwrap(),
    );
    let before = there("%T %an %s", "feature-top");
    let old_top = there("%H", "feature-top");
    let plan = client.call("dev/pr/resign", json!({ "root": root }));
    assert_eq!(
        plan,
        json!({ "state": "plan", "commits": 3, "branches": [
            { "number": 1, "branch": "feature" },
            { "number": 9, "branch": "feature-top" },
        ] })
    );
    assert_eq!(there("%H", "feature-top"), old_top, "nothing pushed yet");
    let done = client.call("dev/pr/resign", json!({ "root": root, "confirm": true }));
    assert_eq!(
        (&done["state"], &done["commits"]),
        (&json!("resigned"), &json!(3)),
        "{done}"
    );
    // The same trees, authors and messages, each commit signed, one above the other.
    assert_eq!(there("%T %an %s", "feature-top"), before);
    assert_ne!(there("%H", "feature-top"), old_top);
    assert_eq!(there("%b", "feature-top^!").trim(), "With a body.");
    for rev in ["main..feature", "main..feature-top"] {
        for commit in there("%H", rev).lines() {
            let raw = hub.git(&hub.base, &["cat-file", "commit", commit]);
            assert!(raw.contains("\ngpgsig "), "{raw}");
        }
    }
    assert_eq!(
        there("%H", "feature^!"),
        there("%H", "feature-top~1^!"),
        "the lower branch is under the upper one"
    );
    assert_eq!(there("%H", "main..feature-top").lines().count(), 3);
    // Signed by the user, they are left alone from then on.
    let again = client.call("dev/pr/resign", json!({ "root": root, "confirm": true }));
    assert_eq!(again, json!({ "state": "signed" }));
    global("commit.gpgsign", "false");
}

#[test]
fn a_branch_changed_in_a_stack_is_pushed_with_those_above_it_made_again_on_it() {
    let hub = Hub::new("ctx-restack");
    let mut client = hub.client();
    let one = hub.open(&mut client, 1);
    let root = one.to_str().unwrap().to_owned();
    // `feature` (#1), and `feature-top` (#9) one commit above it.
    let seed = hub.dir.join("seed");
    let base_url = hub.base.to_str().unwrap().to_owned();
    hub.git(&seed, &["checkout", "-q", "-B", "feature-top", "feature"]);
    std::fs::write(seed.join("top.txt"), "top\n").unwrap();
    hub.commit(&seed, "Carol", "the top\n\nWith a body.");
    hub.git(&seed, &["push", "-q", &base_url, "feature-top"]);
    let in_stack = |number: u64, branch: &str| {
        json!({ "number": number, "title": branch, "state": "open", "draft": false,
                "merged_at": null, "head": { "ref": branch } })
    };
    hub.answer("stack", &json!({ "number": 38, "position": 1, "size": 2 }));
    hub.answer(
        "stack-prs",
        &json!({ "number": 38, "base": { "ref": "main" },
                 "pull_requests": [in_stack(1, "feature"), in_stack(9, "feature-top")] }),
    );
    let there =
        |format: &str, rev: &str| hub.git(&hub.base, &["log", &format!("--format={format}"), rev]);

    // Nothing new here: nothing to do.
    let current = client.call("dev/stack/restack", json!({ "root": root }));
    assert_eq!(current, json!({ "state": "current" }));

    // A tree of a workspace on the upper branch, with a change not committed.
    let nine = found(
        "acme/widget",
        9,
        "feature-top",
        "me",
        "2026-12-01T10:00:00Z",
    );
    hub.answer("search", &search(vec![nine], vec![], vec![]));
    let made = client.call(
        "dev/workspace/create",
        json!({ "name": "w", "repo": "acme/widget", "branch": "feature-top" }),
    );
    let upper = PathBuf::from(made["trees"][0]["path"].as_str().unwrap());
    let mut view: Value =
        serde_json::from_str(&std::fs::read_to_string(hub.answers.join("view-1.json")).unwrap())
            .unwrap();
    view["headRefName"] = "feature-top".into();
    hub.answer("view-9", &view);
    hub.git(
        &hub.base,
        &["update-ref", "refs/pull/9/head", "feature-top"],
    );
    let upper_was = hub.git(&upper, &["rev-parse", "HEAD"]);
    std::fs::write(upper.join("top.txt"), "being edited\n").unwrap();

    // A commit on the lower branch: pushed, the upper one made again on it.
    std::fs::write(one.join("fix.txt"), "a fix\n").unwrap();
    hub.git(&one, &["add", "fix.txt"]);
    hub.commit(&one, "Me", "a fix");
    let here = hub.git(&one, &["rev-parse", "HEAD"]);
    let done = client.call("dev/stack/restack", json!({ "root": root }));
    assert_eq!(done["state"], "restacked", "{done}");
    assert_eq!(
        done["branches"],
        json!([{ "number": 1, "branch": "feature" }, { "number": 9, "branch": "feature-top" }])
    );
    // The tree with the change is left as it was, and named with why.
    let skipped = done["skipped"].as_array().unwrap();
    assert_eq!(skipped.len(), 1, "{done}");
    assert_eq!(
        (&skipped[0]["path"], &skipped[0]["branch"]),
        (&json!(upper), &json!("feature-top"))
    );
    let why = skipped[0]["why"].as_str().unwrap();
    assert!(why.contains("uncommitted changes"), "{why}");
    assert_eq!(hub.git(&upper, &["rev-parse", "HEAD"]), upper_was);
    assert_eq!(there("%H", "feature^!"), here);
    assert_eq!(
        there("%H", "feature-top~1^!"),
        here,
        "the upper branch is on it"
    );
    assert_eq!(there("%an %s", "feature-top^!").trim(), "Carol the top");
    assert_eq!(there("%b", "feature-top^!").trim(), "With a body.");
    let files = hub.git(&hub.base, &["ls-tree", "--name-only", "feature-top"]);
    assert!(
        files.contains("fix.txt") && files.contains("top.txt"),
        "{files}"
    );

    // Without the change, the tree follows what was pushed.
    hub.git(&upper, &["checkout", "-q", "top.txt"]);
    hub.git(
        &hub.base,
        &["update-ref", "refs/pull/9/head", "feature-top"],
    );
    let synced = client.call(
        "dev/pr/sync",
        json!({ "root": upper, "number": 9, "repo": "acme/widget" }),
    );
    assert_eq!(synced["state"], "reset", "{synced}");
    assert_eq!(
        hub.git(&upper, &["rev-parse", "HEAD"]),
        there("%H", "feature-top^!")
    );

    // A commit the upper branch does not apply on: nothing is pushed.
    let top = there("%H", "feature-top^!");
    std::fs::write(one.join("top.txt"), "another top\n").unwrap();
    hub.git(&one, &["add", "top.txt"]);
    hub.commit(&one, "Me", "in the way");
    let conflict = client.call("dev/stack/restack", json!({ "root": root }));
    assert_eq!(
        (&conflict["state"], &conflict["branch"], &conflict["commit"]),
        (
            &json!("conflict"),
            &json!("feature-top"),
            &json!(top.trim())
        )
    );
    assert_eq!(there("%H", "feature^!"), here, "nor the lower branch");
    assert_eq!(there("%H", "feature-top^!"), top);

    // Uncommitted changes: what is committed is what a restack pushes.
    std::fs::write(one.join("fix.txt"), "not committed\n").unwrap();
    let error = client.error("dev/stack/restack", json!({ "root": root }));
    assert!(error.contains("uncommitted changes"), "{error}");
}

#[test]
fn a_clone_made_blobless_is_made_whole_when_the_daemon_starts() {
    let mut hub = Hub::new("ctx-whole");
    let old = hub.data.join("repos/acme/old");
    std::fs::create_dir_all(&old).unwrap();
    hub.git(&old, &["init", "-q", "--bare"]);
    hub.git(
        &old,
        &["remote", "add", "origin", hub.base.to_str().unwrap()],
    );
    let fetch = [
        "fetch",
        "-q",
        "--filter=blob:none",
        "--no-tags",
        "origin",
        "+refs/heads/main:refs/remotes/origin/main",
    ];
    hub.git(&old, &fetch);
    let missing = |hub: &Hub| {
        let listed = ["rev-list", "--objects", "--all", "--missing=print"];
        hub.git(&old, &listed)
            .lines()
            .filter(|line| line.starts_with('?'))
            .count()
    };
    assert!(missing(&hub) > 0);
    let path = std::env::var("PATH").unwrap();
    hub.restart(&path);
    let config = || std::fs::read_to_string(old.join("config")).unwrap();
    let started = std::time::Instant::now();
    while config().contains("promisor") {
        assert!(started.elapsed().as_secs() < 20, "{}", config());
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert_eq!(missing(&hub), 0);
}

#[test]
fn the_clone_is_bare_and_whole_and_tells_how_it_goes() {
    let hub = Hub::new("ctx-clone");
    let mut client = hub.client();
    let id = client.send(
        "dev/context/open",
        json!({ "repo": "acme/widget", "number": 1 }),
    );
    let mut progress = Vec::new();
    let opened = loop {
        let message = client.read();
        if message["id"] == id {
            break message;
        }
        assert_eq!(message["method"], "dev/clone/progress", "{message}");
        progress.push(message["params"].clone());
    };
    assert!(opened.get("error").is_none(), "{opened}");
    assert_eq!(
        progress.last().unwrap(),
        &json!({ "repo": "acme/widget", "done": true })
    );
    assert!(
        progress[..progress.len() - 1]
            .iter()
            .all(|p| p["repo"] == "acme/widget" && p["phase"].is_string() && p["percent"].is_u64()),
        "{progress:#?}"
    );
    assert_eq!(hub.config("core.bare"), "true");
    let config = std::fs::read_to_string(hub.bare().join("config")).unwrap();
    assert!(!config.contains("promisor"), "{config}");
    assert_eq!(
        hub.git(&hub.bare(), &["symbolic-ref", "refs/remotes/origin/HEAD"]),
        "refs/remotes/origin/main\n"
    );
    // All of main is there, for a blame to read without a fetch.
    let missing = |hub: &Hub| {
        hub.git(
            &hub.bare(),
            &[
                "rev-list",
                "--objects",
                "--missing=print",
                "refs/remotes/origin/main",
            ],
        )
        .lines()
        .filter(|line| line.starts_with('?'))
        .count()
    };
    assert_eq!(missing(&hub), 0);
    let one = hub.context(1);
    let review = client.call("dev/pr/review", json!({ "root": one }));
    assert_eq!(files(&review), ["A feature.txt 1", "M lib.txt 1"]);
    let lib = client.call(
        "dev/pr/reviewFile",
        json!({ "root": one, "path": "lib.txt" }),
    );
    assert_eq!(lib["before"], LIB);
    // A second context needs no clone, and says nothing of one.
    let id = client.send(
        "dev/context/open",
        json!({ "repo": "acme/widget", "number": 2 }),
    );
    let message = client.read();
    assert_eq!(message["id"], id, "{message}");
    // Nothing half made is left from a clone that failed.
    hub.answer(
        "repo",
        &json!({
            "nameWithOwner": "acme/gone",
            "url": hub.dir.join("gh/acme/gone.git"),
            "sshUrl": "",
            "defaultBranchRef": { "name": "main" },
        }),
    );
    hub.answer(
        "view-7",
        &json!({
            "headRefName": "x", "headRepository": { "name": "gone" },
            "headRepositoryOwner": { "login": "acme" }, "isCrossRepository": false,
            "maintainerCanModify": false, "baseRefName": "main",
        }),
    );
    let error = client.error(
        "dev/context/open",
        json!({ "repo": "acme/gone", "number": 7 }),
    );
    assert!(
        error.starts_with("cannot clone acme/gone: git fetch failed"),
        "{error}"
    );
    let owner: Vec<_> = std::fs::read_dir(hub.data.join("repos/acme"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(owner, ["widget"]);
}

#[test]
fn removal_keeps_work_unless_forced_and_sweep_takes_finished_prs() {
    let hub = Hub::new("ctx-remove");
    let mut client = hub.client();
    let one = hub.open(&mut client, 1);
    let two = hub.open(&mut client, 2);
    let three = hub.open(&mut client, 3);
    let remove = |path: &Path| json!({ "root": path });

    std::fs::write(one.join("scratch.txt"), "x\n").unwrap();
    let error = client.error("dev/context/remove", remove(&one));
    assert_eq!(
        error,
        format!(
            "the context at {} is kept: it has uncommitted changes; remove it with force to lose that",
            one.display()
        )
    );
    hub.commit(&one, "Me", "local only");
    let error = client.error("dev/context/remove", remove(&one));
    assert!(
        error.contains("it has 1 commit not pushed to origin/feature"),
        "{error}"
    );
    client.call("dev/context/remove", json!({ "root": one, "force": true }));
    assert!(!one.exists());
    // The branch it made goes with it; the PR's own refs stay.
    assert!(
        hub.git(&hub.bare(), &["branch", "--list", "feature"])
            .is_empty()
    );
    hub.git(
        &hub.bare(),
        &["rev-parse", "--verify", "refs/remotes/origin/feature"],
    );
    let error = client.error("dev/context/remove", remove(&one));
    assert_eq!(error, format!("there is no context at {}", one.display()));
    let error = client.error("dev/context/remove", remove(&hub.clone));
    assert_eq!(
        error,
        format!("there is no context at {}", hub.clone.display())
    );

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
    let swept = client.call("dev/context/sweep", json!({}));
    let entry =
        |number: u64, path: &Path| json!({ "repo": "acme/widget", "number": number, "path": path });
    let kept = |number: u64, path: &Path, reason: &str| {
        let mut entry = entry(number, path);
        entry["reason"] = reason.into();
        entry
    };
    assert_eq!(
        swept,
        json!({
            "removed": [entry(1, &one)],
            "kept": [kept(2, &two, "it has uncommitted changes"), kept(3, &three, "open")],
        })
    );
    assert!(!one.exists() && two.exists() && three.exists());
    let asked = hub.asked();
    let query = asked.last().unwrap();
    assert!(
        query.starts_with("api graphql -F owner=acme -F name=widget -f query=query("),
        "{query}"
    );
    for number in 1..=3 {
        assert!(query.contains(&format!(
            "pr{number}: pullRequest(number: {number}) {{ state isDraft headRefOid }}"
        )));
    }

    // #3's setup is taken back: the refspec it added to origin and its ref.
    client.call("dev/context/remove", remove(&three));
    let fetch = hub.git(&hub.bare(), &["config", "--get-all", "remote.origin.fetch"]);
    assert_eq!(fetch, "+refs/heads/*:refs/remotes/origin/*\n");
    assert!(
        hub.git(&hub.bare(), &["branch", "--list", "alice/main"])
            .is_empty()
    );
    // The fork remote it added goes once no branch uses it.
    client.call("dev/context/remove", json!({ "root": two, "force": true }));
    assert!(
        hub.git(&hub.bare(), &["remote"])
            .lines()
            .all(|r| r != "alice")
    );
    assert_eq!(
        hub.git(&hub.bare(), &["worktree", "list", "--porcelain"])
            .matches("worktree ")
            .count(),
        1
    );
    assert_eq!(
        client.call("dev/contexts", json!({})),
        json!({ "contexts": [] })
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
    let refs = |dir: &Path| hub.git(dir, &["for-each-ref", "--format=%(refname)", "refs/dev/"]);
    let (main, contexts) = (refs(&hub.clone), refs(&hub.bare()));
    assert!(
        main.contains("refs/dev/changes\n") && !main.contains("worktrees"),
        "{main}"
    );
    assert!(
        contexts.contains("refs/dev/worktrees/pr-1/changes\n"),
        "{contexts}"
    );
    assert!(!contexts.contains("refs/dev/changes"), "{contexts}");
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
fn the_pr_review_follows_a_branch_that_landed() {
    let hub = Hub::new("ctx-review-landed");
    let mut client = hub.client();
    let one = hub.open(&mut client, 1);
    let root = one.to_str().unwrap().to_owned();
    let review = client.call("dev/pr/review", json!({ "root": root }));
    assert_eq!(files(&review), ["A feature.txt 1", "M lib.txt 1"]);

    // The branch lands: the merge base is its head, and nothing is left to view.
    hub.git(
        &one,
        &["push", "-q", hub.base.to_str().unwrap(), "HEAD:main"],
    );
    hub.git(&one, &["fetch", "-q"]);
    let head = hub.git(&one, &["rev-parse", "HEAD"]).trim().to_owned();
    let review = client.call("dev/pr/review", json!({ "root": root }));
    assert_eq!(review["base"], head);
    assert_eq!(files(&review), Vec::<String>::new());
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
    // Viewed or not, a file is still had as it is at the base, for its whole diff.
    let base = |client: &mut Client, path: &str| {
        client.call("dev/pr/baseFile", json!({ "root": root, "path": path }))
    };
    assert_eq!(base(&mut client, "lib.txt"), json!({ "base": LIB }));
    assert_eq!(base(&mut client, "feature.txt"), json!({ "base": null }));
    let review = client.call("dev/pr/review", json!({ "root": root }));
    assert_eq!(files(&review), ["M lib.txt 2"]);
    assert_eq!(review["viewed"], json!(["feature.txt"]));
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
        ("dev/prs", json!({})),
        (
            "dev/context/open",
            json!({ "repo": "acme/widget", "number": 1 }),
        ),
        (
            "dev/context/open",
            json!({ "repo": "acme/widget", "branch": "topic" }),
        ),
    ] {
        assert_eq!(
            client.error(method, params),
            "gh is not logged in to GitHub: run `gh auth login`"
        );
    }
    assert!(!hub.context(1).exists());
    assert!(!hub.data.join("repos").exists());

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
        client.error("dev/prs", json!({})),
        "the GitHub CLI `gh` is not installed: install it (https://cli.github.com), then run `gh auth login`"
    );
    // What needs no network works without it.
    client.call("dev/contexts", json!({}));
    client.call("dev/review", json!({ "root": root }));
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

    // The main clone's PR is its branch's, which gh looks up: a clone of
    // GitHub's, as its remote says.
    let github = "https://github.com/acme/widget.git";
    hub.git(&hub.clone, &["remote", "set-url", "origin", github]);
    hub.answer("current", &json!({ "number": 1 }));
    let main = client.call("dev/pr/threads", json!({ "root": hub.root() }));
    assert_eq!(main["threads"], threads["threads"]);
    assert_eq!(hub.asked()[before + 6], "pr view --json number");
}

#[test]
fn files_viewed_in_the_pr_review_are_taken_back_across_a_restart() {
    let mut hub = Hub::new("ctx-unview");
    let mut client = hub.client();
    let one = hub.open(&mut client, 1);
    let root = one.to_str().unwrap().to_owned();
    let all = client.call("dev/pr/review", json!({ "root": root }));
    let listed = files(&all);
    assert_eq!(listed, ["A feature.txt 1", "M lib.txt 1"]);
    let left = client.call("dev/pr/approve", json!({ "root": root, "all": true }));
    assert_eq!(left, json!({ "hunks": 0, "files": 0 }));

    let path = hub.gh_path();
    hub.restart(&path);
    let mut client = hub.client();
    let paths = json!(["feature.txt", "nope.txt", "feature.txt"]);
    let left = client.call("dev/pr/unapprove", json!({ "root": root, "files": paths }));
    assert_eq!(
        left,
        json!({
            "hunks": 1, "files": 1, "unapproved": ["feature.txt"],
            "unchanged": [{ "path": "nope.txt", "why": "not_viewed" }],
        })
    );
    let review = client.call("dev/pr/review", json!({ "root": root }));
    assert_eq!(files(&review), ["A feature.txt 1"]);
    let both = json!(["feature.txt", "lib.txt"]);
    let left = client.call("dev/pr/unapprove", json!({ "root": root, "files": both }));
    assert_eq!(
        (&left["unapproved"], &left["unchanged"], &left["files"]),
        (
            &json!(["lib.txt"]),
            &json!([{ "path": "feature.txt", "why": "not_viewed" }]),
            &json!(2)
        )
    );
    let review = client.call("dev/pr/review", json!({ "root": root }));
    assert_eq!(files(&review), listed);
    let error = client.error(
        "dev/pr/unapprove",
        json!({ "root": root, "files": ["../x"] }),
    );
    assert!(error.contains("relative"), "{error}");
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

    // One comment or one reply goes out on its own, once confirmed; the rest
    // of the pending review stays.
    let stays = comment(&mut client, json!({ "path": "lib.txt", "line": 2 }));
    let line = comment(
        &mut client,
        json!({ "path": "feature.txt", "line": 2, "start_line": 1 }),
    );
    let reply = client.call(
        "dev/pr/reply",
        json!({ "root": root, "thread": "T1", "body": "Now" }),
    );
    let asked = hub.asked().len();
    let error = client.error(
        "dev/pr/send",
        json!({ "root": root, "id": line["result"]["id"] }),
    );
    assert_eq!(
        error,
        "sending posts the comment on GitHub: ask the user, then send confirm: true"
    );
    assert_eq!(hub.asked().len(), asked);
    hub.answer(
        "draft",
        &json!({ "html_url": "https://github.com/acme/widget/pull/1#discussion_r5" }),
    );
    let inputs = hub.inputs().len();
    let sent = client.call(
        "dev/pr/send",
        json!({ "root": root, "id": line["result"]["id"], "confirm": true }),
    );
    assert_eq!(
        sent,
        json!({ "url": "https://github.com/acme/widget/pull/1#discussion_r5" })
    );
    assert_eq!(
        hub.asked()[asked],
        "api --method POST repos/{owner}/{repo}/pulls/1/comments --input -"
    );
    assert_eq!(
        hub.inputs()[inputs],
        json!({
            "commit_id": head, "path": "feature.txt", "line": 2, "side": "RIGHT",
            "start_line": 1, "start_side": "RIGHT", "body": "Why?",
        })
    );
    hub.answer(
        "replies",
        &json!({ "data": { "addPullRequestReviewThreadReply": { "comment": { "url": "https://github.com/acme/widget/pull/1#discussion_r6" } } } }),
    );
    let inputs = hub.inputs().len();
    let sent = client.call(
        "dev/pr/send",
        json!({ "root": root, "id": reply["id"], "confirm": true }),
    );
    assert_eq!(
        sent,
        json!({ "url": "https://github.com/acme/widget/pull/1#discussion_r6" })
    );
    assert_eq!(
        hub.inputs()[inputs]["variables"],
        json!({ "thread": "T1", "body": "Now" })
    );
    let left = client.call("dev/pr/pending", json!({ "root": root }));
    assert_eq!(left["comments"].as_array().unwrap().len(), 1, "{left}");
    assert_eq!(left["comments"][0]["id"], stays["result"]["id"]);
    // What GitHub refuses stays pending.
    hub.fail("draft", "gh: Unprocessable Entity (HTTP 422)");
    let error = client.error(
        "dev/pr/send",
        json!({ "root": root, "id": stays["result"]["id"], "confirm": true }),
    );
    assert!(error.starts_with("nothing was posted: "), "{error}");
    assert_eq!(client.call("dev/pr/pending", json!({ "root": root })), left);
}

#[test]
fn a_comment_goes_to_the_conversation_of_a_pr_once_confirmed() {
    let hub = Hub::new("pr-say");
    let mut client = hub.client();
    let one = hub.open(&mut client, 1);
    let root = one.to_str().unwrap().to_owned();
    let asked = hub.asked().len();
    let error = client.error("dev/pr/say", json!({ "root": root, "body": "Thanks" }));
    assert_eq!(
        error,
        "a comment is posted on GitHub: ask the user, then send confirm: true"
    );
    client.error(
        "dev/pr/say",
        json!({ "root": root, "body": " \n", "confirm": true }),
    );
    assert_eq!(hub.asked().len(), asked);
    let url = "https://github.com/acme/widget/pull/1#issuecomment-5";
    hub.answer("draft", &json!({ "html_url": url }));
    let said = client.call(
        "dev/pr/say",
        json!({ "root": root, "body": " Thanks!\n", "confirm": true }),
    );
    assert_eq!(said, json!({ "url": url }));
    assert_eq!(
        hub.asked().last().unwrap(),
        "api --method POST repos/{owner}/{repo}/issues/1/comments --input -"
    );
    assert_eq!(hub.inputs().last().unwrap(), &json!({ "body": "Thanks!" }));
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
fn a_pr_is_marked_ready_for_review_or_a_draft_again_once_confirmed() {
    let hub = Hub::new("ctx-ready");
    let mut client = hub.client();
    let one = hub.open(&mut client, 1);
    let root = one.to_str().unwrap().to_owned();
    let asked = hub.asked().len();
    let error = client.error("dev/pr/ready", json!({ "root": root, "ready": true }));
    assert!(error.contains("send confirm: true"), "{error}");
    assert_eq!(hub.asked().len(), asked);

    std::fs::write(hub.answers.join("ready.json"), "").unwrap();
    let done = client.call(
        "dev/pr/ready",
        json!({ "root": root, "ready": true, "confirm": true }),
    );
    assert_eq!(done, json!({ "draft": false, "number": 1 }));
    let done = client.call(
        "dev/pr/ready",
        json!({ "root": root, "ready": false, "confirm": true }),
    );
    assert_eq!(done, json!({ "draft": true, "number": 1 }));
    // Another PR than the context's, of a stack the tree holds: named.
    client.call(
        "dev/pr/ready",
        json!({ "root": root, "ready": true, "confirm": true, "number": 7, "repo": "acme/widget" }),
    );
    let said: Vec<String> = hub.asked()[asked..]
        .iter()
        .filter(|line| line.starts_with("pr ready"))
        .cloned()
        .collect();
    assert_eq!(said, ["pr ready 1", "pr ready 1 --undo", "pr ready 7"]);
}

#[test]
fn the_checks_of_a_pr_are_listed_and_a_job_gives_its_steps_then_its_log() {
    let hub = Hub::new("ctx-checks");
    let mut client = hub.client();
    let one = hub.open(&mut client, 1);
    let root = one.to_str().unwrap().to_owned();
    let run = |name: &str, status: &str, conclusion: &str, job: u64| {
        json!({
            "__typename": "CheckRun", "name": name, "workflowName": "CI",
            "status": status, "conclusion": conclusion,
            "detailsUrl": format!("https://github.com/acme/widget/actions/runs/9/job/{job}"),
        })
    };
    let rollup = json!({
        "isDraft": true, "reviewDecision": "REVIEW_REQUIRED", "mergeable": "MERGEABLE", "state": "OPEN",
        "statusCheckRollup": [
            run("lint", "COMPLETED", "SUCCESS", 11),
            run("test", "IN_PROGRESS", "", 12),
            run("build", "COMPLETED", "FAILURE", 13),
            { "__typename": "StatusContext", "context": "docs", "state": "SUCCESS", "targetUrl": "https://docs.example.com/1" },
        ],
    });
    std::fs::write(hub.answers.join("checks.json"), rollup.to_string()).unwrap();
    let listed = client.call("dev/pr/checks", json!({ "root": root }));
    assert_eq!(listed["draft"], true);
    assert_eq!(listed["review"], "REVIEW_REQUIRED");
    assert_eq!(listed["stack"], Value::Null, "of no stack");
    hub.answer(
        "stack",
        &json!({ "id": 7, "number": 38, "position": 2, "size": 5, "base": { "ref": "main" } }),
    );
    let stacked = client.call("dev/pr/checks", json!({ "root": root }));
    assert_eq!(
        stacked["stack"],
        json!({ "number": 38, "position": 2, "size": 5 })
    );
    // The stack whole, from the bottom, for what is asked before a merge.
    let in_stack = |number: u64, state: &str, merged: Value, draft: bool| {
        json!({ "number": number, "title": format!("PR {number}"), "state": state, "draft": draft,
                "merged_at": merged, "head": { "ref": format!("b{number}") } })
    };
    hub.answer(
        "stack-prs",
        &json!({ "number": 38, "pull_requests": [
            in_stack(4, "closed", json!("2026-01-01T00:00:00Z"), false),
            in_stack(5, "open", Value::Null, true),
            in_stack(1, "open", Value::Null, false),
        ] }),
    );
    let whole = client.call("dev/pr/stack", json!({ "root": root }));
    assert_eq!(whole["number"], 38);
    let brief: Vec<(u64, &str, bool)> = whole["prs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|pr| {
            (
                pr["number"].as_u64().unwrap(),
                pr["state"].as_str().unwrap(),
                pr["draft"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        brief,
        [(4, "merged", false), (5, "open", true), (1, "open", false)]
    );
    assert_eq!(whole["prs"][1]["branch"], "b5");
    hub.answer("stack", &Value::Null);
    assert_eq!(
        client.call("dev/pr/stack", json!({ "root": root })),
        json!({})
    );
    let brief: Vec<(String, String, Value)> = listed["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|check| {
            (
                check["name"].as_str().unwrap().to_owned(),
                check["state"].as_str().unwrap().to_owned(),
                check["job"].clone(),
            )
        })
        .collect();
    let expected = [
        ("build", "failed", json!(13)),
        ("test", "running", json!(12)),
        ("docs", "passed", Value::Null),
        ("lint", "passed", json!(11)),
    ];
    assert_eq!(brief.len(), expected.len());
    for (got, (name, state, job)) in brief.iter().zip(expected) {
        assert_eq!(
            (got.0.as_str(), got.1.as_str(), &got.2),
            (name, state, &job)
        );
    }

    // A job that runs has steps to follow, and no log yet.
    let job = json!({
        "name": "test", "status": "in_progress", "conclusion": null,
        "html_url": "https://github.com/acme/widget/actions/runs/9/job/12",
        "steps": [
            { "name": "Set up job", "status": "completed", "conclusion": "success" },
            { "name": "cargo test", "status": "in_progress", "conclusion": null },
        ],
    });
    std::fs::write(hub.answers.join("job.json"), job.to_string()).unwrap();
    let running = client.call("dev/pr/checkLog", json!({ "root": root, "job": 12 }));
    assert_eq!(running["done"], false);
    assert_eq!(running["log"], Value::Null);
    assert_eq!(
        running["steps"],
        json!([
            { "name": "Set up job", "state": "passed" },
            { "name": "cargo test", "state": "running" },
        ])
    );

    // Done and failed: the log of its failed steps, without the job's name on each line.
    let mut failed = job.clone();
    failed["status"] = "completed".into();
    failed["conclusion"] = "failure".into();
    std::fs::write(hub.answers.join("job.json"), failed.to_string()).unwrap();
    std::fs::write(
        hub.answers.join("joblog.json"),
        "test\tcargo test\t2026-12-09T20:00:00Z error[E0308]: mismatched types\ntest\tcargo test\t2026-12-09T20:00:01Z exit 101\n",
    )
    .unwrap();
    let done = client.call("dev/pr/checkLog", json!({ "root": root, "job": 12 }));
    assert_eq!(done["failed"], true);
    assert_eq!(
        done["log"],
        json!({
            "lines": [
                "cargo test\t2026-12-09T20:00:00Z error[E0308]: mismatched types",
                "cargo test\t2026-12-09T20:00:01Z exit 101",
            ],
            "cut": false,
            "failed_only": true,
        })
    );
    assert!(
        hub.asked()
            .iter()
            .any(|line| line == "run view --job 12 --log-failed")
    );
}

#[test]
fn a_pr_merges_the_way_its_repository_allows_and_its_failed_jobs_run_again() {
    let hub = Hub::new("ctx-merge");
    let mut client = hub.client();
    let one = hub.open(&mut client, 1);
    let root = one.to_str().unwrap().to_owned();
    std::fs::write(hub.answers.join("ready.json"), "").unwrap();
    let asked = hub.asked().len();
    let error = client.error("dev/pr/merge", json!({ "root": root }));
    assert!(error.contains("send confirm: true"), "{error}");
    assert_eq!(hub.asked().len(), asked);

    let settings = json!({ "allow_squash_merge": true, "allow_rebase_merge": true });
    std::fs::write(hub.answers.join("settings.json"), settings.to_string()).unwrap();
    let merged = client.call("dev/pr/merge", json!({ "root": root, "confirm": true }));
    assert_eq!(merged, json!({ "merged": true, "method": "squash" }));
    let settings = json!({ "allow_squash_merge": false, "allow_rebase_merge": true });
    std::fs::write(hub.answers.join("settings.json"), settings.to_string()).unwrap();
    let merged = client.call(
        "dev/pr/merge",
        json!({ "root": root, "confirm": true, "admin": true }),
    );
    assert_eq!(merged["method"], "rebase");

    // A PR of a stack: GitHub merges it in the background, which is waited for.
    std::fs::write(
        hub.answers.join("fail-ready"),
        "X Pull request acme/widget#1 is part of a stack and must be merged using the asynchronous merge REST API.",
    )
    .unwrap();
    let pending = json!({ "status": "pending", "details": { "message": "", "uuid": "u-1" } });
    hub.answer("merge-async", &pending);
    let done = json!({ "status": "merged", "details": { "message": "", "sha": "abc" } });
    hub.answer("merge-result", &done);
    let merged = client.call(
        "dev/pr/merge",
        json!({ "root": root, "confirm": true, "admin": true }),
    );
    assert_eq!(merged, json!({ "merged": true, "method": "rebase" }));
    let failed = json!({ "status": "failed", "details": { "message": "a check is required" } });
    hub.answer("merge-async", &failed);
    let error = client.error("dev/pr/merge", json!({ "root": root, "confirm": true }));
    assert!(error.contains("a check is required"), "{error}");
    std::fs::remove_file(hub.answers.join("fail-ready")).unwrap();
    let stacked: Vec<String> = hub
        .asked()
        .iter()
        .filter(|line| line.contains("merge-async"))
        .cloned()
        .collect();
    assert_eq!(
        stacked,
        [
            "api --method PUT repos/{owner}/{repo}/pulls/1/merge-async -f merge_method=rebase -F bypass_rules=true",
            "api repos/{owner}/{repo}/pulls/1/merge-async/u-1",
            "api --method PUT repos/{owner}/{repo}/pulls/1/merge-async -f merge_method=rebase",
        ]
    );

    let run = |conclusion: &str, run: u64, job: u64| {
        json!({
            "__typename": "CheckRun", "name": "job", "status": "COMPLETED", "conclusion": conclusion,
            "detailsUrl": format!("https://github.com/acme/widget/actions/runs/{run}/job/{job}"),
        })
    };
    let rollup = json!({ "statusCheckRollup": [
        run("FAILURE", 9, 1), run("CANCELLED", 9, 2), run("SUCCESS", 8, 3), run("CANCELLED", 7, 4),
    ] });
    std::fs::write(hub.answers.join("checks.json"), rollup.to_string()).unwrap();
    let again = client.call("dev/pr/rerun", json!({ "root": root }));
    assert_eq!(again, json!({ "runs": 2 }));
    let said: Vec<String> = hub.asked()[asked..]
        .iter()
        .filter(|line| line.starts_with("pr merge") || line.starts_with("run rerun"))
        .cloned()
        .collect();
    assert_eq!(
        said,
        [
            "pr merge 1 --squash",
            "pr merge 1 --rebase --admin",
            "pr merge 1 --rebase --admin",
            "pr merge 1 --rebase",
            "run rerun 7 --failed",
            "run rerun 9 --failed",
        ]
    );
    let passed = json!({ "statusCheckRollup": [run("SUCCESS", 8, 3)] });
    std::fs::write(hub.answers.join("checks.json"), passed.to_string()).unwrap();
    let error = client.error("dev/pr/rerun", json!({ "root": root }));
    assert!(error.contains("no job"), "{error}");
}

#[test]
fn another_branch_checked_out_in_a_pr_s_worktree_is_not_that_pr() {
    let hub = Hub::new("ctx-apart");
    let mut client = hub.client();
    let one = hub.open(&mut client, 1);
    let of = |client: &mut Client| client.call("dev/contexts", json!({}))["contexts"][0].clone();
    let before = of(&mut client);
    assert_eq!(
        (&before["kind"], &before["number"]),
        (&json!("pr"), &json!(1))
    );
    let branch = before["branch"].as_str().unwrap().to_owned();

    hub.git(&one, &["checkout", "-q", "-b", "side"]);
    let apart = of(&mut client);
    assert_eq!(apart["branch"], "side");
    assert_eq!(
        (&apart["kind"], &apart["number"]),
        (&json!("branch"), &Value::Null)
    );
    assert_eq!(apart["state"], Value::Null);

    hub.git(&one, &["checkout", "-q", &branch]);
    let back = of(&mut client);
    assert_eq!((&back["kind"], &back["number"]), (&json!("pr"), &json!(1)));
}

#[test]
fn an_agent_sees_its_workspace_adds_a_tree_for_other_work_and_opens_its_pr() {
    let hub = Hub::new("ctx-mcp");
    let mut client = hub.client();
    let made = client.call(
        "dev/workspace/create",
        json!({ "name": "w", "repo": "acme/widget", "branch": "topic" }),
    );
    let home = made["home"].as_str().unwrap().to_owned();
    let first = made["trees"][0]["path"].as_str().unwrap().to_owned();

    let mut server = Command::new(common::dev_cli())
        .arg("mcp")
        .env("DEV_ROOT", &home)
        .env("DEV_SESSION", "main")
        .env("DEV_SOCKET", &hub.socket)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = server.stdin.take().unwrap();
    let mut stdout = BufReader::new(server.stdout.take().unwrap());
    let mut tool = |name: &str, arguments: Value| {
        let call = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": name, "arguments": arguments },
        });
        writeln!(stdin, "{call}").unwrap();
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        let answer: Value = serde_json::from_str(&line).unwrap();
        let text = answer["result"]["content"][0]["text"].as_str().unwrap();
        (text.to_owned(), answer["result"]["isError"] == true)
    };

    let (shown, _) = tool("workspace", json!({}));
    assert_eq!(
        shown,
        format!(
            "workspace w ({home}):\n- {first} (your working directory): on branch topic of acme/widget"
        )
    );

    // Other work gets a tree of its own; the first stays on its branch.
    let (added, failed) = tool("add_tree", json!({ "branch": "side" }));
    assert!(!failed, "{added}");
    let w = workspace_named(&mut client, "w");
    let second = w["trees"][1]["path"].as_str().unwrap().to_owned();
    assert_eq!(
        added,
        format!("side of acme/widget is checked out in {second}: work there, with absolute paths")
    );
    assert_eq!(w["trees"][0]["branch"], "topic");
    assert_eq!(w["trees"][1]["branch"], "side");
    let (again, _) = tool("add_tree", json!({ "branch": "side" }));
    assert!(again.contains("already has side checked out"), "{again}");

    // Its PR is opened as a draft from there.
    std::fs::write(Path::new(&second).join("fix.txt"), "fix\n").unwrap();
    hub.commit(Path::new(&second), "Me", "fix");
    hub.answer(
        "created",
        &json!({ "number": 9, "html_url": "https://github.com/acme/widget/pull/9" }),
    );
    let (opened, failed) = tool("create_pr", json!({ "tree": second, "title": "Fix" }));
    assert!(!failed, "{opened}");
    assert_eq!(
        opened,
        "draft PR #9 opened: https://github.com/acme/widget/pull/9"
    );
    assert_eq!(
        hub.inputs().last().unwrap(),
        &json!({ "title": "Fix", "body": "", "head": "side", "base": "main", "draft": true })
    );
    let (shown, _) = tool("workspace", json!({}));
    assert!(
        shown.contains("on branch side of acme/widget; PR #9 (draft) is of branch side"),
        "{shown}"
    );
    let (refused, failed) = tool("create_pr", json!({ "tree": second, "title": "Fix" }));
    assert!(failed && refused.contains("PR #9 already"), "{refused}");
    drop(stdin);
    assert!(server.wait().unwrap().success());
}

#[test]
fn a_pr_follows_the_base_github_has_for_it() {
    let hub = Hub::new("ctx-retarget");
    let mut client = hub.client();
    let seven = found("acme/widget", 7, "Topic", "me", "2026-12-01T10:00:00Z");
    hub.answer("search", &search(vec![seven.clone()], vec![], vec![]));
    let made = client.call(
        "dev/workspace/create",
        json!({ "name": "w", "repo": "acme/widget", "branch": "branch-7" }),
    );
    let tree = PathBuf::from(made["trees"][0]["path"].as_str().unwrap());
    // With an editor on the workspace, as when a PR is reviewed: its PR is
    // polled apart, which says its base only when the PR changed.
    client.call("dev/subscribe", json!({ "root": made["home"] }));
    let link = |client: &mut Client| workspace_named(client, "w")["trees"][0]["stack"][0].clone();
    let recorded = |branch: &str| {
        let key = format!("branch.{branch}.gh-merge-base");
        hub.git(&tree, &["config", "--default", "", "--get", &key])
            .trim()
            .to_owned()
    };
    client.call("dev/prs", json!({ "refresh": true }));
    assert_eq!(link(&mut client)["base"], "main");
    assert_eq!(recorded("branch-7"), "main");

    // The PR under it merged: GitHub retargeted it, and its review is diffed
    // from its new base.
    let mut retargeted = seven.clone();
    retargeted["baseRefName"] = "feature".into();
    hub.answer("search", &search(vec![retargeted], vec![], vec![]));
    client.call("dev/prs", json!({ "refresh": true }));
    assert_eq!(link(&mut client)["base"], "feature");
    assert_eq!(recorded("branch-7"), "feature");
    // And stays so once the workspace is listed again.
    assert_eq!(link(&mut client)["base"], "feature");
    client.call("dev/prs", json!({}));
    assert_eq!(recorded("branch-7"), "feature");

    // A branch of a PR checked out by hand had no base recorded.
    hub.git(&tree, &["checkout", "-q", "-b", "branch-5"]);
    std::fs::write(tree.join("hand.txt"), "by hand\n").unwrap();
    hub.git(&tree, &["add", "hand.txt"]);
    hub.git(&tree, &["commit", "-q", "-m", "by hand"]);
    assert_eq!(recorded("branch-5"), "");
    let mut five = found("acme/widget", 5, "By hand", "me", "2026-12-02T10:00:00Z");
    five["baseRefName"] = "branch-7".into();
    hub.answer("search", &search(vec![five, seven], vec![], vec![]));
    // The tree is looked at, where the branch is found, then GitHub is asked.
    workspace_named(&mut client, "w");
    client.call("dev/prs", json!({ "refresh": true }));
    let stack = workspace_named(&mut client, "w")["trees"][0]["stack"].clone();
    assert_eq!(recorded("branch-5"), "branch-7", "{stack}");
}

#[test]
fn a_pr_merged_from_here_is_merged_at_once_though_the_search_still_lists_it() {
    let hub = Hub::new("ctx-merged-now");
    let mut client = hub.client();
    let seven = found("acme/widget", 7, "Topic", "me", "2026-12-01T10:00:00Z");
    hub.answer("search", &search(vec![seven], vec![], vec![]));
    let made = client.call(
        "dev/workspace/create",
        json!({ "name": "w", "repo": "acme/widget", "branch": "branch-7" }),
    );
    let root = made["trees"][0]["path"].as_str().unwrap().to_owned();
    let state =
        |client: &mut Client| workspace_named(client, "w")["trees"][0]["stack"][0]["state"].clone();
    assert_ne!(state(&mut client), "MERGED");

    std::fs::write(hub.answers.join("ready.json"), "").unwrap();
    let settings = json!({ "allow_squash_merge": true, "allow_rebase_merge": true });
    std::fs::write(hub.answers.join("settings.json"), settings.to_string()).unwrap();
    let merged =
        json!({ "data": { "repository": { "pr7": { "state": "MERGED", "isDraft": false } } } });
    hub.answer("graphql", &merged);
    let done = client.call(
        "dev/pr/merge",
        json!({ "root": root, "number": 7, "repo": "acme/widget", "confirm": true }),
    );
    assert_eq!(done["merged"], true);
    assert_eq!(state(&mut client), "MERGED");
    // The search goes on listing it for a while: it stays merged.
    client.call("dev/prs", json!({ "refresh": true }));
    assert_eq!(state(&mut client), "MERGED");
}

#[test]
fn a_merged_pr_is_told_and_leaves_the_stack_once_its_branch_is_not_checked_out() {
    let hub = Hub::new("ctx-settle");
    let mut client = hub.client();
    let seven = found("acme/widget", 7, "Topic", "me", "2026-12-01T10:00:00Z");
    hub.answer("search", &search(vec![seven], vec![], vec![]));
    let made = client.call(
        "dev/workspace/create",
        json!({ "name": "w", "repo": "acme/widget", "branch": "branch-7" }),
    );
    let tree = PathBuf::from(made["trees"][0]["path"].as_str().unwrap());
    let links = |client: &mut Client| workspace_named(client, "w")["trees"][0]["stack"].clone();
    assert_eq!(links(&mut client)[0]["pr"], 7);

    // Merged, it is no longer among the open ones: GitHub is asked what became of it.
    hub.answer("search", &search(vec![], vec![], vec![]));
    let merged =
        json!({ "data": { "repository": { "pr7": { "state": "MERGED", "isDraft": false } } } });
    hub.answer("graphql", &merged);
    client.call("dev/prs", json!({ "refresh": true }));
    let stack = links(&mut client);
    assert_eq!(
        (&stack[0]["pr"], &stack[0]["state"]),
        (&json!(7), &json!("MERGED"))
    );

    // Its branch left for another, it has nothing more to show.
    hub.git(&tree, &["checkout", "-q", "-b", "next"]);
    client.call("dev/prs", json!({ "refresh": true }));
    let stack = links(&mut client);
    let branches: Vec<&str> = stack
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|link| link["branch"].as_str())
        .collect();
    assert!(!branches.contains(&"branch-7"), "{stack}");
}

#[test]
fn the_files_viewed_follow_github_s_ticks_and_set_them() {
    let hub = Hub::new("ctx-viewed");
    let mut client = hub.client();
    let one = hub.open(&mut client, 1);
    let root = one.to_str().unwrap().to_owned();
    let review = client.call("dev/pr/review", json!({ "root": root }));
    let file = review["files"][0]["path"].as_str().unwrap().to_owned();
    let head = hub.git(&one, &["rev-parse", "HEAD"]);
    let github = |state: &str, head: &str| {
        json!({ "data": { "repository": { "pullRequest": {
            "id": "PR_1", "headRefOid": head.trim(),
            "files": { "pageInfo": { "hasNextPage": false, "endCursor": null },
                       "nodes": [{ "path": file, "viewerViewedState": state }] },
        } } } })
    };
    hub.answer("ticked", &json!({ "data": {} }));
    let ticks = |hub: &Hub, mutation: &str| {
        let wanted = format!("{mutation}(input: {{pullRequestId: \"PR_1\", path: \"{file}\"}})");
        hub.asked()
            .iter()
            .filter(|line| line.contains(&wanted))
            .count()
    };
    let wait_for = |hub: &Hub, mutation: &str, count: usize| {
        let deadline = Instant::now() + Duration::from_secs(10);
        while ticks(hub, mutation) < count {
            assert!(
                Instant::now() < deadline,
                "{mutation} was not asked: {:?}",
                hub.asked()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    };

    // Not at the head GitHub has: nothing is compared.
    hub.answer("viewed-files", &github("VIEWED", "0000"));
    let apart = client.call("dev/pr/viewed", json!({ "root": root }));
    assert_eq!(apart["synced"], false);

    // Ticked on GitHub, the file is viewed here.
    hub.answer("viewed-files", &github("VIEWED", &head));
    let pulled = client.call("dev/pr/viewed", json!({ "root": root }));
    assert_eq!(
        pulled,
        json!({ "synced": true, "marked": 0, "unmarked": 0, "pulled": 1 })
    );
    let review = client.call("dev/pr/review", json!({ "root": root }));
    assert!(
        review["files"]
            .as_array()
            .unwrap()
            .iter()
            .all(|f| f["path"] != file.as_str())
    );
    assert!(review["viewed"].as_array().unwrap().contains(&json!(file)));

    // Taken back here, it is unticked there; viewed again, ticked.
    client.call("dev/pr/unapprove", json!({ "root": root, "files": [file] }));
    wait_for(&hub, "unmarkFileAsViewed", 1);
    hub.answer("viewed-files", &github("UNVIEWED", &head));
    client.call("dev/pr/approve", json!({ "root": root, "all": true }));
    wait_for(&hub, "markFileAsViewed", 1);
    assert_eq!(ticks(&hub, "unmarkFileAsViewed"), 1);

    // Changed and pushed since it was viewed here, it is not viewed for a tick
    // GitHub has not dropped yet: the tick goes.
    std::fs::write(one.join(&file), "changed since it was viewed\n").unwrap();
    hub.commit(&one, "Me", "changed since");
    let head = hub.git(&one, &["rev-parse", "HEAD"]);
    hub.answer("viewed-files", &github("VIEWED", &head));
    let stale = client.call("dev/pr/viewed", json!({ "root": root }));
    assert_eq!(
        stale,
        json!({ "synced": true, "marked": 0, "unmarked": 1, "pulled": 0 })
    );
    let review = client.call("dev/pr/review", json!({ "root": root }));
    assert!(!review["viewed"].as_array().unwrap().contains(&json!(file)));
}

#[test]
fn removing_a_context_ends_what_the_daemon_holds_there() {
    let hub = Hub::new("ctx-release");
    let mut client = hub.client();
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
    let remove = json!({ "root": context });
    let error = client.error("dev/context/remove", remove.clone());
    assert_eq!(
        error,
        format!(
            "the context at {context} is kept: an agent turn is running in it; remove it with force to lose that"
        )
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
        format!(
            "the context at {context} is kept: it has a pending review not submitted (1 comment); remove it with force to lose that"
        )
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

    let remove = json!({ "root": one, "force": true });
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

impl Client {
    /// Reads until a notification `method` whose params satisfy `wanted`.
    fn wait_for(&mut self, method: &str, wanted: impl Fn(&Value) -> bool) -> Value {
        loop {
            let message = self.read();
            if message["method"] == method && wanted(&message["params"]) {
                return message["params"].clone();
            }
        }
    }
}

/// Whether `dir`, a repository, has `reference`.
fn has_ref(hub: &Hub, dir: &Path, reference: &str) -> bool {
    git_command(&hub.dir, dir, &["rev-parse", "--verify", "-q", reference])
        .output()
        .unwrap()
        .status
        .success()
}

#[test]
fn branch_contexts_become_prs() {
    let hub = Hub::new("ctx-branch");
    let mut client = hub.client();
    let opened = client.call(
        "dev/context/open",
        json!({ "repo": "acme/widget", "branch": "feat/new" }),
    );
    let path = hub.data.join("worktrees/acme/widget/feat%2Fnew");
    assert_eq!(
        opened,
        json!({ "kind": "branch", "path": path, "repo": "acme/widget", "branch": "feat/new", "base": "main" })
    );
    let root = path.to_str().unwrap().to_owned();
    assert_eq!(
        hub.git(&path, &["rev-parse", "HEAD"]),
        hub.git(&hub.base, &["rev-parse", "main"])
    );
    let again = client.call(
        "dev/context/open",
        json!({ "repo": "acme/widget", "branch": "feat/new" }),
    );
    assert_eq!(again, opened);

    // The GitHub review walk is against the base, before the PR exists.
    std::fs::write(path.join("new.txt"), "new\n").unwrap();
    hub.commit(&path, "Me", "new");
    let review = client.call("dev/pr/review", json!({ "root": root }));
    assert_eq!(files(&review), ["A new.txt 1"]);
    assert!(review.get("number").is_none());
    let error = client.error("dev/pr/threads", json!({ "root": root }));
    assert_eq!(
        error,
        "this context has no PR yet: create it with dev/context/createPr"
    );
    client.turn(&root, "[write lib.txt] agent\\n");
    let stored = hub.stored(&path).join("meta.json");
    assert!(stored.exists());

    // Not without confirmation, and nothing is pushed.
    let asked = hub.asked().len();
    let create = json!({ "root": root, "title": "New thing", "body": "Why" });
    let error = client.error("dev/context/createPr", create.clone());
    assert_eq!(
        error,
        "creating the PR pushes the branch and opens a draft PR on GitHub: ask the user, then send confirm: true"
    );
    assert_eq!(hub.asked().len(), asked);
    assert!(!has_ref(&hub, &hub.base, "refs/heads/feat/new"));

    let mut create = create;
    create["confirm"] = true.into();
    hub.answer(
        "created",
        &json!({ "number": 9, "html_url": "https://github.com/acme/widget/pull/9" }),
    );
    let created = client.call("dev/context/createPr", create.clone());
    assert_eq!(
        created,
        json!({ "number": 9, "url": "https://github.com/acme/widget/pull/9", "path": path })
    );
    assert_eq!(
        hub.git(&hub.base, &["rev-parse", "feat/new"]),
        hub.git(&path, &["rev-parse", "HEAD"])
    );
    assert_eq!(
        hub.asked().last().unwrap(),
        "api --method POST repos/acme/widget/pulls --input -"
    );
    assert_eq!(
        hub.inputs().last().unwrap(),
        &json!({ "title": "New thing", "body": "Why", "head": "feat/new", "base": "main", "draft": true })
    );
    // The same context, path and conversation: the PR's now.
    assert!(stored.exists());
    let contexts = client.call("dev/contexts", json!({}));
    assert_eq!(contexts["contexts"][0]["kind"], "pr");
    assert_eq!(contexts["contexts"][0]["number"], 9);
    assert_eq!(contexts["contexts"][0]["path"], json!(path));
    let asked = hub.asked().len();
    let opened = client.call("dev/context/open", json!({ "ref": "acme/widget#9" }));
    assert_eq!(opened["path"], json!(path));
    assert_eq!(hub.asked().len(), asked);
    let error = client.error("dev/context/createPr", create);
    assert_eq!(error, "this context is PR #9 already");

    // A branch pushed already starts from there; once its PR is opened, the
    // context is that PR's.
    let feature = client.call(
        "dev/context/open",
        json!({ "repo": "acme/widget", "branch": "feature" }),
    );
    let feature_path = PathBuf::from(feature["path"].as_str().unwrap());
    assert!(feature_path.join("feature.txt").exists());
    assert_eq!(hub.open(&mut client, 1), feature_path);
    let contexts = client.call("dev/contexts", json!({}));
    assert_eq!(contexts["contexts"][0]["number"], 1);
    assert_eq!(contexts["contexts"][0]["path"], json!(feature_path));

    // Names that are no branch, and requests that are no context.
    for params in [
        json!({ "repo": "acme/widget", "branch": "a..b" }),
        json!({ "repo": "../widget", "branch": "x" }),
        json!({ "repo": "acme/widget" }),
        json!({ "ref": "acme/widget" }),
    ] {
        let response = client.call_raw("dev/context/open", params.clone());
        assert!(response.get("error").is_some(), "{params}: {response}");
    }
}

#[test]
fn a_new_branch_starts_at_a_commit_of_another_host_that_came_in_a_bundle() {
    let hub = Hub::new("ctx-start");
    let mut client = hub.client();
    // Another host's tree, one commit ahead of what GitHub has.
    let there = hub.dir.join("there");
    let (base, to) = (hub.base.to_str().unwrap(), there.to_str().unwrap());
    hub.git(&hub.dir, &["clone", "-q", base, to]);
    std::fs::write(there.join("ahead.txt"), "ahead\n").unwrap();
    hub.git(&there, &["add", "ahead.txt"]);
    hub.commit(&there, "Me", "ahead");
    let head = client.call("dev/tree/head", json!({ "path": there, "bundle": true }));
    assert_eq!(head["branch"], "main");
    assert_eq!(head["ahead"], 1);
    assert_eq!(head["head"], hub.git(&there, &["rev-parse", "HEAD"]).trim());
    assert_eq!(
        head["default"], "main",
        "the default branch of its repository"
    );
    let same = hub.dir.join("same");
    hub.git(&hub.dir, &["clone", "-q", base, same.to_str().unwrap()]);
    let pushed = client.call("dev/tree/head", json!({ "path": same, "bundle": true }));
    assert_eq!(pushed["ahead"], 0);
    assert!(pushed.get("bundle").is_none(), "{pushed}");

    let target = json!({ "repo": "acme/widget", "branch": "main-there", "base": "main" });
    let mut alone = target.clone();
    alone["start"] = head["head"].clone();
    let error = client.error("dev/context/open", alone.clone());
    assert!(error.contains("is not on GitHub"), "{error}");
    let mut sent = alone;
    sent["bundle"] = head["bundle"].clone();
    let opened = client.call("dev/context/open", sent);
    assert_eq!(opened["base"], "main");
    let path = PathBuf::from(opened["path"].as_str().unwrap());
    assert_eq!(hub.git(&path, &["rev-parse", "HEAD"]).trim(), head["head"]);
    assert_eq!(
        hub.git(&path, &["config", "branch.main-there.gh-merge-base"])
            .trim(),
        "main"
    );
    let invalid = client.error(
        "dev/context/open",
        json!({ "repo": "acme/widget", "branch": "other", "start": "abc" }),
    );
    assert!(invalid.contains("full commit id"), "{invalid}");
}

#[test]
fn concurrent_opens_make_one_clone_and_one_context() {
    let hub = Hub::new("ctx-concurrent");
    let mut first = hub.client();
    let mut second = hub.client();
    let params = json!({ "repo": "acme/widget", "number": 1 });
    let ids = [
        first.send("dev/context/open", params.clone()),
        second.send("dev/context/open", params),
    ];
    let mut paths = Vec::new();
    for (client, id) in [(&mut first, ids[0]), (&mut second, ids[1])] {
        let response = loop {
            let message = client.read();
            if message["id"] == id {
                break message;
            }
        };
        assert!(response.get("error").is_none(), "{response}");
        paths.push(response["result"]["path"].clone());
    }
    assert_eq!(paths, [json!(hub.context(1)), json!(hub.context(1))]);
    let views = hub
        .asked()
        .iter()
        .filter(|asked| asked.starts_with("repo view"))
        .count();
    assert_eq!(views, 1);

    // A merged PR whose branch is gone is had from its pull ref.
    let seed = hub.dir.join("seed");
    hub.git(
        &seed,
        &[
            "push",
            "-q",
            hub.base.to_str().unwrap(),
            "feature:refs/pull/5/head",
        ],
    );
    hub.answer(
        "view-5",
        &json!({
            "headRefName": "gone", "headRepository": { "name": "widget" },
            "headRepositoryOwner": { "login": "acme" }, "isCrossRepository": false,
            "maintainerCanModify": false, "baseRefName": "main", "state": "MERGED",
        }),
    );
    let five = hub.open(&mut first, 5);
    assert!(five.join("feature.txt").exists());
    assert_eq!(hub.config("branch.gone.merge"), "refs/pull/5/head");
}

#[test]
fn contexts_list_the_folders_with_a_conversation() {
    let hub = Hub::new("ctx-local");
    let mut client = hub.client();
    let one = hub.open(&mut client, 1);
    client.turn(one.to_str().unwrap(), "[write lib.txt] agent\\n");
    client.turn(hub.root(), "[write lib.txt] agent\\n");

    // A context as they were once made, in the user's clone.
    let legacy = hub.clone.join(".dev/pr-7");
    hub.git(
        &hub.clone,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "old",
            legacy.to_str().unwrap(),
        ],
    );
    std::fs::write(
        hub.clone.join(".git/worktrees/pr-7/dev-context"),
        "branch old\n",
    )
    .unwrap();
    client.turn(legacy.to_str().unwrap(), "[write lib.txt] agent\\n");

    let contexts = client.call("dev/contexts", json!({}));
    let contexts = contexts["contexts"].as_array().unwrap();
    assert_eq!(contexts.len(), 3, "{contexts:#?}");
    assert_eq!(
        (&contexts[0]["kind"], &contexts[0]["path"]),
        (&json!("pr"), &json!(one))
    );
    let local = |entry: &Value| {
        let mut entry = entry.clone();
        entry.as_object_mut().unwrap().remove("agent");
        entry
    };
    assert_eq!(
        local(&contexts[1]),
        json!({ "kind": "local", "path": hub.clone, "turns": 1 })
    );
    assert_eq!(
        local(&contexts[2]),
        json!({ "kind": "local", "path": legacy, "turns": 1, "legacy": true })
    );
    assert!(contexts[1]["agent"].is_string());

    // Removed as a context is: its worktree, its branch, its conversation.
    let error = client.error("dev/context/remove", json!({ "root": legacy }));
    assert!(error.contains("it has uncommitted changes"), "{error}");
    client.call(
        "dev/context/remove",
        json!({ "root": legacy, "force": true }),
    );
    assert!(!legacy.exists());
    assert!(hub.git(&hub.clone, &["branch", "--list", "old"]).is_empty());
    assert!(!hub.stored(&legacy).exists());
    let contexts = client.call("dev/contexts", json!({}));
    assert_eq!(contexts["contexts"].as_array().unwrap().len(), 2);
    // Nothing of the user's clone moved.
    assert!(hub.stored(&hub.clone).join("meta.json").exists());
}

/// The `dev/contexts` entry of `path`.
fn listed_at(contexts: &Value, path: &Path) -> Value {
    contexts["contexts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["path"] == json!(path))
        .cloned()
        .unwrap_or(Value::Null)
}

#[test]
fn a_context_keeps_its_pr_state_and_editors_hear_its_changes() {
    let mut hub = Hub::new("ctx-state");
    hub.polls = (3600.0, 0.3);
    let path = hub.gh_path();
    hub.restart(&path);
    let mut watcher = hub.client();
    watcher.call("dev/watch", json!({}));
    let mut editor = hub.client();
    let mut view = serde_json::from_str::<Value>(
        &std::fs::read_to_string(hub.answers.join("view-1.json")).unwrap(),
    )
    .unwrap();
    view["state"] = "OPEN".into();
    view["isDraft"] = true.into();
    hub.answer("view-1", &view);

    // Opened: in the answer, and told to every editor without the work tree's
    // state, which takes a git run.
    let opened = editor.call(
        "dev/context/open",
        json!({ "repo": "acme/widget", "number": 1 }),
    );
    let one = hub.context(1);
    assert_eq!(
        (&opened["state"], &opened["draft"]),
        (&json!("OPEN"), &json!(true))
    );
    let told = watcher.wait_for("dev/contexts/changed", |_| true);
    assert_eq!(
        listed_at(&told, &one),
        json!({
            "kind": "pr", "path": one, "repo": "acme/widget", "branch": "feature",
            "number": 1, "base": "main", "state": "OPEN", "draft": true,
        })
    );
    let asked = hub.asked().len();
    let contexts = editor.call("dev/contexts", json!({}));
    let entry = listed_at(&contexts, &one);
    assert_eq!(
        (&entry["state"], &entry["draft"], &entry["dirty"]),
        (&json!("OPEN"), &json!(true), &json!(false))
    );
    assert_eq!(hub.asked().len(), asked, "no network");

    // Closed on GitHub: the poller tells the editor subscribed, keeps it with the
    // context, and every editor hears the contexts changed.
    hub.answer(
        "pull",
        &json!({ "head": { "sha": "a1" }, "state": "closed", "merged": false, "draft": true }),
    );
    std::fs::write(hub.answers.join("pull.etag"), "p1").unwrap();
    hub.answer("pull-comments", &json!([]));
    std::fs::write(hub.answers.join("pull-comments.etag"), "c1").unwrap();
    editor.call("dev/subscribe", json!({ "root": one }));
    let changed = editor.wait_for("dev/context/changed", |_| true);
    assert_eq!(changed["changes"], json!(["state"]));
    assert_eq!(changed["state"], "CLOSED");
    let told = watcher.wait_for("dev/contexts/changed", |_| true);
    assert_eq!(listed_at(&told, &one)["state"], "CLOSED");
    drop(editor);

    // Known across a restart, without asking GitHub.
    drop(watcher);
    hub.restart(&path);
    let asked = hub.asked().len();
    let mut editor = hub.client();
    let contexts = editor.call("dev/contexts", json!({}));
    assert_eq!(listed_at(&contexts, &one)["state"], "CLOSED");
    let opened = editor.call("dev/context/open", json!({ "ref": "acme/widget#1" }));
    assert_eq!(
        (&opened["state"], &opened["draft"]),
        (&json!("CLOSED"), &json!(true))
    );
    assert_eq!(hub.asked().len(), asked, "no network");

    // Removed by another editor: told, the context gone from the list.
    let mut watcher = hub.client();
    watcher.call("dev/watch", json!({}));
    editor.call("dev/context/remove", json!({ "root": one, "force": true }));
    let told = watcher.wait_for("dev/contexts/changed", |_| true);
    assert_eq!(listed_at(&told, &one), Value::Null);

    // A branch context: no PR state; its PR created, open and a draft.
    let topic = editor.call(
        "dev/context/open",
        json!({ "repo": "acme/widget", "branch": "topic" }),
    );
    assert!(topic.get("state").is_none() && topic.get("draft").is_none());
    let told = watcher.wait_for("dev/contexts/changed", |_| true);
    let topic_path = PathBuf::from(topic["path"].as_str().unwrap());
    assert_eq!(listed_at(&told, &topic_path)["kind"], "branch");
    hub.answer(
        "created",
        &json!({ "number": 9, "html_url": "https://github.com/acme/widget/pull/9" }),
    );
    editor.call(
        "dev/context/createPr",
        json!({ "root": topic_path, "title": "Topic", "confirm": true }),
    );
    let told = watcher.wait_for("dev/contexts/changed", |_| true);
    let entry = listed_at(&told, &topic_path);
    assert_eq!(
        (&entry["number"], &entry["state"], &entry["draft"]),
        (&json!(9), &json!("OPEN"), &json!(true))
    );
}

#[test]
fn roots_are_resolved_and_conversations_stored_unresolved_stay_reachable() {
    let mut hub = Hub::new("ctx-resolved");
    let real = hub.dir.join("real");
    std::fs::create_dir_all(&real).unwrap();
    hub.git(&real, &["init", "-q"]);
    std::fs::write(real.join("lib.txt"), LIB).unwrap();
    hub.commit(&real, "Me", "init");
    let link = hub.dir.join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let mut client = hub.client();
    client.turn(link.to_str().unwrap(), "[write lib.txt] agent\\n");
    // Under the resolved path, however the editor spelled it.
    assert!(hub.stored(&real).join("meta.json").exists());
    assert!(!hub.stored(&link).exists());

    // As a daemon that did not resolve roots stored it: under the link.
    let path = hub.gh_path();
    hub.client().call("dev/shutdown", json!({}));
    if let Some(mut daemon) = hub.daemon.take() {
        daemon.0.wait().unwrap();
    }
    std::fs::rename(hub.stored(&real), hub.stored(&link)).unwrap();
    let meta = hub.stored(&link).join("meta.json");
    let mut stored: Value = serde_json::from_slice(&std::fs::read(&meta).unwrap()).unwrap();
    stored["root"] = json!(link);
    std::fs::write(&meta, stored.to_string()).unwrap();
    hub.start(&path);

    // Listed resolved, as contexts are; reached either way; kept where it was.
    let mut client = hub.client();
    let contexts = client.call("dev/contexts", json!({}));
    let locals: Vec<&Value> = contexts["contexts"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["kind"] == "local")
        .collect();
    assert_eq!(locals.len(), 1, "{locals:#?}");
    assert_eq!(locals[0]["path"], json!(real));
    assert_eq!(locals[0]["turns"], 1);
    for root in [&link, &real] {
        let subscribed = client.call("dev/subscribe", json!({ "root": root }));
        assert_eq!(subscribed["session"]["turns"], 1, "{}", root.display());
    }
    client.turn(real.to_str().unwrap(), "[write lib.txt] again\\n");
    let stored: Value = serde_json::from_slice(&std::fs::read(&meta).unwrap()).unwrap();
    assert_eq!(
        (&stored["root"], &stored["turns"]),
        (&json!(link), &json!(2))
    );
    assert!(!hub.stored(&real).exists());
    let roots = client.call("dev/roots", json!({}));
    assert_eq!(roots["roots"][0]["root"], json!(real));
}

#[test]
fn the_poller_tells_what_changed_while_someone_listens() {
    let mut hub = Hub::new("ctx-poll");
    hub.polls = (0.3, 0.3);
    let path = hub.gh_path();
    hub.restart(&path);
    let mut lists = hub.client();
    let mut editor = hub.client();
    let one = hub.open(&mut editor, 1);
    let root = one.to_str().unwrap().to_owned();
    let pr = |sha: &str| json!({ "head": { "sha": sha }, "state": "open", "merged": false, "draft": true });
    hub.answer("pull", &pr("a1"));
    std::fs::write(hub.answers.join("pull.etag"), "p1").unwrap();
    hub.answer("pull-comments", &json!([]));
    std::fs::write(hub.answers.join("pull-comments.etag"), "c1").unwrap();
    hub.answer_threads();
    let threads = editor.call("dev/pr/threads", json!({ "root": root }));
    // Nobody listens yet: no gh.
    let quiet = hub.asked().len();
    std::thread::sleep(Duration::from_millis(900));
    assert_eq!(hub.asked().len(), quiet);

    // The list, fetched again as it goes, and told when it changed.
    let list = |title: &str| {
        search(
            vec![found("acme/widget", 1, title, "me", "2026-12-01T10:00:00Z")],
            vec![],
            vec![],
        )
    };
    hub.answer("search", &list("Feature"));
    lists.call("dev/prs", json!({}));
    hub.answer("search", &list("Feature, renamed"));
    let changed = lists.wait_for("dev/prs/changed", |params| {
        params["prs"][0]["title"] == "Feature, renamed"
    });
    assert_eq!(changed["prs"][0]["context"], json!(one));

    // The context's PR, while the editor is subscribed. The first check tells
    // what differs from what the editors know (the list said no draft); then
    // unchanged answers are 304s, and say nothing.
    editor.call("dev/subscribe", json!({ "root": root }));
    let changed = editor.wait_for("dev/context/changed", |_| true);
    assert_eq!(
        changed,
        json!({
            "root": one, "repo": "acme/widget", "number": 1, "changes": ["draft"],
            "head": "a1", "state": "OPEN", "draft": true,
        })
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while !hub
        .asked()
        .iter()
        .any(|asked| asked == "api -i repos/acme/widget/pulls/1 -H If-None-Match: p1")
    {
        assert!(Instant::now() < deadline, "{:#?}", hub.asked());
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(hub.asked().iter().any(|asked| asked
        == "api -i repos/acme/widget/pulls/1/comments?per_page=100 -H If-None-Match: c1"));
    hub.answer("pull", &pr("a2"));
    std::fs::write(hub.answers.join("pull.etag"), "p2").unwrap();
    let changed = editor.wait_for("dev/context/changed", |_| true);
    assert_eq!(
        changed,
        json!({
            "root": one, "repo": "acme/widget", "number": 1, "changes": ["head"],
            "head": "a2", "state": "OPEN", "draft": true,
        })
    );
    // New comments: the threads, which the editor fetched, are fetched again.
    let fetched = hub
        .asked()
        .iter()
        .filter(|a| a.contains("reviewThreads"))
        .count();
    std::fs::write(hub.answers.join("pull-comments.etag"), "c2").unwrap();
    let changed = editor.wait_for("dev/context/changed", |_| true);
    assert_eq!(changed["changes"], json!(["threads"]));
    assert!(
        hub.asked()
            .iter()
            .filter(|a| a.contains("reviewThreads"))
            .count()
            > fetched
    );
    assert_eq!(
        editor.call("dev/pr/threads", json!({ "root": root })),
        threads
    );

    // A branch context whose PR is opened elsewhere becomes that PR's.
    let topic = editor.call(
        "dev/context/open",
        json!({ "repo": "acme/widget", "branch": "topic" }),
    );
    hub.answer("pulls-head", &json!([]));
    std::fs::write(hub.answers.join("pulls-head.etag"), "h1").unwrap();
    editor.call("dev/subscribe", json!({ "root": topic["path"] }));
    let deadline = Instant::now() + Duration::from_secs(10);
    while !hub.asked().iter().any(|asked| {
        asked == "api -i repos/acme/widget/pulls?head=acme:topic&state=open&per_page=1 -H If-None-Match: h1"
    }) {
        assert!(Instant::now() < deadline, "{:#?}", hub.asked());
        std::thread::sleep(Duration::from_millis(50));
    }
    hub.answer(
        "pulls-head",
        &json!([{ "number": 12, "base": { "ref": "main" } }]),
    );
    std::fs::write(hub.answers.join("pulls-head.etag"), "h2").unwrap();
    let changed = editor.wait_for("dev/context/changed", |params| {
        params["root"] == topic["path"]
    });
    assert_eq!(changed["changes"], json!(["pr"]));
    assert_eq!(changed["number"], 12);
    let contexts = editor.call("dev/contexts", json!({}));
    assert_eq!(contexts["contexts"][1]["number"], 12);
    assert_eq!(contexts["contexts"][1]["path"], topic["path"]);

    // Nobody connected: nothing runs.
    drop(lists);
    drop(editor);
    std::thread::sleep(Duration::from_millis(700));
    let asked = hub.asked().len();
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(hub.asked().len(), asked, "{:#?}", &hub.asked()[asked..]);
}

/// The workspace's entry in `dev/workspaces` named `name`.
fn workspace_named(client: &mut Client, name: &str) -> Value {
    let all = client.call("dev/workspaces", json!({}));
    all["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["name"] == name)
        .cloned()
        .unwrap()
}

/// The `(branch, pr)` of each link of a tree's stack.
fn stack(tree: &Value) -> Vec<(String, Value)> {
    tree["stack"]
        .as_array()
        .unwrap()
        .iter()
        .map(|link| {
            (
                link["branch"].as_str().unwrap().to_owned(),
                link["pr"].clone(),
            )
        })
        .collect()
}

#[test]
fn a_pr_added_to_a_workspace_gets_a_tree_of_its_own_and_is_reviewed_there() {
    let hub = Hub::new("ws-stack");
    // #5 builds on #1's `feature`; #6 stands alone on `main`.
    let seed = hub.dir.join("seed");
    let base_url = hub.base.to_str().unwrap().to_owned();
    hub.git(&seed, &["checkout", "-q", "-b", "feature-2", "feature"]);
    std::fs::write(seed.join("stacked.txt"), "on top\n").unwrap();
    hub.commit(&seed, "Ada", "stack it");
    hub.git(
        &seed,
        &[
            "push",
            "-q",
            &base_url,
            "feature-2",
            "feature-2:refs/pull/5/head",
        ],
    );
    let stacked = hub.git(&seed, &["rev-parse", "HEAD"]).trim().to_owned();
    hub.git(&seed, &["checkout", "-q", "-b", "other", "main"]);
    std::fs::write(seed.join("other.txt"), "other\n").unwrap();
    hub.commit(&seed, "Bob", "other work");
    hub.git(
        &seed,
        &["push", "-q", &base_url, "other", "other:refs/pull/6/head"],
    );
    let view = |head: &str, base: &str| {
        json!({
            "headRefName": head,
            "headRepository": { "id": "R_1", "name": "widget" },
            "headRepositoryOwner": { "id": "U_1", "login": "acme" },
            "isCrossRepository": false,
            "maintainerCanModify": false,
            "baseRefName": base,
            "headRefOid": "0000000000000000000000000000000000000000",
        })
    };
    hub.answer("view-5", &view("feature-2", "feature"));
    hub.answer("view-6", &view("other", "main"));
    let mut client = hub.client();

    let created = client.call(
        "dev/workspace/create",
        json!({ "name": "widget work", "repo": "acme/widget", "number": 1 }),
    );
    let tree = PathBuf::from(created["trees"][0]["path"].as_str().unwrap());
    assert!(
        tree.ends_with("data/workspaces/widget-work/widget"),
        "{tree:?}"
    );
    assert_eq!(created["trees"][0]["kind"], "worktree");
    assert_eq!(
        stack(&created["trees"][0]),
        [("feature".to_owned(), json!(1))]
    );
    assert_eq!(created["cwd"], json!(tree));

    // A PR built on that tree's branch gets a tree of its own, at its head: the
    // first one's checkout stays.
    let added = client.call(
        "dev/workspace/addTree",
        json!({ "workspace": "widget work", "repo": "acme/widget", "number": 5 }),
    );
    assert_eq!(added["attached"], false, "{added}");
    let upper = PathBuf::from(added["tree"].as_str().unwrap());
    assert!(
        upper.ends_with("data/workspaces/widget-work/widget-2"),
        "{upper:?}"
    );
    assert_eq!(hub.git(&upper, &["rev-parse", "HEAD"]).trim(), stacked);
    assert_eq!(
        hub.git(&tree, &["symbolic-ref", "--short", "HEAD"]).trim(),
        "feature"
    );
    // Asked again, it is the tree it has.
    let again = client.call(
        "dev/workspace/addTree",
        json!({ "workspace": "widget work", "repo": "acme/widget", "number": 5 }),
    );
    assert_eq!(
        (&again["tree"], &again["attached"]),
        (&json!(upper), &json!(true))
    );
    // Another gets a tree of its own too.
    let other = client.call(
        "dev/context/open",
        json!({ "workspace": "widget work", "ref": "acme/widget#6" }),
    );
    assert_eq!(other["attached"], false);
    let other = PathBuf::from(other["tree"].as_str().unwrap());
    assert!(
        other.ends_with("data/workspaces/widget-work/widget-3"),
        "{other:?}"
    );
    // A branch whose PR the list knows gets it, the list asked for it.
    let mut stacked = found("acme/widget", 5, "Stacked", "me", "2026-12-02T10:00:00Z");
    stacked["baseRefName"] = "feature".into();
    hub.answer(
        "search",
        &search(
            vec![
                stacked,
                found("acme/widget", 7, "Topic", "me", "2026-12-01T10:00:00Z"),
            ],
            vec![],
            vec![],
        ),
    );
    let topic = client.call(
        "dev/workspace/addTree",
        json!({ "workspace": "widget work", "repo": "acme/widget", "branch": "branch-7" }),
    );
    assert!(topic["tree"].as_str().unwrap().ends_with("widget-4"));
    let workspace = workspace_named(&mut client, "widget work");
    assert_eq!(workspace["trees"][3]["stack"][0]["pr"], 7);
    let prs = client.call("dev/prs", json!({}));
    assert_eq!(prs["prs"][0]["number"], 5);
    assert_eq!(prs["prs"][0]["tree"], json!(upper));
    assert_eq!(prs["prs"][0]["workspace_name"], "widget work");
    let workspace = workspace_named(&mut client, "widget work");
    let trees = workspace["trees"].as_array().unwrap();
    assert_eq!(trees.len(), 4);
    assert_eq!(stack(&trees[0]), [("feature".to_owned(), json!(1))]);
    assert_eq!(stack(&trees[1]), [("feature-2".to_owned(), json!(5))]);
    assert_eq!(stack(&trees[2]), [("other".to_owned(), json!(6))]);
    assert_eq!(stack(&trees[3]), [("branch-7".to_owned(), json!(7))]);
    assert_eq!(trees[0]["branch"], "feature");
    // The old wire lists no tree of a workspace whose home is elsewhere.
    let contexts = client.call("dev/contexts", json!({}));
    assert_eq!(contexts["contexts"], json!([]));

    // Each PR is reviewed in the tree that has it checked out.
    let checkout = client.call(
        "dev/pr/checkout",
        json!({ "repo": "acme/widget", "number": 5 }),
    );
    assert_eq!(
        (&checkout["path"], &checkout["checkout"]),
        (&json!(upper), &json!(false))
    );
    let review = client.call("dev/pr/review", json!({ "root": upper }));
    assert_eq!(files(&review), ["A stacked.txt 1"]);
    assert_eq!(review["number"], 5);
    let one = client.call("dev/pr/checkout", json!({ "ref": "acme/widget#1" }));
    assert_eq!(
        (&one["path"], &one["checkout"]),
        (&json!(tree), &json!(false))
    );

    // A tree with unpushed work is kept.
    std::fs::write(tree.join("local.txt"), "mine\n").unwrap();
    hub.commit(&tree, "Me", "local");
    let refused = client.error(
        "dev/workspace/removeTree",
        json!({ "path": other.join("..").join("widget") }),
    );
    assert!(refused.contains("not pushed"), "{refused}");
    client.call("dev/workspace/removeTree", json!({ "path": other }));
    assert!(!other.exists());
    let left = |client: &mut Client| {
        client.call("dev/workspaces", json!({}));
        let workspace = workspace_named(client, "widget work");
        workspace["trees"].as_array().unwrap().len()
    };
    assert_eq!(left(&mut client), 3);
    // A tree deleted by hand is no tree of the workspace any more.
    std::fs::remove_dir_all(&upper).unwrap();
    assert_eq!(left(&mut client), 2);

    // Merged on GitHub without the commit made here: still kept.
    let merged = |head: &str| {
        hub.answer(
            "graphql",
            &json!({ "data": { "repository": {
                "pr1": { "state": "MERGED", "headRefOid": head },
            } } }),
        );
    };
    merged("1111111111111111111111111111111111111111");
    let refused = client.error("dev/workspace/removeTree", json!({ "path": tree }));
    assert!(refused.contains("not pushed"), "{refused}");
    // Merged with that commit made again there, as GitHub rebases a stack: its
    // patch is in the PR, and nothing is lost with the tree.
    let head = hub.git(&tree, &["rev-parse", "HEAD"]);
    hub.git(&tree, &["checkout", "-q", "--detach"]);
    let again = [
        "commit",
        "-q",
        "--amend",
        "--no-edit",
        "--date=2001-01-01T00:00:00Z",
    ];
    hub.git(&tree, &again);
    let base_url = hub.base.to_str().unwrap().to_owned();
    hub.git(
        &tree,
        &["push", "-q", "-f", &base_url, "HEAD:refs/pull/1/head"],
    );
    hub.git(&tree, &["checkout", "-q", "feature"]);
    assert_eq!(hub.git(&tree, &["rev-parse", "HEAD"]), head);
    client.call("dev/workspace/removeTree", json!({ "path": tree }));
    assert!(!tree.exists());
}

#[test]
fn contexts_are_workspaces_of_their_own_and_workspaces_outlive_the_daemon() {
    let mut hub = Hub::new("ws-legacy");
    let mut client = hub.client();
    let one = hub.open(&mut client, 1);
    let root = one.to_str().unwrap().to_owned();
    client.turn(&root, "hello");
    let all = client.call("dev/workspaces", json!({}));
    let context = &all["workspaces"][0];
    assert_eq!(context["kind"], "context");
    assert_eq!(context["name"], "acme/widget#1");
    assert_eq!(context["home"], json!(one));
    assert_eq!(context["sessions"]["stored"], true);
    assert_eq!(context["trees"][0]["path"], json!(one));
    assert_eq!(
        stack(&context["trees"][0]),
        [("feature".to_owned(), json!(1))]
    );
    // No tree for a context: it is not a named workspace.
    let refused = client.error(
        "dev/workspace/addTree",
        json!({ "workspace": root, "repo": "acme/widget", "number": 2 }),
    );
    assert!(refused.contains("no named workspace"), "{refused}");

    let made = client.call(
        "dev/workspace/create",
        json!({ "name": "w", "repo": "acme/widget", "branch": "topic" }),
    );
    let tree = made["trees"][0]["path"].clone();
    let path = hub.gh_path();
    hub.restart(&path);
    let mut client = hub.client();
    let w = workspace_named(&mut client, "w");
    assert_eq!(w["trees"][0]["path"], tree);
    assert_eq!(stack(&w["trees"][0]), [("topic".to_owned(), Value::Null)]);
    assert_eq!(w["trees"][0]["stack"][0]["base"], "main");
    // A restart starts nothing.
    assert_eq!(client.call("dev/roots", json!({}))["roots"], json!([]));
    let subscribed = client.call("dev/subscribe", json!({ "root": root }));
    assert!(
        subscribed["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["note"] == "hello")
    );
}

#[test]
fn a_pr_is_described_with_what_was_said_of_it_in_the_order_of_time() {
    let hub = Hub::new("ctx-conversation");
    let mut client = hub.client();
    let one = hub.open(&mut client, 1);
    let root = one.to_str().unwrap().to_owned();
    let said = |who: &str, at: &str, body: &str| json!({ "author": { "login": who }, "createdAt": at, "body": body });
    let thread = |id: &str, review: &str, at: &str, resolved: bool| {
        let mut first = said("bob", at, "why?");
        first["diffHunk"] = "@@ -1,6 +1,6 @@\n a\n b\n c\n-d\n+e".into();
        first["pullRequestReview"] = json!({ "id": review });
        json!({ "id": id, "path": "src/lib.rs", "line": 5, "startLine": 3, "originalLine": 5,
                "isResolved": resolved, "isOutdated": false,
                "comments": { "nodes": [first, said("alice", "2026-01-04T00:00:00Z", "because")] } })
    };
    hub.answer(
        "conversation",
        &json!({ "data": { "repository": { "pullRequest": {
            "number": 1, "title": "Add it", "body": "What it does.", "url": "https://github.com/acme/widget/pull/1",
            "state": "OPEN", "isDraft": false, "baseRefName": "main", "headRefName": "feature",
            "createdAt": "2026-01-01T00:00:00Z", "author": { "login": "alice" },
            "additions": 12, "deletions": 3, "changedFiles": 2,
            "comments": { "pageInfo": { "hasNextPage": false },
                          "nodes": [said("carol", "2026-01-03T00:00:00Z", "nice")] },
            "reviews": { "pageInfo": { "hasNextPage": false }, "nodes": [
                { "id": "R1", "author": { "login": "bob" }, "state": "CHANGES_REQUESTED", "body": "",
                  "submittedAt": "2026-01-02T00:00:00Z" },
                { "id": "R2", "author": { "login": "alice" }, "state": "COMMENTED", "body": "",
                  "submittedAt": "2026-01-04T00:00:00Z" },
                { "id": "R3", "author": { "login": "dave" }, "state": "PENDING", "body": "",
                  "submittedAt": null },
            ] },
            "reviewThreads": { "pageInfo": { "hasNextPage": false }, "nodes": [
                thread("T1", "R1", "2026-01-02T00:00:00Z", true),
                thread("T2", "R3", "2026-01-05T00:00:00Z", false),
            ] },
        } } } }),
    );
    let pr = client.call("dev/pr/describe", json!({ "root": root }));
    assert_eq!(
        (&pr["title"], &pr["author"], &pr["truncated"]),
        (&json!("Add it"), &json!("alice"), &json!(false))
    );
    assert_eq!(
        (&pr["additions"], &pr["deletions"], &pr["files"]),
        (&json!(12), &json!(3), &json!(2))
    );
    let entries = pr["entries"].as_array().unwrap();
    let kinds: Vec<(&str, &str)> = entries
        .iter()
        .map(|entry| {
            (
                entry["kind"].as_str().unwrap(),
                entry["author"].as_str().unwrap(),
            )
        })
        .collect();
    // The review that only replied is not listed; the thread of an unlisted review stands alone.
    assert_eq!(
        kinds,
        [("review", "bob"), ("comment", "carol"), ("thread", "bob")]
    );
    let opened = &entries[0]["threads"][0];
    assert_eq!(
        (
            &opened["path"],
            &opened["start_line"],
            &opened["line"],
            &opened["resolved"]
        ),
        (&json!("src/lib.rs"), &json!(3), &json!(5), &json!(true))
    );
    assert_eq!(opened["hunk"], json!([" b", " c", "-d", "+e"]));
    assert_eq!(opened["comments"][1]["body"], "because");
}

#[test]
fn the_workflows_of_a_fork_s_pr_that_wait_are_told_and_approved_once_confirmed() {
    let hub = Hub::new("ctx-awaiting");
    let mut client = hub.client();
    let one = hub.open(&mut client, 1);
    let root = one.to_str().unwrap().to_owned();
    hub.answer(
        "checks",
        &json!({ "statusCheckRollup": [], "state": "OPEN", "isDraft": false, "isCrossRepository": true,
                 "headRefOid": "abc", "mergeStateStatus": "BLOCKED" }),
    );
    hub.answer(
        "awaiting",
        &json!({ "workflow_runs": [{ "id": 31, "name": "CI" }, { "id": 32, "name": "Lint" }] }),
    );
    let checks = client.call("dev/pr/checks", json!({ "root": root }));
    assert_eq!(checks["awaiting"], json!(["CI", "Lint"]));
    assert_eq!(checks["merge"]["why"], "checks: 2 awaiting approval");

    let error = client.error("dev/pr/approveRuns", json!({ "root": root }));
    assert!(error.contains("confirm: true"), "{error}");
    hub.answer("ready", &json!({}));
    let asked = hub.asked().len();
    let approved = client.call(
        "dev/pr/approveRuns",
        json!({ "root": root, "confirm": true }),
    );
    assert_eq!(approved, json!({ "runs": 2 }));
    let posted: Vec<String> = hub.asked()[asked..]
        .iter()
        .filter(|line| line.contains("/approve"))
        .cloned()
        .collect();
    assert_eq!(
        posted,
        [
            "api --method POST repos/{owner}/{repo}/actions/runs/31/approve",
            "api --method POST repos/{owner}/{repo}/actions/runs/32/approve",
        ]
    );
}

#[test]
fn a_pr_s_tree_is_brought_to_the_head_github_has_also_after_a_rebase_there() {
    let hub = Hub::new("ctx-sync");
    let mut client = hub.client();
    let one = hub.open(&mut client, 1);
    let root = one.to_str().unwrap().to_owned();
    let seed = hub.dir.join("seed");
    let base_url = hub.base.to_str().unwrap().to_owned();
    let push = |hub: &Hub| {
        hub.git(
            &seed,
            &["push", "-qf", &base_url, "feature:refs/pull/1/head"],
        );
        hub.git(&seed, &["rev-parse", "HEAD"]).trim().to_owned()
    };
    let head = |hub: &Hub| hub.git(&one, &["rev-parse", "HEAD"]).trim().to_owned();
    let sync = |client: &mut Client, force: bool| {
        client.call("dev/pr/sync", json!({ "root": root, "force": force }))
    };
    assert_eq!(sync(&mut client, false)["state"], "current");

    // A commit more there: taken, and not left to review as a change made here.
    hub.git(&seed, &["checkout", "-q", "feature"]);
    std::fs::write(seed.join("feature.txt"), "f1\nf2\nf3\n").unwrap();
    hub.commit(&seed, "Ada", "even more");
    let pushed = push(&hub);
    let synced = sync(&mut client, false);
    assert_eq!(
        (&synced["state"], &synced["commits"]),
        (&json!("forwarded"), &json!(1))
    );
    assert_eq!(head(&hub), pushed);
    let review = client.call("dev/review", json!({ "root": root }));
    assert_eq!(review["files"], json!([]));

    // Rebased there, the same patches: the tree follows, what it had is kept.
    let was = head(&hub);
    hub.git(&seed, &["checkout", "-q", "main"]);
    std::fs::write(seed.join("main.txt"), "moved on\n").unwrap();
    hub.commit(&seed, "Bob", "main moves");
    hub.git(&seed, &["checkout", "-q", "feature"]);
    hub.git(&seed, &["-c", "user.name=Ada", "rebase", "-q", "main"]);
    let pushed = push(&hub);
    // Asked to go forward only, a head rewritten there is told and not taken.
    let told = client.call("dev/pr/sync", json!({ "root": root, "forward": true }));
    assert_eq!(told["state"], "rewritten", "{told}");
    assert_eq!(head(&hub), was);
    let synced = sync(&mut client, false);
    assert_eq!(
        (&synced["state"], &synced["mine"]),
        (&json!("reset"), &json!(0))
    );
    assert_eq!(head(&hub), pushed);
    let backup = hub.git(&one, &["rev-parse", "refs/dev/backup/pr-1"]);
    assert_eq!(backup.trim(), was);

    // A commit of this tree that the PR has not: left alone until forced.
    std::fs::write(one.join("mine.txt"), "mine\n").unwrap();
    hub.commit(&one, "Me", "my own");
    let mine = head(&hub);
    hub.git(
        &seed,
        &[
            "-c",
            "user.name=Ada",
            "commit",
            "-q",
            "--amend",
            "-m",
            "reworded",
        ],
    );
    let pushed = push(&hub);
    let synced = sync(&mut client, false);
    assert_eq!(
        (&synced["state"], &synced["mine"]),
        (&json!("diverged"), &json!(1))
    );
    assert_eq!(head(&hub), mine);
    std::fs::write(one.join("lib.txt"), "dirty\n").unwrap();
    let error = client.error("dev/pr/sync", json!({ "root": root, "force": true }));
    assert!(error.contains("uncommitted changes"), "{error}");
    hub.git(&one, &["checkout", "-q", "lib.txt"]);
    assert_eq!(sync(&mut client, true)["state"], "reset");
    assert_eq!(head(&hub), pushed);
    let backup = hub.git(&one, &["rev-parse", "refs/dev/backup/pr-1"]);
    assert_eq!(backup.trim(), mine);

    // Amended there, its content changed: the commit here is no longer in the
    // PR by its patch, but it was pushed, so it is no work of this tree's own.
    let was = head(&hub);
    std::fs::write(seed.join("feature.txt"), "f1\nf2\nf3 amended\n").unwrap();
    hub.git(&seed, &["add", "feature.txt"]);
    hub.git(
        &seed,
        &[
            "-c",
            "user.name=Ada",
            "commit",
            "-q",
            "--amend",
            "--no-edit",
        ],
    );
    let pushed = push(&hub);
    let synced = sync(&mut client, false);
    assert_eq!(
        (&synced["state"], &synced["mine"]),
        (&json!("reset"), &json!(0)),
        "{synced}"
    );
    assert_eq!(head(&hub), pushed);
    let backup = hub.git(&one, &["rev-parse", "refs/dev/backup/pr-1"]);
    assert_eq!(backup.trim(), was);
}

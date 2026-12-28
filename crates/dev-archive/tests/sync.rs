use std::path::{Path, PathBuf};
use std::process::Command;

struct Fixture {
    dir: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("dev-archive-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("state/archives")).unwrap();
        Self { dir }
    }

    fn config(&self, text: &str) {
        std::fs::write(self.dir.join("config.toml"), text).unwrap();
    }

    fn archive(&self, path: &str, bytes: &[u8]) {
        let path = self.dir.join("state/archives").join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    /// Runs `dev-archive` with `args`; its output, which a failure panics with.
    fn run(&self, args: &[&str]) -> String {
        let output = Command::new(env!("CARGO_BIN_EXE_dev-archive"))
            .args(args)
            .env("DEV_SOCKET", self.dir.join("state/daemon.sock"))
            .env("DEV_DATA_DIR", self.dir.join("data"))
            .env("DEV_CONFIG", self.dir.join("config.toml"))
            .env_remove("HF_TOKEN")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(
            output.status.success(),
            "{text}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        text
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn files(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if entry.path().is_dir() {
            found.extend(files(&entry.path()));
        } else {
            found.push(entry.path());
        }
    }
    found.sort();
    found
}

#[test]
fn nothing_is_uploaded_without_a_remote() {
    let fixture = Fixture::new("noremote");
    fixture.archive("root/main/transcript-a-1.jsonl.gz", b"one");
    assert!(fixture.run(&["sync"]).contains("no [archive] remote"));
    assert!(!fixture.dir.join("data/archive.key").exists());
}

#[test]
fn archives_are_uploaded_encrypted_once_and_restored() {
    let fixture = Fixture::new("sync");
    let remote = fixture.dir.join("remote");
    fixture.config(&format!("[archive]\nremote = \"{}\"\n", remote.display()));
    let secret = b"a transcript with a secret-looking word: hunter2";
    fixture.archive(
        "%2Fsome%2Fproject/main/transcript-20261209T014500Z-15.jsonl.gz",
        secret,
    );
    fixture.archive(
        "%2Fsome%2Fproject/3/transcript-20261209T020000Z-40.jsonl.gz",
        b"two",
    );
    // Not compressed yet: left for the next sync.
    fixture.archive(
        "%2Fsome%2Fproject/3/transcript-20261209T030000Z-90.jsonl",
        b"three",
    );

    let dry = fixture.run(&["sync", "--dry-run"]);
    assert_eq!(dry.matches("would upload").count(), 2, "{dry}");
    assert!(files(&remote).is_empty());

    let synced = fixture.run(&["sync"]);
    assert_eq!(synced.matches("uploaded ").count(), 2, "{synced}");
    let objects = files(&remote);
    assert_eq!(objects.len(), 2, "{objects:?}");
    let key = std::fs::read_to_string(fixture.dir.join("data/archive.key")).unwrap();
    assert!(key.starts_with("DEV-ARCHIVE-KEY-1-") && key.trim().len() == 18 + 64);
    for object in &objects {
        // Neither a path nor the content shows.
        let name = object.to_string_lossy();
        assert!(
            !name.contains("project") && name.ends_with(".age"),
            "{name}"
        );
        let bytes = std::fs::read(object).unwrap();
        assert!(bytes.starts_with(b"age-encryption.org/v1\n"));
        let has = |needle: &[u8]| bytes.windows(needle.len()).any(|window| window == needle);
        assert!(!has(b"hunter2") && !has(b"project") && !has(b"transcript-"));
    }

    assert!(fixture.run(&["sync"]).contains("nothing to upload"));
    fixture.archive(
        "%2Fsome%2Fproject/3/transcript-20261209T030000Z-90.jsonl.gz",
        b"three",
    );
    let again = fixture.run(&["sync"]);
    assert_eq!(again.matches("uploaded ").count(), 1, "{again}");

    let restored = fixture.dir.join("restored");
    fixture.run(&["restore", restored.to_str().unwrap()]);
    let back = restored.join("%2Fsome%2Fproject/main/transcript-20261209T014500Z-15.jsonl.gz");
    assert_eq!(std::fs::read(back).unwrap(), secret);
    assert_eq!(files(&restored).len(), 3);
}

#[test]
fn images_round_trip_by_transcript_id() {
    let fixture = Fixture::new("images");
    let remote = fixture.dir.join("remote");
    fixture.config(&format!("[archive]\nremote = \"{}\"\n", remote.display()));
    let upload = dev_socket::ws::new_token().unwrap();
    let output = dev_socket::ws::new_token().unwrap();
    let input = format!("root/main/images/{upload}");
    let artifact = format!("root/7/artifacts/{output}");
    fixture.archive(&input, b"\x89PNG\r\n\x1a\nprivate upload");
    fixture.archive(&artifact, b"GIF89aprivate output");
    fixture.archive(&format!("{input}.tmp"), b"unfinished");
    fixture.archive(&format!("root/main/other/{upload}"), b"unrelated");
    fixture.archive("root/main/images/notes", b"unrelated");
    assert_eq!(fixture.run(&["sync"]).matches("uploaded ").count(), 2);
    assert!(fixture.run(&["sync"]).contains("nothing to upload"));
    for file in files(&remote) {
        let bytes = std::fs::read(file).unwrap();
        assert!(bytes.starts_with(b"age-encryption.org/v1\n"));
        assert!(!bytes.windows(7).any(|s| s == b"private"));
    }
    let restored = fixture.dir.join("restored");
    fixture.run(&["restore", restored.to_str().unwrap()]);
    for path in [input, artifact] {
        assert_eq!(
            std::fs::read(restored.join(&path)).unwrap(),
            std::fs::read(fixture.dir.join("state/archives").join(path)).unwrap()
        );
    }
}

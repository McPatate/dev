//! A root's conversations on disk, so a new daemon can show them and continue
//! them: `<state dir>/sessions/<escaped root>/` holds the `meta.json` and
//! `transcript.jsonl` of its main session, and `sessions/<id>/` beneath it
//! those of each other session, `<id>` a number that a rename leaves alone and
//! no later session takes again.
//!
//! A transcript is rotated ([`Store::rotate`]) each time its agent compacts
//! its context: what was stored becomes an archive,
//! `transcript-<UTC date>-<seq>.jsonl.gz`, and `transcript.jsonl` starts
//! again at the compaction. Archives go to
//! `<state dir>/archives/<escaped root>/<main or id>/`, a tree nothing here
//! ever deletes from: a transcript that is reset or deleted is archived there
//! too. Each new archive is backed up by `dev-archive`, as are those a
//! daemon finds when it starts.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

const META: &str = "meta.json";
const TRANSCRIPT: &str = "transcript.jsonl";
/// What the name of a transcript's archive starts with.
const ARCHIVE: &str = "transcript-";
/// The stored lines a load reads back from the archives at most, whole
/// archives at a time: about what the replay log keeps.
const ARCHIVED_LINES: usize = 4000;
const SESSIONS: &str = "sessions";
const ARCHIVES: &str = "archives";
/// In `sessions/`: the id last given to a session.
const LAST: &str = "last";

/// What a root keeps besides its transcript to continue the conversation.
#[derive(Default, Serialize, Deserialize)]
pub struct Saved {
    pub agent: Option<String>,
    /// The agent's ACP session id.
    pub session_id: Option<String>,
    /// The tree the next sketch is diffed against.
    pub baseline: Option<String>,
    pub turns: u64,
    /// The values the user picked for session options, by agent id then option id.
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        deserialize_with = "or_default"
    )]
    pub preferences: BTreeMap<String, BTreeMap<String, String>>,
    /// The native sessions of the agents the conversation was switched away
    /// from, by agent id; `session_id` is the current agent's.
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        deserialize_with = "or_default"
    )]
    pub sessions: BTreeMap<String, Known>,
    /// The current agent has not seen the transcript after this `seq`: what
    /// follows is handed over with its next prompt.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "or_default"
    )]
    pub handover: Option<u64>,
    /// The last agent switched away from that had a native session.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "or_default"
    )]
    pub previous: Option<String>,
    /// Whether each agent offers `/compact`, as it last listed its commands.
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        deserialize_with = "or_default"
    )]
    pub compacts: BTreeMap<String, bool>,
    /// The context's size and the cost as the agent last told them, for a
    /// session whose agent is not running.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "or_default"
    )]
    pub usage: Option<Value>,
    /// The session's options (model, effort…) as its agent last listed them:
    /// what is shown, and what a value is checked against, while the agent is
    /// not running.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "or_default"
    )]
    pub config: Option<Vec<Value>>,
    /// The session's name; the main session has none: it is `main`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "or_default"
    )]
    pub name: Option<String>,
    /// Closed by the user: its agent is not run until it is opened again.
    #[serde(
        default,
        skip_serializing_if = "is_false",
        deserialize_with = "or_default"
    )]
    pub closed: bool,
    /// When the session was created, in unix seconds.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "or_default"
    )]
    pub created: Option<u64>,
    /// What the session was created from, as `dev/session/list` tells it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "or_default"
    )]
    pub origin: Option<Value>,
    /// The conversation of the session it was forked from, which goes ahead
    /// of its first prompt.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "or_default"
    )]
    pub seed: Option<String>,
    /// Where its agent runs: the directory its native session belongs to.
    /// Absent, the root itself.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "or_default"
    )]
    pub cwd: Option<PathBuf>,
    /// The tree the next sketch is diffed against, for each git tree of a
    /// workspace other than the root itself (whose tree is `baseline`).
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        deserialize_with = "or_default"
    )]
    pub baselines: BTreeMap<PathBuf, String>,
    /// The workspace's trees as the agent was last told them.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "or_default"
    )]
    pub told: Option<Vec<PathBuf>>,
    /// The worktree of its own an isolated session runs in.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "or_default"
    )]
    pub isolated: Option<Isolated>,
    /// Messages of other sessions held for the user: past the hop cap, or
    /// sent while it was closed.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "or_default"
    )]
    pub held: Vec<Message>,
    /// Messages of other sessions offered to the editor, to place in its input.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "or_default"
    )]
    pub drafts: Vec<Message>,
    /// The archives of its transcript, oldest first, by file name short of `.gz`.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "or_default"
    )]
    pub archives: Vec<String>,
    /// The cumulative cost each agent last told of its native session, by
    /// agent id: what the day's spend has counted of it.
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        deserialize_with = "or_default"
    )]
    pub costs: BTreeMap<String, f64>,
    /// The id last given to a message to it.
    #[serde(
        default,
        skip_serializing_if = "is_zero",
        deserialize_with = "or_default"
    )]
    pub messages: u64,
}

/// Where an isolated session works, and what its worktree was made from.
#[derive(Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Isolated {
    /// Its worktree, resolved: a tree of its workspace.
    pub tree: PathBuf,
    pub branch: String,
    pub from: Origin,
}

/// The tree an isolated session's worktree was made from, as it was then.
#[derive(Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Origin {
    pub tree: PathBuf,
    /// Its branch; `None` when it was detached.
    pub branch: Option<String>,
    pub commit: String,
}

/// A message of another session of the workspace, kept until it runs or is
/// taken or dropped.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Message {
    pub id: u64,
    /// The sender's name when it sent it, and its id.
    pub from: String,
    pub from_id: String,
    /// The sender's workspace, when it is another.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_workspace: Option<String>,
    pub text: String,
    /// When it was sent, in unix seconds.
    pub at: u64,
    /// Why it is held: `hop_cap`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

fn is_false(value: &bool) -> bool {
    !value
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

/// The native session of an agent the conversation was switched away from.
#[derive(Clone, Serialize, Deserialize)]
pub struct Known {
    pub session_id: String,
    /// The last `seq` of the transcript it has seen.
    pub seen: u64,
}

/// A field that does not read as a `T` reads as its default, so it cannot make
/// the rest of the file unreadable.
fn or_default<'de, D: Deserializer<'de>, T: DeserializeOwned + Default>(
    deserializer: D,
) -> Result<T, D::Error> {
    let value = Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).unwrap_or_default())
}

#[derive(Deserialize)]
struct Meta {
    root: PathBuf,
    /// The last `seq` given out when this was written, kept across a reset.
    seq: u64,
    #[serde(flatten)]
    saved: Saved,
}

/// Where a root's conversation is written. Write errors are logged once and
/// otherwise ignored: the daemon keeps working from memory.
pub struct Store {
    dir: PathBuf,
    root: PathBuf,
    transcript: Option<File>,
    lines: usize,
    warned: bool,
}

/// What [`Store::load`] found.
#[derive(Default)]
pub struct Loaded {
    pub seq: u64,
    pub saved: Saved,
    /// The updates in the order they were pushed, each with its `seq`: the
    /// latest of the archives, then the transcript.
    pub transcript: Vec<Value>,
    /// Some of them came from the archives.
    pub archived: bool,
}

/// Where the conversation of `root` is stored.
pub fn dir(sessions: &Path, root: &Path) -> PathBuf {
    sessions.join(escape(root))
}

/// The sessions other than the main one stored in `main`, the directory of a
/// root's main session, by id: `(id, directory, what it saved)`.
pub fn sessions(main: &Path, root: &Path) -> Vec<(u64, PathBuf, Saved)> {
    let Ok(entries) = fs::read_dir(main.join(SESSIONS)) else {
        return Vec::new();
    };
    let mut found: Vec<(u64, PathBuf, Saved)> = entries
        .flatten()
        .filter_map(|entry| {
            let id = entry.file_name().to_str()?.parse().ok()?;
            let meta = fs::read(entry.path().join(META)).ok()?;
            let meta: Meta = serde_json::from_slice(&meta).ok()?;
            (meta.root == root && meta.saved.name.is_some()).then(|| (id, entry.path(), meta.saved))
        })
        .collect();
    found.sort_by_key(|(id, _, _)| *id);
    found
}

/// Where the session `id` of the root whose main session is stored in `main` is stored.
pub fn session_dir(main: &Path, id: u64) -> PathBuf {
    main.join(SESSIONS).join(id.to_string())
}

/// The id of a new session of the root whose main session is stored in
/// `main`, `held` being the highest id of its sessions: never one a deleted
/// session had, so that a client that holds an id never takes another
/// session for it.
pub fn next_session_id(main: &Path, held: u64) -> u64 {
    let last = main.join(SESSIONS).join(LAST);
    let given = fs::read_to_string(&last)
        .ok()
        .and_then(|last| last.trim().parse().ok())
        .unwrap_or(0);
    let id = held.max(given) + 1;
    if let Err(error) = write_private(&last, id.to_string().as_bytes()) {
        tracing::warn!(file = %last.display(), "cannot store the last session id: {error}");
    }
    id
}

/// How many sessions are stored for the root whose main session would be
/// stored in `main`, the main one counted: one at least. No file is read.
pub fn session_count(main: &Path) -> usize {
    let others = fs::read_dir(main.join(SESSIONS)).map_or(0, |entries| {
        entries
            .flatten()
            .filter(|entry| entry.path().join(META).exists())
            .count()
    });
    1 + others
}

/// `root` with its symbolic links resolved, as the daemon keys roots; as given
/// if it cannot be. Conversations stored before roots were resolved stay under
/// the path they were stored for: see [`spelling`].
pub fn resolve(root: &Path) -> PathBuf {
    root.canonicalize().unwrap_or_else(|_| root.to_path_buf())
}

/// What is stored for each root, the root as it was given, by path.
fn stored(sessions: &Path) -> Vec<Meta> {
    let Ok(entries) = fs::read_dir(sessions) else {
        return Vec::new();
    };
    let mut stored: Vec<Meta> = entries
        .flatten()
        .filter_map(|entry| {
            let meta = fs::read(entry.path().join(META)).ok()?;
            let meta: Meta = serde_json::from_slice(&meta).ok()?;
            (dir(sessions, &meta.root) == entry.path()).then_some(meta)
        })
        .collect();
    stored.sort_by(|a, b| a.root.cmp(&b.root));
    stored
}

/// The path the conversation of the resolved `root` is stored for: `root`, unless
/// only another spelling of it has one (the first by path, if several).
pub fn spelling(sessions: &Path, root: &Path) -> PathBuf {
    if dir(sessions, root).join(META).exists() {
        return root.to_path_buf();
    }
    stored(sessions)
        .into_iter()
        .map(|meta| meta.root)
        .find(|stored| stored != root && resolve(stored) == root)
        .unwrap_or_else(|| root.to_path_buf())
}

/// The directories of what is stored for `dir` and the roots under it, however
/// their paths were spelled.
pub fn dirs_under(sessions: &Path, dir: &Path) -> Vec<PathBuf> {
    let name = escape(dir);
    let mut nested = name.clone();
    nested.push("%2F");
    let Ok(entries) = fs::read_dir(sessions) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| {
            let found = entry.file_name();
            found == name
                || found.as_bytes().starts_with(nested.as_bytes())
                || fs::read(entry.path().join(META))
                    .ok()
                    .and_then(|meta| serde_json::from_slice::<Meta>(&meta).ok())
                    .is_some_and(|meta| resolve(&meta.root).starts_with(dir))
        })
        .map(|entry| entry.path())
        .collect()
}

/// A root with a stored conversation.
pub struct StoredRoot {
    /// Resolved.
    pub root: PathBuf,
    pub agent: Option<String>,
    pub turns: u64,
    /// See [`session_count`].
    pub sessions: usize,
}

/// The roots with a stored conversation, resolved, by path: for a root stored
/// under several spellings, the one [`spelling`] reaches.
pub fn roots(sessions: &Path) -> Vec<StoredRoot> {
    let mut roots: BTreeMap<PathBuf, StoredRoot> = BTreeMap::new();
    for meta in stored(sessions) {
        let root = resolve(&meta.root);
        let exact = root == meta.root;
        if exact || !roots.contains_key(&root) {
            roots.insert(
                root.clone(),
                StoredRoot {
                    sessions: session_count(&dir(sessions, &meta.root)),
                    root,
                    agent: meta.saved.agent,
                    turns: meta.saved.turns,
                },
            );
        }
    }
    roots.into_values().collect()
}

/// Archives the transcripts of the root whose main session is stored in
/// `main`, before it is deleted.
fn set_aside(main: &Path) {
    let others = fs::read_dir(main.join(SESSIONS))
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path());
    for dir in std::iter::once(main.to_path_buf()).chain(others) {
        let seq = fs::read(dir.join(META))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Meta>(&bytes).ok())
            .map_or(0, |meta| meta.seq);
        if let Err(error) = archive(&dir, seq) {
            tracing::warn!(dir = %dir.display(), "cannot archive the transcript: {error}");
        }
    }
}

/// Where the archives of the conversation stored in `dir` go.
fn archive_dir(dir: &Path) -> Option<PathBuf> {
    let named = |path: &Path, name: &str| path.file_name().is_some_and(|n| n == name);
    let parent = dir.parent()?;
    // `<state dir>/sessions/<root>/sessions/<id>`, else `<state dir>/sessions/<root>`.
    let (main, session) = match parent.parent() {
        Some(main)
            if named(parent, SESSIONS) && main.parent().is_some_and(|p| named(p, SESSIONS)) =>
        {
            (main, dir.file_name()?.to_owned())
        }
        _ => (dir, OsString::from(dev_socket::MAIN_SESSION)),
    };
    let state = main.parent()?.parent()?;
    Some(state.join(ARCHIVES).join(main.file_name()?).join(session))
}

/// Older builds kept images in disposable session directories. Link them into
/// the archive before serving requests, including sessions no one reopens.
pub fn preserve_images(sessions: &Path) -> io::Result<()> {
    fn entries(dir: &Path) -> io::Result<impl Iterator<Item = io::Result<fs::DirEntry>>> {
        match fs::read_dir(dir) {
            Ok(entries) => Ok(Some(entries).into_iter().flatten()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None.into_iter().flatten()),
            Err(e) => Err(e),
        }
    }
    fn link(from: &Path, to: &Path) -> io::Result<()> {
        for entry in entries(from)? {
            let entry = entry?;
            let name = entry.file_name();
            if !name.to_str().is_some_and(dev_socket::valid_image_id)
                || !entry.file_type()?.is_file()
            {
                continue;
            }
            DirBuilder::new().recursive(true).mode(0o700).create(to)?;
            if let Err(e) = fs::hard_link(entry.path(), to.join(name))
                && e.kind() != io::ErrorKind::AlreadyExists
            {
                return Err(e);
            }
        }
        Ok(())
    }
    for main in entries(sessions)? {
        let main = main?;
        if !main.file_type()?.is_dir() {
            continue;
        }
        let root = main.path();
        let base = sessions.with_file_name(ARCHIVES).join(main.file_name());
        link(
            &root.join("artifacts"),
            &base.join(dev_socket::MAIN_SESSION).join("artifacts"),
        )?;
        for entry in entries(&root.join(SESSIONS))? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                link(
                    &entry.path().join("artifacts"),
                    &base.join(entry.file_name()).join("artifacts"),
                )?;
            }
        }
        for entry in entries(&root.join("images"))? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                link(&entry.path(), &base.join(entry.file_name()).join("images"))?;
            }
        }
    }
    Ok(())
}

/// Moves the transcript stored in `dir` to its archives, where it is
/// compressed apart; returns the archive's name, `None` without a transcript.
fn archive(dir: &Path, seq: u64) -> io::Result<Option<String>> {
    let transcript = dir.join(TRANSCRIPT);
    if !transcript.exists() {
        return Ok(None);
    }
    let archives = archive_dir(dir).ok_or_else(|| io::Error::other("no place for archives"))?;
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&archives)?;
    let name = format!("{ARCHIVE}{}-{seq}.jsonl", stamp(crate::state::now()));
    let archive = archives.join(&name);
    fs::rename(&transcript, &archive)?;
    compress(archive);
    Ok(Some(name))
}

/// Deletes what is stored for the root `root` alone, however it was spelled;
/// its transcripts are archived.
pub fn remove_root(sessions: &Path, root: &Path) {
    let stored = dir(sessions, &spelling(sessions, root));
    set_aside(&stored);
    if let Err(error) = fs::remove_dir_all(&stored)
        && error.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(dir = %stored.display(), "cannot delete the stored conversation: {error}");
    }
}

/// Whether a conversation is stored for the root `root`.
pub fn has_conversation(sessions: &Path, root: &Path) -> bool {
    dir(sessions, &spelling(sessions, root)).join(META).exists()
}

/// Deletes what is stored for `dir` and the roots under it; their transcripts
/// are archived.
pub fn remove_under(sessions: &Path, dir: &Path) {
    for stored in dirs_under(sessions, dir) {
        set_aside(&stored);
        if let Err(error) = fs::remove_dir_all(&stored) {
            tracing::warn!(dir = %stored.display(), "cannot delete the stored conversation: {error}");
        }
    }
}

/// Replaces the file at `path` with `bytes` at once, readable by the user alone,
/// making its directory if need be.
pub fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    let temporary = path.with_extension("tmp");
    let mut file = create(&temporary)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temporary, path)
}

impl Store {
    pub fn archive(&self) -> PathBuf {
        archive_dir(&self.dir).expect("a store lives under the sessions directory")
    }

    /// The store of the conversation in `dir` of the root stored as `root`.
    pub fn at(dir: PathBuf, root: &Path) -> Self {
        Self {
            dir,
            root: root.to_path_buf(),
            transcript: None,
            lines: 0,
            warned: false,
        }
    }

    /// Deletes what it stored, for a session that is deleted; its transcript
    /// is archived, at `seq`.
    pub fn remove(mut self, seq: u64) {
        self.transcript = None;
        let archived = archive(&self.dir, seq).map(drop);
        self.check("archive", archived);
        if let Err(error) = fs::remove_dir_all(&self.dir)
            && error.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(dir = %self.dir.display(), "cannot delete the stored session: {error}");
        }
    }

    /// Reads what was stored for the root; nothing if it was stored for another
    /// path or cannot be read. A torn last line is cut off.
    pub fn load(&mut self) -> Loaded {
        let meta = fs::read(self.dir.join(META))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Meta>(&bytes).ok());
        let Some(meta) = meta.filter(|meta| meta.root == self.root) else {
            return Loaded::default();
        };
        let live = match self.read_transcript() {
            Ok(live) => live,
            Err(error) => {
                if error.kind() != io::ErrorKind::NotFound {
                    self.warn("read", &error);
                }
                Vec::new()
            }
        };
        self.lines = live.len();
        let first = live.first().and_then(|update| update["seq"].as_u64());
        let mut transcript = self.archived(&meta.saved.archives, first);
        let archived = !transcript.is_empty();
        transcript.extend(live);
        Loaded {
            seq: meta.seq,
            saved: meta.saved,
            transcript,
            archived,
        }
    }

    /// The transcript's updates, once a last line torn by a kill is cut off
    /// the file, for the next append to start a line.
    fn read_transcript(&self) -> io::Result<Vec<Value>> {
        let path = self.dir.join(TRANSCRIPT);
        let bytes = fs::read(&path)?;
        let whole = bytes
            .iter()
            .rposition(|&byte| byte == b'\n')
            .map_or(0, |at| at + 1);
        if whole < bytes.len() {
            OpenOptions::new()
                .write(true)
                .open(&path)?
                .set_len(whole as u64)?;
        }
        Ok(parse(&bytes[..whole]))
    }

    /// The updates of the latest archives that came before the update `before`.
    /// An archive starts with the end of the one before it, which is left
    /// out. One that a kill left uncompressed is compressed.
    fn archived(&self, archives: &[String], mut before: Option<u64>) -> Vec<Value> {
        let Some(dir) = archive_dir(&self.dir) else {
            return Vec::new();
        };
        let mut archives = archives.iter().rev();
        let mut read: Vec<Vec<Value>> = Vec::new();
        let mut lines = 0;
        while lines < ARCHIVED_LINES
            && let Some(name) = archives.next()
        {
            let Ok((mut updates, plain)) = read_archive_file(&dir, name) else {
                continue;
            };
            if plain {
                compress(dir.join(name));
            }
            if let Some(before) = before {
                updates.retain(|update| update["seq"].as_u64().is_some_and(|seq| seq < before));
            }
            before = updates
                .first()
                .and_then(|update| update["seq"].as_u64())
                .or(before);
            lines += updates.len();
            read.push(updates);
        }
        read.into_iter().rev().flatten().collect()
    }

    pub fn save(&mut self, seq: u64, saved: &Saved) {
        let result = self.write_meta(seq, saved);
        self.check("save", result);
    }

    /// Appends one update (with its `seq`) to the transcript.
    pub fn append(&mut self, seq: u64, saved: &Saved, update: &Value) {
        let result = (|| {
            if self.transcript.is_none() {
                self.write_meta(seq, saved)?;
                self.transcript = Some(open_append(&self.dir.join(TRANSCRIPT))?);
            }
            let file = self.transcript.as_mut().expect("opened above");
            let mut line = serde_json::to_vec(update)?;
            line.push(b'\n');
            file.write_all(&line)?;
            self.lines += 1;
            Ok(())
        })();
        self.check("append", result);
    }

    /// Whether the transcript has grown well past the `retained` entries it replays to.
    pub fn bloated(&self, retained: usize) -> bool {
        self.lines > 4 * retained.max(500)
    }

    /// Replaces the stored conversation with `saved` and the `log` entries.
    pub fn rewrite<'a>(&mut self, seq: u64, saved: &Saved, log: impl Iterator<Item = &'a Value>) {
        let result = (|| {
            self.transcript = None;
            self.write_meta(seq, saved)?;
            let path = self.dir.join(TRANSCRIPT);
            let temporary = path.with_extension("jsonl.tmp");
            let mut writer = BufWriter::new(create(&temporary)?);
            let mut lines = 0;
            for update in log {
                serde_json::to_writer(&mut writer, update)?;
                writer.write_all(b"\n")?;
                lines += 1;
            }
            writer
                .into_inner()
                .map_err(io::IntoInnerError::into_error)?;
            fs::rename(&temporary, &path)?;
            self.transcript = Some(open_append(&path)?);
            self.lines = lines;
            Ok(())
        })();
        self.check("rewrite", result);
    }

    /// Sets what is stored of the transcript aside as an archive, compressed
    /// apart, and starts the transcript again with the `log` entries.
    pub fn rotate<'a>(
        &mut self,
        seq: u64,
        saved: &mut Saved,
        log: impl Iterator<Item = &'a Value>,
    ) {
        self.transcript = None;
        match archive(&self.dir, seq) {
            Ok(name) => saved.archives.extend(name),
            // Rewritten, it would be lost: it keeps growing instead.
            Err(error) => return self.warn("archive", &error),
        }
        self.rewrite(seq, saved, log);
    }

    /// Starts the conversation anew, leaving `seq` and `saved`: its transcript
    /// joins the archives, which the new one leaves behind.
    pub fn clear(&mut self, seq: u64, saved: &mut Saved) {
        self.transcript = None;
        self.lines = 0;
        saved.archives.clear();
        let result = match archive(&self.dir, seq) {
            Err(error) => Err(error),
            _ if self.dir.exists() => self.write_meta(seq, saved),
            _ => Ok(()),
        };
        self.check("clear", result);
    }

    fn write_meta(&self, seq: u64, saved: &Saved) -> io::Result<()> {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.dir)?;
        let meta = serde_json::to_vec_pretty(&MetaRef {
            root: &self.root,
            seq,
            saved,
        })?;
        let path = self.dir.join(META);
        let temporary = path.with_extension("json.tmp");
        let mut file = create(&temporary)?;
        file.write_all(&meta)?;
        drop(file);
        fs::rename(&temporary, &path)
    }

    fn check(&mut self, what: &str, result: io::Result<()>) {
        if let Err(error) = result {
            self.warn(what, &error);
        }
    }

    fn warn(&mut self, what: &str, error: &io::Error) {
        if !self.warned {
            self.warned = true;
            tracing::warn!(dir = %self.dir.display(), "cannot {what} the stored conversation: {error}");
        }
    }
}

#[derive(Serialize)]
struct MetaRef<'a> {
    root: &'a Path,
    seq: u64,
    #[serde(flatten)]
    saved: &'a Saved,
}

/// The updates of a transcript's `bytes`, one a line.
fn parse(bytes: &[u8]) -> Vec<Value> {
    bytes
        .split(|&byte| byte == b'\n')
        .filter_map(|line| serde_json::from_slice(line).ok())
        .collect()
}

/// The updates of the archive `name` (its name short of `.gz`) in `dir`, and
/// whether it is not compressed: being compressed, or left so by a kill.
fn read_archive_file(dir: &Path, name: &str) -> io::Result<(Vec<Value>, bool)> {
    let plain = dir.join(name);
    let mut bytes = Vec::new();
    let compressed = !plain.exists();
    if compressed {
        GzDecoder::new(File::open(dir.join(format!("{name}.gz")))?).read_to_end(&mut bytes)?;
    } else {
        File::open(&plain)?.read_to_end(&mut bytes)?;
    }
    Ok((parse(&bytes), !compressed))
}

/// What a session left in the archives: the conversations it had, one after
/// the other.
#[derive(Serialize)]
pub struct Archive {
    pub root: PathBuf,
    /// `main`, else the session's id.
    pub session: String,
    /// The session is still there, under this name: its archives hold what
    /// came before its last compaction or reset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live: Option<String>,
    pub files: usize,
    pub bytes: u64,
    /// When its first and its latest archive were made, as [`stamp`] writes.
    pub first: String,
    pub last: String,
    /// The first prompt its first archive holds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// The archives in `dir`, by name short of `.gz`, oldest first, with their
/// sizes.
fn archive_files(dir: &Path) -> Vec<(String, u64)> {
    let mut files: BTreeMap<String, u64> = BTreeMap::new();
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let name = name.strip_suffix(".gz").unwrap_or(&name);
        if name.starts_with(ARCHIVE) && name.ends_with(".jsonl") {
            let bytes = entry.metadata().map_or(0, |meta| meta.len());
            files.insert(name.to_owned(), bytes);
        }
    }
    files.into_iter().collect()
}

/// The first prompt among the first lines of the archive `name` in `dir`.
fn first_prompt(dir: &Path, name: &str) -> Option<String> {
    const LINES: usize = 2000;
    let plain = dir.join(name);
    let reader: Box<dyn Read> = if plain.exists() {
        Box::new(File::open(plain).ok()?)
    } else {
        Box::new(GzDecoder::new(
            File::open(dir.join(format!("{name}.gz"))).ok()?,
        ))
    };
    BufReader::new(reader)
        .split(b'\n')
        .take(LINES)
        .map_while(Result::ok)
        .filter_map(|line| serde_json::from_slice::<Value>(&line).ok())
        .find(|update| update["kind"] == "turn_started" && update["parent"].is_null())
        .and_then(|update| update["note"].as_str().map(str::to_owned))
}

/// When the archive `name` was made, as its name tells.
fn made(name: &str) -> String {
    let stamped = name.strip_prefix(ARCHIVE).unwrap_or(name);
    stamped.split('-').next().unwrap_or(stamped).to_owned()
}

/// What every session left in the archives next to `sessions`, the latest
/// first.
pub fn archives(sessions: &Path) -> Vec<Archive> {
    let Some(state) = sessions.parent() else {
        return Vec::new();
    };
    let roots = fs::read_dir(state.join(ARCHIVES))
        .into_iter()
        .flatten()
        .flatten();
    let mut found = Vec::new();
    for root in roots {
        let stored = sessions.join(root.file_name());
        for session in fs::read_dir(root.path()).into_iter().flatten().flatten() {
            let Ok(name) = session.file_name().into_string() else {
                continue;
            };
            let files = archive_files(&session.path());
            let (Some((first, _)), Some((last, _))) = (files.first(), files.last()) else {
                continue;
            };
            let main = name == dev_socket::MAIN_SESSION;
            let meta = if main {
                stored.join(META)
            } else {
                stored.join(SESSIONS).join(&name).join(META)
            };
            let live = fs::read(meta)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Meta>(&bytes).ok())
                .map(|meta| match meta.saved.name {
                    Some(name) if !main => name,
                    _ => dev_socket::MAIN_SESSION.to_owned(),
                });
            found.push(Archive {
                root: unescape(&root.file_name()),
                live,
                bytes: files.iter().map(|(_, bytes)| bytes).sum(),
                first: made(first),
                last: made(last),
                title: first_prompt(&session.path(), first),
                files: files.len(),
                session: name,
            });
        }
    }
    found.sort_by(|a, b| b.last.cmp(&a.last).then_with(|| a.root.cmp(&b.root)));
    found
}

/// What [`archived`] read.
#[derive(Default)]
pub struct Archived {
    /// The updates, oldest first.
    pub updates: Vec<Value>,
    /// Where the latest conversation starts among them: what comes before
    /// is of conversations that were reset, or of a root deleted since.
    pub latest: usize,
    /// Older archives were left unread.
    pub more: bool,
}

/// The end of what the session `session` (`main` or an id) of `root` left in
/// the archives next to `sessions`: whole archives from the latest, until
/// they hold `limit` updates.
///
/// An archive made by a rotation is followed by one that starts with its
/// end, which is left out of the first; one that is not ends a conversation.
pub fn archived(sessions: &Path, root: &Path, session: &str, limit: usize) -> Archived {
    let main = session == dev_socket::MAIN_SESSION;
    if !root.is_absolute() || !(main || session.parse::<u64>().is_ok()) {
        return Archived::default();
    }
    let Some(state) = sessions.parent() else {
        return Archived::default();
    };
    let dir = state.join(ARCHIVES).join(escape(root)).join(session);
    let files = archive_files(&dir);
    let mut files = files.iter().rev();
    let mut read: Vec<Vec<Value>> = Vec::new();
    let mut lines = 0;
    // How many of the archives read are of the latest conversation.
    let mut of_latest = None;
    while lines < limit
        && let Some((name, _)) = files.next()
    {
        let Ok((mut updates, _)) = read_archive_file(&dir, name) else {
            continue;
        };
        if let Some(next) = read.last().and_then(|next: &Vec<Value>| next.first()) {
            match updates.iter().position(|update| update == next) {
                Some(at) => updates.truncate(at),
                None => {
                    of_latest.get_or_insert(read.len());
                }
            }
        }
        lines += updates.len();
        read.push(updates);
    }
    let latest = of_latest.map_or(0, |of_latest| {
        read[of_latest..].iter().map(Vec::len).sum::<usize>()
    });
    Archived {
        updates: read.into_iter().rev().flatten().collect(),
        latest,
        more: files.next().is_some(),
    }
}

/// Compresses the archive at `path` into `<path>.gz` on a thread of its own,
/// then deletes it.
fn compress(path: PathBuf) {
    std::thread::spawn(move || {
        let mut name = path.clone().into_os_string();
        name.push(".gz");
        let compressed = PathBuf::from(name);
        let temporary = compressed.with_extension("gz.tmp");
        let result = (|| {
            let mut plain = File::open(&path)?;
            let mut encoder = GzEncoder::new(create(&temporary)?, Compression::default());
            io::copy(&mut plain, &mut encoder)?;
            encoder.finish()?;
            fs::rename(&temporary, &compressed)?;
            fs::remove_file(&path)
        })();
        match result {
            Ok(()) => back_up(),
            Err(error) => {
                tracing::warn!(archive = %path.display(), "cannot compress the transcript: {error}");
            }
        }
    });
}

/// Runs `dev-archive sync`, the program next to this one that backs the
/// archives up where the config file says, if it is there; waits for it.
pub fn back_up() {
    // The daemon is often started through a symlink: its sibling is beside the real file.
    let exe = std::env::current_exe().and_then(|exe| exe.canonicalize());
    let Ok(program) = exe.map(|exe| exe.with_file_name("dev-archive")) else {
        return;
    };
    if !program.exists() {
        return;
    }
    match std::process::Command::new(&program).arg("sync").output() {
        Ok(output) if output.status.success() => {}
        Ok(output) => {
            let error = String::from_utf8_lossy(&output.stderr);
            tracing::warn!("the archives are not backed up: {}", error.trim());
        }
        Err(error) => tracing::warn!("cannot run {}: {error}", program.display()),
    }
}

/// The unix time `seconds` as a UTC date for a file name: `20261209T014500Z`.
fn stamp(seconds: u64) -> String {
    let (days, rest) = (seconds / 86400, seconds % 86400);
    // Days to a civil date, after Howard Hinnant's `civil_from_days`.
    let days = days + 719_468;
    let (era, day_of_era) = (days / 146_097, days % 146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted + 2) / 5 + 1;
    let month = if shifted < 10 {
        shifted + 3
    } else {
        shifted - 9
    };
    let year = year_of_era + era * 400 + u64::from(month <= 2);
    format!(
        "{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

fn create(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
}

fn open_append(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path)
}

/// `root` as one file name: `%` and `/` percent-encoded, so distinct roots never collide.
fn escape(root: &Path) -> OsString {
    let mut name = Vec::new();
    for &byte in root.as_os_str().as_bytes() {
        match byte {
            b'/' => name.extend_from_slice(b"%2F"),
            b'%' => name.extend_from_slice(b"%25"),
            _ => name.push(byte),
        }
    }
    OsString::from_vec(name)
}

/// The root [`escape`] named `name` for.
fn unescape(name: &OsStr) -> PathBuf {
    let mut bytes = name.as_bytes();
    let mut root = Vec::new();
    while let Some((&byte, rest)) = bytes.split_first() {
        let (decoded, rest) = match bytes {
            [b'%', b'2', b'F', rest @ ..] => (b'/', rest),
            [b'%', b'2', b'5', rest @ ..] => (b'%', rest),
            _ => (byte, rest),
        };
        root.push(decoded);
        bytes = rest;
    }
    PathBuf::from(OsString::from_vec(root))
}

/// The roots with a directory under `sessions`, whether their main session
/// stored anything or only others did: each with whether the main one did.
pub fn kept(sessions: &Path) -> Vec<(PathBuf, bool)> {
    let Ok(entries) = fs::read_dir(sessions) else {
        return Vec::new();
    };
    let mut kept: Vec<(PathBuf, bool)> = entries
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .map(|entry| {
            let main = entry.path().join(META).exists();
            (unescape(&entry.file_name()), main)
        })
        .collect();
    kept.sort();
    kept
}

/// What [`tail`] read of a stored conversation.
#[derive(Default)]
pub struct Tail {
    /// The stored updates after the `seq` asked, oldest first.
    pub updates: Vec<Value>,
    /// The `seq` of the last one, else the one asked.
    pub seq: u64,
    /// Where the line of [`Tail::seq`] starts in the transcript, for the next call.
    pub at: u64,
}

/// The whole lines of `bytes`, each with where it starts.
fn lines(bytes: &[u8]) -> impl Iterator<Item = (u64, &[u8])> {
    let mut start = 0;
    std::iter::from_fn(move || {
        let length = bytes[start..].iter().position(|&byte| byte == b'\n')?;
        let line = (start as u64, &bytes[start..start + length]);
        start += length + 1;
        Some(line)
    })
}

fn seq_of(update: &Value) -> Option<u64> {
    update["seq"].as_u64()
}

/// The updates stored after `seq` for the conversation in `dir` of `root`,
/// for another daemon that mirrors it. Nothing is written, so it may be read
/// while the conversation goes on: a line being appended is left for the next
/// call, as is a message still being streamed, which is stored once whole.
///
/// `at` is where the line of `seq` started when a call last told it. While
/// it still does, only what follows is read; the transcript was rotated or
/// rewritten otherwise, and is read whole, with its latest archives if it
/// starts after `seq`.
pub fn tail(dir: &Path, root: &Path, seq: u64, at: u64) -> io::Result<Tail> {
    let unchanged = Tail {
        updates: Vec::new(),
        seq,
        at,
    };
    let mut file = match File::open(dir.join(TRANSCRIPT)) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(unchanged),
        Err(error) => return Err(error),
    };
    if seq > 0 && file.seek(SeekFrom::Start(at)).is_ok() {
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let mut read = lines(&bytes).map(|(start, line)| (start, serde_json::from_slice(line)));
        if let Some((_, Ok(known))) = read.next()
            && seq_of(&known) == Some(seq)
        {
            let mut tail = unchanged;
            for (start, update) in read {
                let Ok(update) = update else { continue };
                tail.seq = seq_of(&update).unwrap_or(tail.seq);
                tail.at = at + start;
                tail.updates.push(update);
            }
            return Ok(tail);
        }
        file.seek(SeekFrom::Start(0))?;
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let live: Vec<(u64, Value)> = lines(&bytes)
        .filter_map(|(start, line)| Some((start, serde_json::from_slice(line).ok()?)))
        .collect();
    let first = live.first().and_then(|(_, update)| seq_of(update));
    let mut tail = unchanged;
    tail.at = live.last().map_or(0, |(start, _)| *start);
    if first.is_none_or(|first| first > seq + 1) {
        let archives = fs::read(dir.join(META))
            .ok()
            .and_then(|meta| serde_json::from_slice::<Meta>(&meta).ok())
            .map(|meta| meta.saved.archives)
            .unwrap_or_default();
        tail.updates = Store::at(dir.to_path_buf(), root).archived(&archives, first);
    }
    tail.updates
        .extend(live.into_iter().map(|(_, update)| update));
    tail.updates
        .retain(|update| seq_of(update).is_some_and(|stored| stored > seq));
    tail.seq = tail.updates.last().and_then(seq_of).unwrap_or(seq);
    Ok(tail)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_images_survive_session_removal() {
        let state = std::env::temp_dir().join(dev_socket::ws::new_token().unwrap());
        let sessions = state.join(SESSIONS);
        let root = Path::new("/project");
        let main = dir(&sessions, root);
        let id = dev_socket::ws::new_token().unwrap();
        for (session, path) in [("main", main.clone()), ("7", session_dir(&main, 7))] {
            write_private(&main.join("images").join(session).join(&id), b"input").unwrap();
            write_private(&path.join("artifacts").join(&id), b"output").unwrap();
        }
        preserve_images(&sessions).unwrap();
        preserve_images(&sessions).unwrap();
        remove_root(&sessions, root);
        assert!(!main.exists());
        for path in [main.clone(), session_dir(&main, 7)] {
            let archive = Store::at(path, root).archive();
            assert_eq!(
                fs::read(archive.join("images").join(&id)).unwrap(),
                b"input"
            );
            assert_eq!(
                fs::read(archive.join("artifacts").join(&id)).unwrap(),
                b"output"
            );
        }
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn a_tail_reads_what_follows_and_survives_a_rewrite() {
        let state = std::env::temp_dir().join(format!("dev-store-tail-{}", std::process::id()));
        let _ = fs::remove_dir_all(&state);
        let root = Path::new("/r");
        let dir = dir(&state.join(SESSIONS), root);
        let mut store = Store::at(dir.clone(), root);
        let mut saved = Saved::default();
        let update = |seq: u64| serde_json::json!({ "kind": "note", "text": "n", "seq": seq });
        let seqs = |tail: &Tail| tail.updates.iter().filter_map(seq_of).collect::<Vec<_>>();

        assert!(tail(&dir, root, 0, 0).unwrap().updates.is_empty());
        for seq in 1..=3 {
            store.append(seq, &saved, &update(seq));
        }
        let first = tail(&dir, root, 0, 0).unwrap();
        assert_eq!((seqs(&first), first.seq), (vec![1, 2, 3], 3));
        let none = tail(&dir, root, first.seq, first.at).unwrap();
        assert_eq!((seqs(&none), none.seq, none.at), (vec![], 3, first.at));

        // A line being appended is left for the next call.
        store.append(4, &saved, &update(4));
        let mut torn = OpenOptions::new()
            .append(true)
            .open(dir.join(TRANSCRIPT))
            .unwrap();
        torn.write_all(br#"{"kind":"note","se"#).unwrap();
        let next = tail(&dir, root, first.seq, first.at).unwrap();
        assert_eq!((seqs(&next), next.seq), (vec![4], 4));
        torn.write_all(b"q\":5}\n").unwrap();
        let next = tail(&dir, root, next.seq, next.at).unwrap();
        assert_eq!((seqs(&next), next.seq), (vec![5], 5));

        // Rotated: the transcript starts again from the entries retained, and
        // what a mirror that was behind missed is in the archive.
        let log = [update(5), update(6)];
        store.rotate(6, &mut saved, log.iter());
        store.append(7, &saved, &update(7));
        let rotated = tail(&dir, root, next.seq, next.at).unwrap();
        assert_eq!((seqs(&rotated), rotated.seq), (vec![6, 7], 7));
        let behind = tail(&dir, root, 2, first.at).unwrap();
        assert_eq!(seqs(&behind), vec![3, 4, 5, 6, 7]);
        let _ = fs::remove_dir_all(&state);
    }

    #[test]
    fn unreadable_preferences_are_none() {
        let meta = br#"{"root":"/r","seq":3,"agent":"pi","turns":2,"preferences":{"mode":"auto"}}"#;
        let meta: Meta = serde_json::from_slice(meta).unwrap();
        assert_eq!(
            (meta.saved.agent.as_deref(), meta.saved.turns),
            (Some("pi"), 2)
        );
        assert!(meta.saved.preferences.is_empty());
    }

    #[test]
    fn stamps_are_utc_dates() {
        assert_eq!(stamp(0), "19700101T000000Z");
        assert_eq!(stamp(1_796_780_700), "20261209T014500Z");
        assert_eq!(stamp(1_709_251_199), "20240229T235959Z");
    }

    #[test]
    fn escapes_reversibly() {
        let dir = std::env::temp_dir().join(format!("dev-kept-{}", std::process::id()));
        fs::create_dir_all(dir.join(escape(Path::new("/a/b%2F")))).unwrap();
        assert_eq!(kept(&dir), [(PathBuf::from("/a/b%2F"), false)]);
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(escape(Path::new("/a/b%2F")), "%2Fa%2Fb%252F");
        assert_ne!(escape(Path::new("/a%2Fb")), escape(Path::new("/a/b")));
    }
}

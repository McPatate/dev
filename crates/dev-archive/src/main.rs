//! `dev-archive`: the backup of dev's transcript archives to a remote that is
//! not trusted with them. Apart from the daemon and the CLI, which stay small:
//! the daemon runs `dev-archive sync` each time it archives a transcript.
//!
//! ```text
//! dev-archive sync [--dry-run]   encrypts and uploads the archives the remote lacks
//! dev-archive restore <dir>      downloads and decrypts them all into <dir>
//! ```
//!
//! The remote is `remote` in the `[archive]` table of dev's config file: a
//! Hugging Face bucket, `owner/name` (made private if it does not exist,
//! reached with the token of `hf auth login` or `$HF_TOKEN`), or an absolute
//! directory. Without it, nothing is uploaded.
//!
//! # Format (v1)
//!
//! An archive `archives/<root>/<session>/<name>.jsonl.gz` of the state
//! directory or a sibling `images/<id>` or `artifacts/<id>` becomes the object `v1/<device>/<id>.age`:
//!
//! - `<device>` names this machine's copy of the archives: 16 random hex
//!   digits kept in `archives/device`.
//! - `<id>` is the first 32 hex digits of SHA-256 of the key, a zero byte and
//!   the archive's path under `archives/`: the remote learns no path.
//! - the object is a standard [age](https://age-encryption.org/v1) file
//!   encrypted to a passphrase, the key; its plaintext is one line of JSON,
//!   `{"path": "<root>/<session>/<name>.jsonl.gz"}`, then the archive's bytes.
//!
//! Objects are never overwritten or deleted, and neither are local archives.
//!
//! # Key
//!
//! `archive.key` in dev's data directory (`$DEV_DATA_DIR`, else
//! `$XDG_DATA_HOME/dev`, else `~/.local/share/dev`), made on first use: one
//! line, `DEV-ARCHIVE-KEY-1-` and 256 random bits in hex. It is symmetric on
//! purpose: age then derives the file key with scrypt and encrypts with
//! ChaCha20-Poly1305, and no elliptic curve is involved. Whoever has the key
//! reads the archives; without it they are lost: keep a copy elsewhere.
//!
//! Without dev: `age -d <id>.age | tail -n +2 | gunzip`, giving the key as
//! the passphrase. For images omit the final `gunzip`.

use std::collections::HashSet;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;

use age::secrecy::SecretString;
use anyhow::{Context, Result, anyhow, bail};
use futures::StreamExt;
use hf_hub::buckets::BucketTreeEntry;
use hf_hub::{HFBucket, HFError};
use serde::Deserialize;
use sha2::{Digest, Sha256};

const USAGE: &str = "usage: dev-archive sync [--dry-run] | dev-archive restore <dir>";
const KEY_PREFIX: &str = "DEV-ARCHIVE-KEY-1-";
const ARCHIVED: &str = ".jsonl.gz";
/// scrypt's cost, as log2 N. Low: the key is random, not a person's passphrase.
const WORK_FACTOR: u8 = 10;

#[derive(Deserialize)]
struct ConfigFile {
    #[serde(default)]
    archive: Archive,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Archive {
    remote: Option<String>,
}

enum Remote {
    Dir(PathBuf),
    Bucket {
        bucket: HFBucket,
        client: hf_hub::HFClient,
        owner: String,
        name: String,
    },
}

impl Remote {
    /// The remote the config file names, if it names one.
    fn configured() -> Result<Option<Self>> {
        let path = dev_socket::config_path()?;
        let Ok(text) = fs::read_to_string(&path) else {
            return Ok(None);
        };
        let parsed: ConfigFile =
            toml_edit::de::from_str(&text).with_context(|| path.display().to_string())?;
        let Some(remote) = parsed.archive.remote else {
            return Ok(None);
        };
        if remote.starts_with('/') {
            return Ok(Some(Self::Dir(PathBuf::from(remote))));
        }
        let (owner, name) = remote
            .split_once('/')
            .filter(|(owner, name)| !owner.is_empty() && !name.is_empty() && !name.contains('/'))
            .with_context(|| {
                format!("[archive] remote = {remote:?}: not owner/name nor an absolute directory")
            })?;
        let client = hf_hub::HFClient::new().context("cannot make a Hugging Face client")?;
        Ok(Some(Self::Bucket {
            bucket: client.bucket(owner, name),
            client,
            owner: owner.to_owned(),
            name: name.to_owned(),
        }))
    }

    /// The names of the objects under `prefix/`; none of a remote not made yet.
    async fn list(&self, prefix: &str) -> Result<HashSet<String>> {
        let mut names = HashSet::new();
        match self {
            Self::Dir(root) => {
                for entry in fs::read_dir(root.join(prefix)).into_iter().flatten() {
                    names.extend(entry?.file_name().into_string().ok());
                }
            }
            Self::Bucket { bucket, .. } => {
                let stream = bucket
                    .list_tree()
                    .prefix(format!("{prefix}/"))
                    .recursive(true)
                    .send()
                    .map_err(|error| anyhow!("cannot list the bucket: {error}"))?;
                let mut stream = std::pin::pin!(stream);
                while let Some(entry) = stream.next().await {
                    match entry {
                        Ok(BucketTreeEntry::File { path, .. }) => {
                            names.extend(path.rsplit('/').next().map(str::to_owned));
                        }
                        Ok(_) => {}
                        Err(HFError::BucketNotFound { .. }) => break,
                        Err(error) => {
                            let message = error.to_string();
                            // Nothing under the prefix yet.
                            if message.contains("404") {
                                break;
                            }
                            bail!("cannot list the bucket: {message}");
                        }
                    }
                }
            }
        }
        Ok(names)
    }

    /// Makes the remote if it does not exist: a bucket is made private.
    async fn ensure(&self) -> Result<()> {
        match self {
            Self::Dir(root) => fs::create_dir_all(root)?,
            Self::Bucket {
                client,
                owner,
                name,
                ..
            } => {
                client
                    .create_bucket()
                    .namespace(owner)
                    .name(name)
                    .private(true)
                    .exist_ok(true)
                    .send()
                    .await
                    .map_err(|error| anyhow!("cannot make the bucket {owner}/{name}: {error}"))?;
            }
        }
        Ok(())
    }

    async fn put(&self, key: &str, bytes: Vec<u8>) -> Result<()> {
        match self {
            Self::Dir(root) => {
                let path = root.join(key);
                fs::create_dir_all(path.parent().context("a key has a prefix")?)?;
                let temporary = path.with_extension("tmp");
                fs::write(&temporary, bytes)?;
                fs::rename(temporary, path)?;
            }
            Self::Bucket { bucket, .. } => {
                bucket
                    .upload_source_files()
                    .files(vec![(
                        key.to_owned(),
                        hf_hub::repository::AddSource::bytes(bytes),
                    )])
                    .send()
                    .await
                    .map_err(|error| anyhow!("cannot upload {key}: {error}"))?;
            }
        }
        Ok(())
    }

    async fn get(&self, key: &str) -> Result<Vec<u8>> {
        match self {
            Self::Dir(root) => Ok(fs::read(root.join(key))?),
            Self::Bucket { bucket, .. } => {
                let (_, mut stream) = bucket
                    .download_file_stream()
                    .remote_path(key.to_owned())
                    .send()
                    .await
                    .map_err(|error| anyhow!("cannot download {key}: {error}"))?;
                let mut bytes = Vec::new();
                while let Some(chunk) = stream.next().await {
                    let chunk = chunk.map_err(|error| anyhow!("cannot download {key}: {error}"))?;
                    bytes.extend_from_slice(&chunk);
                }
                Ok(bytes)
            }
        }
    }
}

fn random_hex(bytes: usize) -> Result<String> {
    let mut random = vec![0; bytes];
    fs::File::open("/dev/urandom")?.read_exact(&mut random)?;
    Ok(random.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// Writes a new file readable by the user alone; fails if it exists.
fn write_new(path: &Path, text: &str) -> Result<()> {
    if let Some(dir) = path.parent() {
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    Ok(())
}

fn data_dir() -> Result<PathBuf> {
    let var = |name| std::env::var_os(name).filter(|value| !value.is_empty());
    Ok(match (var("DEV_DATA_DIR"), var("XDG_DATA_HOME")) {
        (Some(dir), _) => PathBuf::from(dir),
        (None, Some(dir)) => PathBuf::from(dir).join("dev"),
        (None, None) => {
            PathBuf::from(var("HOME").context("HOME is not set")?).join(".local/share/dev")
        }
    })
}

/// The key, made if there is none yet.
fn key() -> Result<String> {
    let path = data_dir()?.join("archive.key");
    if !path.exists() {
        write_new(&path, &format!("{KEY_PREFIX}{}\n", random_hex(32)?))?;
        eprintln!(
            "dev-archive: made the key {}: keep a copy elsewhere, the archives are lost without it",
            path.display()
        );
    }
    let text = fs::read_to_string(&path).with_context(|| path.display().to_string())?;
    let key = text.trim();
    let random = key.strip_prefix(KEY_PREFIX).unwrap_or_default();
    if random.len() != 64 || !random.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("{} is not a dev archive key", path.display());
    }
    Ok(key.to_owned())
}

/// The id of this machine's copy of the archives in `archives`, made if it has none.
fn device(archives: &Path) -> Result<String> {
    let path = archives.join("device");
    if !path.exists() {
        write_new(&path, &format!("{}\n", random_hex(8)?))?;
    }
    let id = fs::read_to_string(&path)?.trim().to_owned();
    if id.len() != 16 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("{} is not a device id", path.display());
    }
    Ok(id)
}

fn is_image(path: &str) -> bool {
    let mut parts = path.split('/');
    matches!(
        (parts.nth(2), parts.next(), parts.next()),
        (Some("images" | "artifacts"), Some(id), None) if dev_socket::valid_image_id(id)
    )
}

/// Compressed transcripts and immutable image files under `dir`, as paths under `archives`.
fn archived(archives: &Path, dir: &Path, found: &mut Vec<String>) -> Result<()> {
    if dir == archives && !dir.try_exists()? {
        return Ok(());
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            archived(archives, &path, found)?;
        } else if let Some(relative) = path.strip_prefix(archives).ok().and_then(Path::to_str)
            && kind.is_file()
            && (relative.ends_with(ARCHIVED) || is_image(relative))
        {
            found.push(relative.to_owned());
        }
    }
    Ok(())
}

fn object_name(key: &str, path: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(key.as_bytes());
    hash.update([0]);
    hash.update(path.as_bytes());
    let digest: String = hash
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("{}.age", &digest[..32])
}

fn encrypt(key: &str, path: &str, archive: &[u8]) -> Result<Vec<u8>> {
    let mut recipient = age::scrypt::Recipient::new(SecretString::from(key.to_owned()));
    recipient.set_work_factor(WORK_FACTOR);
    let encryptor = age::Encryptor::with_recipients(std::iter::once(&recipient as _))?;
    let mut encrypted = Vec::new();
    let mut writer = encryptor.wrap_output(&mut encrypted)?;
    writer.write_all(serde_json::json!({ "path": path }).to_string().as_bytes())?;
    writer.write_all(b"\n")?;
    writer.write_all(archive)?;
    writer.finish()?;
    Ok(encrypted)
}

/// The path and bytes of the archive in the object `encrypted`.
fn decrypt(key: &str, encrypted: &[u8]) -> Result<(String, Vec<u8>)> {
    let identity = age::scrypt::Identity::new(SecretString::from(key.to_owned()));
    let mut plain = Vec::new();
    age::Decryptor::new(encrypted)?
        .decrypt(std::iter::once(&identity as _))?
        .read_to_end(&mut plain)?;
    let end = plain
        .iter()
        .position(|&byte| byte == b'\n')
        .context("no header")?;
    let header: serde_json::Value = serde_json::from_slice(&plain[..end])?;
    let path = header["path"].as_str().context("no path in the header")?;
    Ok((path.to_owned(), plain.split_off(end + 1)))
}

fn archives_dir() -> Result<PathBuf> {
    Ok(dev_socket::socket_path()?.with_file_name("archives"))
}

async fn sync(dry_run: bool) -> Result<()> {
    let Some(remote) = Remote::configured()? else {
        println!("no [archive] remote in dev's config file: nothing to do");
        return Ok(());
    };
    let archives = archives_dir()?;
    let mut local = Vec::new();
    archived(&archives, &archives, &mut local)?;
    if local.is_empty() {
        println!("no archive yet");
        return Ok(());
    }
    local.sort();
    let key = key()?;
    let prefix = format!("v1/{}", device(&archives)?);
    let there = remote.list(&prefix).await?;
    let missing: Vec<(String, String)> = local
        .into_iter()
        .map(|path| (object_name(&key, &path), path))
        .filter(|(name, _)| !there.contains(name))
        .collect();
    if missing.is_empty() {
        println!("nothing to upload: the remote has every archive");
        return Ok(());
    }
    if !dry_run {
        remote.ensure().await?;
    }
    for (name, path) in &missing {
        let archive = fs::read(archives.join(path))?;
        if dry_run {
            println!("would upload {path} ({} bytes)", archive.len());
            continue;
        }
        remote
            .put(&format!("{prefix}/{name}"), encrypt(&key, path, &archive)?)
            .await?;
        println!("uploaded {path}");
    }
    Ok(())
}

async fn restore(into: &Path) -> Result<()> {
    let remote = Remote::configured()?.context("no [archive] remote in dev's config file")?;
    let key = key()?;
    let prefix = format!("v1/{}", device(&archives_dir()?)?);
    let mut names: Vec<String> = remote.list(&prefix).await?.into_iter().collect();
    names.sort();
    for name in names.iter().filter(|name| name.ends_with(".age")) {
        let encrypted = remote.get(&format!("{prefix}/{name}")).await?;
        let (path, archive) = decrypt(&key, &encrypted).with_context(|| name.clone())?;
        let relative = Path::new(&path);
        if !relative
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
        {
            bail!("{name}: its path {path:?} leaves the directory");
        }
        let to = into.join(relative);
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(to.parent().context("a path has a parent")?)?;
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&to)?
            .write_all(&archive)?;
        println!("restored {path}");
    }
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args[..] {
        ["sync"] => sync(false).await,
        ["sync", "--dry-run"] => sync(true).await,
        ["restore", dir] => restore(Path::new(dir)).await,
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("dev-archive: {error:#}");
            ExitCode::FAILURE
        }
    }
}

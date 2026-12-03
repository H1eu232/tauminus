// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Saved hosts, snippets and projects, each in one JSON file.
//!
//! A save writes a temporary file next to the real one, flushes it to disk,
//! and renames it over the old file, so a crash or a full disk leaves either
//! the old list or the new one. The file is private to the user (0600 on
//! Unix): host names and jump hosts describe a network.
//!
//! A file that does not parse is reported and never overwritten, so a bug
//! or a newer version cannot destroy a user's list by saving over it.

mod format;
pub mod history;
mod history_backend;
pub mod interchange;
mod keychain;
mod layout;
mod projects;
mod recordings;
mod sealed_stream;
mod settings;
mod snippets;
pub mod state;
mod triggers;
mod trust;
pub mod vault;
mod vault_backend;
mod workspaces;

pub use history_backend::FileHistoryBackend;
pub use keychain::OsKeychain;
pub use layout::JsonLayouts;
pub use recordings::FileRecordingStore;
pub use settings::JsonSettingsStore;
pub use vault_backend::{FileVaultBackend, KeyStore};
pub use workspaces::{JsonPaneTrees, parse_legacy_workspaces};

use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use rand::TryRng;
use tauminus_app::ports::{
    BoxFuture, HostStore, ProjectStore, SnippetStore, StoreError, StoreVersion, TriggerStore,
    TrustStore,
};
use tauminus_app::trust::Approvals;
use tauminus_domain::{Inventory, Library, ProjectList};

const HEX: &[u8; 16] = b"0123456789abcdef";

/// Largest file read or written. 10 000 typical hosts take 2.5 MB; every
/// field at its limit takes about 2 KB per host.
pub(crate) const MAX_FILE: u64 = 16 * 1024 * 1024;

/// What the file held when this store last read or wrote it: a hash of its
/// bytes, or `None` when it did not exist.
type Seen = Option<u64>;

/// One JSON file written whole and atomically.
///
/// Before each write the file is read again; if it no longer holds what
/// this store last saw, another window changed it, and the write is refused
/// with [`StoreError::Conflict`] instead of replacing that change. The check
/// costs one read of the file per save.
#[derive(Debug, Clone)]
struct JsonFile {
    path: PathBuf,
    /// `None` until the first load or save.
    seen: Arc<Mutex<Option<Seen>>>,
    /// What the file holds, for messages.
    what: &'static str,
    /// Refuse a symlink or anything but a regular file at the path.
    strict: bool,
}

impl JsonFile {
    fn new(path: PathBuf, what: &'static str) -> Self {
        Self {
            path,
            seen: Arc::default(),
            what,
            strict: false,
        }
    }

    /// Reads only a regular file that is not reached through a symlink, so
    /// a link or a FIFO planted at the path cannot redirect or hang a read.
    fn strict(mut self) -> Self {
        self.strict = true;
        self
    }

    /// Parses the file with `parse`, or gives `empty` when it does not exist.
    async fn load<T: Send + 'static>(
        &self,
        empty: impl FnOnce() -> T + Send + 'static,
        parse: impl FnOnce(&[u8]) -> Result<T, String> + Send + 'static,
    ) -> Result<T, StoreError> {
        let path = self.path.clone();
        let seen = Arc::clone(&self.seen);
        let (what, strict) = (self.what, self.strict);
        blocking(move || {
            let bytes = read_with(&path, strict)?;
            *lock(&seen) = Some(bytes.as_deref().map(fingerprint));
            match bytes {
                None => Ok(empty()),
                Some(bytes) => {
                    parse(&bytes).map_err(|why| StoreError::Corrupt(format!("the {what}: {why}")))
                }
            }
        })
        .await
    }

    async fn save(&self, bytes: Result<Vec<u8>, serde_json::Error>) -> Result<(), StoreError> {
        let bytes = bytes.map_err(|e| StoreError::Io(std::io::Error::other(e)))?;
        // A file that `load` would refuse must not replace one it reads.
        if bytes.len() as u64 > MAX_FILE {
            return Err(StoreError::Io(std::io::Error::other(format!(
                "the {} would take {} MiB; the limit is {} MiB",
                self.what,
                bytes.len() / 1024 / 1024,
                MAX_FILE / 1024 / 1024
            ))));
        }
        let path = self.path.clone();
        let seen = Arc::clone(&self.seen);
        let temp_name = new_id();
        let strict = self.strict;
        blocking(move || {
            let mut seen = lock(&seen);
            if let Some(expected) = *seen {
                let current = read_with(&path, strict)?.as_deref().map(fingerprint);
                if current != expected {
                    return Err(StoreError::Conflict);
                }
            }
            write_atomic(&path, &bytes, &temp_name)?;
            *seen = Some(Some(fingerprint(&bytes)));
            Ok(())
        })
        .await
    }
}

/// Hosts kept in `path`, usually `hosts.json` in the app's config directory.
#[derive(Debug, Clone)]
pub struct JsonHostStore(JsonFile);

impl JsonHostStore {
    pub fn new(path: PathBuf) -> Self {
        Self(JsonFile::new(path, "host list"))
    }
}

impl HostStore for JsonHostStore {
    fn load(&self) -> BoxFuture<'_, Result<Inventory, StoreError>> {
        Box::pin(self.0.load(Inventory::default, format::from_json))
    }

    fn save<'a>(&'a self, inventory: &'a Inventory) -> BoxFuture<'a, Result<(), StoreError>> {
        // Serialize here, write on the blocking pool. O(H + G).
        let bytes = format::to_json(inventory);
        Box::pin(self.0.save(bytes))
    }

    fn new_id(&self) -> String {
        new_id()
    }
}

/// Snippets kept in `path`, usually `snippets.json` in the app's config
/// directory.
#[derive(Debug, Clone)]
pub struct JsonSnippetStore(JsonFile);

impl JsonSnippetStore {
    pub fn new(path: PathBuf) -> Self {
        Self(JsonFile::new(path, "snippet library"))
    }
}

impl SnippetStore for JsonSnippetStore {
    fn load(&self) -> BoxFuture<'_, Result<Library, StoreError>> {
        Box::pin(self.0.load(Library::default, snippets::from_json))
    }

    fn save<'a>(&'a self, library: &'a Library) -> BoxFuture<'a, Result<(), StoreError>> {
        let bytes = snippets::to_json(library);
        Box::pin(self.0.save(bytes))
    }

    fn new_id(&self) -> String {
        new_id()
    }
}

/// Projects kept in `path`, usually `projects.json` in the app's config
/// directory. Written whole and atomically, with the same conflict check as
/// `hosts.json`. A file that does not parse, or is a newer version, is
/// reported and left as it is.
#[derive(Debug, Clone)]
pub struct JsonProjectStore {
    file: JsonFile,
    /// Whether the last load read the file (or found none). A save is
    /// refused until it did, so a file this build could not read is never
    /// replaced, even by a caller that ignores the load error.
    readable: Arc<AtomicBool>,
}

impl JsonProjectStore {
    pub fn new(path: PathBuf) -> Self {
        Self {
            file: JsonFile::new(path, "project list"),
            readable: Arc::default(),
        }
    }
}

impl ProjectStore for JsonProjectStore {
    fn load(&self) -> BoxFuture<'_, Result<ProjectList, StoreError>> {
        Box::pin(async move {
            let loaded = self
                .file
                .load(ProjectList::default, projects::from_json)
                .await;
            self.readable.store(loaded.is_ok(), Ordering::SeqCst);
            loaded
        })
    }

    fn save<'a>(&'a self, list: &'a ProjectList) -> BoxFuture<'a, Result<(), StoreError>> {
        if !self.readable.load(Ordering::SeqCst) {
            return Box::pin(async {
                Err(StoreError::Corrupt(
                    "the project file was not read, so it is kept as it is".to_owned(),
                ))
            });
        }
        // Serialize here, write on the blocking pool. O(n).
        let bytes = projects::to_json(list);
        Box::pin(self.file.save(bytes))
    }

    fn new_id(&self) -> String {
        new_id()
    }
}

/// Highlight and trigger sets kept in `path`, usually `triggers.json` in
/// the app's config directory.
#[derive(Debug, Clone)]
pub struct JsonTriggerStore(JsonFile);

impl JsonTriggerStore {
    pub fn new(path: PathBuf) -> Self {
        Self(JsonFile::new(path, "highlight sets"))
    }
}

impl TriggerStore for JsonTriggerStore {
    fn load(&self) -> BoxFuture<'_, Result<tauminus_domain::TriggerLibrary, StoreError>> {
        Box::pin(self.0.load(
            tauminus_domain::TriggerLibrary::default,
            triggers::from_json,
        ))
    }

    fn save<'a>(
        &'a self,
        library: &'a tauminus_domain::TriggerLibrary,
    ) -> BoxFuture<'a, Result<(), StoreError>> {
        let bytes = triggers::to_json(library);
        Box::pin(self.0.save(bytes))
    }

    fn new_id(&self) -> String {
        new_id()
    }
}

/// The sync review list in a JSON file, written durably. Read at every
/// use of a saved host, so what was parsed is kept, and parsed again only
/// when the file's bytes hash differently: at 10 000 notes a read and a
/// hash cost 0.3 ms, a parse 8 ms.
#[derive(Debug, Clone)]
pub struct JsonTrustStore {
    file: JsonFile,
    parsed: Arc<Mutex<Option<Parsed>>>,
}

/// The notes as last parsed, with the hash of the bytes they came from.
type Parsed = (Seen, Arc<Approvals>);

impl JsonTrustStore {
    pub fn new(path: PathBuf) -> Self {
        Self {
            file: JsonFile::new(path, "sync review list"),
            parsed: Arc::default(),
        }
    }
}

impl TrustStore for JsonTrustStore {
    fn load(&self) -> BoxFuture<'_, Result<(Arc<Approvals>, StoreVersion), StoreError>> {
        let path = self.file.path.clone();
        let parsed = Arc::clone(&self.parsed);
        Box::pin(blocking(move || {
            let bytes = read_limited(&path)?;
            let print = bytes.as_deref().map(fingerprint);
            let mut parsed = parsed.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some((kept, approvals)) = parsed.as_ref()
                && *kept == print
            {
                return Ok((Arc::clone(approvals), StoreVersion(print)));
            }
            let approvals = Arc::new(match bytes {
                None => Approvals::default(),
                Some(bytes) => trust::from_json(&bytes).map_err(StoreError::Corrupt)?,
            });
            *parsed = Some((print, Arc::clone(&approvals)));
            Ok((approvals, StoreVersion(print)))
        }))
    }

    /// Compares against the version the caller read, not the last any
    /// caller read: a check in between must not let a stale write pass.
    fn save<'a>(
        &'a self,
        approvals: &'a Approvals,
        read: StoreVersion,
    ) -> BoxFuture<'a, Result<(), StoreError>> {
        let bytes = trust::to_json(approvals);
        let path = self.file.path.clone();
        let temp_name = new_id();
        Box::pin(async move {
            let bytes = bytes.map_err(|e| StoreError::Io(std::io::Error::other(e)))?;
            blocking(move || {
                if read_limited(&path)?.as_deref().map(fingerprint) != read.0 {
                    return Err(StoreError::Conflict);
                }
                write_atomic(&path, &bytes, &temp_name)
            })
            .await
        })
    }
}

/// A fresh id from the OS random source: 32 hex digits.
fn new_id() -> String {
    let mut bytes = [0u8; 16];
    // The OS random source; it fails only on a broken system, and a
    // time-based id is still unique enough for one user's list.
    if rand::rngs::SysRng.try_fill_bytes(&mut bytes).is_err() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        bytes = nanos.to_le_bytes();
    }
    let mut id = String::with_capacity(32);
    for b in bytes {
        id.push(char::from(HEX[usize::from(b >> 4)]));
        id.push(char::from(HEX[usize::from(b & 0x0f)]));
    }
    id
}

fn lock(seen: &Mutex<Option<Seen>>) -> std::sync::MutexGuard<'_, Option<Seen>> {
    seen.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn fingerprint(bytes: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, StoreError> + Send + 'static,
) -> Result<T, StoreError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| StoreError::Io(std::io::Error::other(e)))?
}

/// The file's bytes, or `None` when it does not exist. Reads at most one
/// byte past the limit from the handle it opened, so swapping the file after
/// a size check cannot get a larger one read.
fn read_limited(path: &Path) -> Result<Option<Vec<u8>>, StoreError> {
    read_with(path, false)
}

/// [`read_limited`], and with `strict` only a regular file reached without a
/// symlink. On Unix the file is opened with `O_NOFOLLOW | O_NONBLOCK`, so a
/// symlink is refused and a FIFO without a writer does not block the open;
/// its type is then checked on the handle. The messages carry no path: they
/// cross IPC.
fn read_with(path: &Path, strict: bool) -> Result<Option<Vec<u8>>, StoreError> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    if strict {
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::custom_flags(
            &mut options,
            libc::O_NOFOLLOW | libc::O_NONBLOCK,
        );
        #[cfg(not(unix))]
        if std::fs::symlink_metadata(path).is_ok_and(|m| !m.is_file()) {
            return Err(StoreError::Corrupt(
                "the file is a link, not a regular file".to_owned(),
            ));
        }
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        #[cfg(unix)]
        Err(e) if strict && e.raw_os_error() == Some(libc::ELOOP) => {
            return Err(StoreError::Corrupt(
                "the file is a symbolic link, not a regular file".to_owned(),
            ));
        }
        Err(e) => return Err(e.into()),
    };
    if strict && !file.metadata()?.is_file() {
        return Err(StoreError::Corrupt(
            "the file is not a regular file".to_owned(),
        ));
    }
    let mut bytes = Vec::new();
    file.take(MAX_FILE + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FILE {
        return Err(StoreError::Corrupt(format!(
            "the file is larger than {} MiB",
            MAX_FILE / 1024 / 1024
        )));
    }
    Ok(Some(bytes))
}

/// Writes `bytes` to `path` so that readers see the old file or the new one.
/// The temporary file has an unguessable name and is created exclusively,
/// which also refuses to follow a symlink planted at that name.
fn write_atomic(path: &Path, bytes: &[u8], temp_name: &str) -> Result<(), StoreError> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)?;
    let name = path
        .file_name()
        .map_or_else(|| "hosts".into(), |n| n.to_string_lossy());
    let temp = dir.join(format!(".{name}.{temp_name}.tmp"));
    let result = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temp, path)?;
        // The rename is durable only once the directory entry is on disk.
        #[cfg(unix)]
        std::fs::File::open(dir)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result.map_err(StoreError::Io)
}

#[cfg(test)]
mod tests;

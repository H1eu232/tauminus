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
//!
//! Every writer of a file takes an exclusive lock on `<file>.lock` beside
//! it, from the version check through the rename, so two windows or two
//! processes cannot both pass the check and each replace the file.

mod format;
pub mod history;
mod history_backend;
pub mod install_runs;
pub mod interchange;
mod keychain;
mod layout;
pub mod preflight;
mod projects;
mod recordings;
mod sealed_stream;
pub mod sessions;
mod settings;
mod snippets;
pub mod state;
mod triggers;
mod trust;
pub mod vault;
mod vault_backend;
mod workspaces;

pub use format::{LeftoverOwner, TmuxLeftover};
// `TmuxReport` is defined below, beside the host store.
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
    BoxFuture, HostStore, ImportDeadline, ImportExpired, ImportPublicationUncertain, ProjectStore,
    SnippetStore, StoreError, StoreVersion, TriggerStore, TrustStore,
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
/// costs one read of the file per save, and runs under the writers' lock
/// (see [`replace_if`]).
#[derive(Debug, Clone)]
struct JsonFile {
    path: PathBuf,
    /// `None` until the first load or save.
    seen: Arc<Mutex<Option<Seen>>>,
    /// What the file holds, for messages.
    what: &'static str,
    /// Refuse a symlink or anything but a regular file at the path.
    strict: bool,
    pause: Pause,
    /// Runs once a timed save's temporary files are written and flushed,
    /// before its admission, in tests only.
    staged: Pause,
    admitted: Pause,
}

/// Runs between a save's version check and its write, in tests only, so a
/// test can hold one writer there while another tries to save.
#[derive(Clone, Default)]
struct Pause(#[cfg(test)] Option<Arc<dyn Fn() + Send + Sync>>);

impl Pause {
    #[cfg_attr(
        not(test),
        expect(clippy::unused_self, reason = "the hook exists in tests only")
    )]
    fn run(&self) {
        #[cfg(test)]
        if let Some(pause) = &self.0 {
            pause();
        }
    }
}

impl std::fmt::Debug for Pause {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Pause")
    }
}

impl JsonFile {
    fn new(path: PathBuf, what: &'static str) -> Self {
        Self {
            path,
            seen: Arc::default(),
            what,
            strict: false,
            pause: Pause::default(),
            staged: Pause::default(),
            admitted: Pause::default(),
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
        let (what, strict, pause) = (self.what, self.strict, self.pause.clone());
        blocking(move || {
            let mut seen = lock(&seen);
            let check = Check {
                what,
                strict,
                commit: None,
                expected: *seen,
                pause: &pause,
                before: None,
            };
            replace_if(&path, &check, &bytes, &temp_name)?;
            *seen = Some(Some(fingerprint(&bytes)));
            Ok(())
        })
        .await
    }
}

impl JsonFile {
    /// Parses the file with `parse`, or gives `empty` when it does not
    /// exist, with the version read. Keeps no baseline of its own: the
    /// caller holds the version with what it parsed, and hands it back to
    /// [`JsonFile::save_at`].
    async fn load_at<T: Send + 'static>(
        &self,
        empty: impl FnOnce() -> T + Send + 'static,
        parse: impl FnOnce(&[u8]) -> Result<T, String> + Send + 'static,
    ) -> Result<(T, StoreVersion), StoreError> {
        let path = self.path.clone();
        let (what, strict) = (self.what, self.strict);
        blocking(move || {
            let bytes = read_with(&path, strict)?;
            let version = StoreVersion(bytes.as_deref().map(fingerprint));
            let parsed = match bytes {
                None => empty(),
                Some(bytes) => parse(&bytes)
                    .map_err(|why| StoreError::Corrupt(format!("the {what}: {why}")))?,
            };
            Ok((parsed, version))
        })
        .await
    }

    /// Writes `bytes` if the file is still at version `read`, and returns
    /// the version written. A check against the version the caller read,
    /// never the last any caller read: a load in between that the caller
    /// did not take in must not let a stale write pass. One read of the
    /// file per save.
    /// `before` runs under the writers' lock once the version check passed
    /// and before the file is replaced. A stale writer, whose check fails,
    /// never runs it. It may name a companion file, which is written beside
    /// the file and renamed first: a timed save admits both renames at once
    /// (see [`Gate`]), so past the deadline it publishes neither.
    async fn save_at(
        &self,
        bytes: Result<Vec<u8>, serde_json::Error>,
        read: StoreVersion,
        before: Option<Arc<Before>>,
        deadline: Option<ImportDeadline>,
    ) -> Result<StoreVersion, StoreError> {
        let bytes = bytes.map_err(|e| StoreError::Io(std::io::Error::other(e)))?;
        if bytes.len() as u64 > MAX_FILE {
            return Err(StoreError::Io(std::io::Error::other(format!(
                "the {} would take {} MiB; the limit is {} MiB",
                self.what,
                bytes.len() / 1024 / 1024,
                MAX_FILE / 1024 / 1024
            ))));
        }
        let path = self.path.clone();
        let temp_name = new_id();
        let (what, strict, pause) = (self.what, self.strict, self.pause.clone());
        let at = deadline.as_ref().map(|d| d.at);
        let admission = at.map(|_| Arc::new(AtomicBool::new(false)));
        let writer = admission.clone();
        let (staged, admitted) = (self.staged.clone(), self.admitted.clone());
        let work = blocking(move || {
            let check = Check {
                commit: at.zip(writer.as_deref()).map(|(until, admission)| Commit {
                    until,
                    admission,
                    staged: &staged,
                    admitted: &admitted,
                }),
                what,
                strict,
                expected: Some(read.0),
                pause: &pause,
                before: before.as_deref().map(|f| f as &BeforeRef),
            };
            replace_if(&path, &check, &bytes, &temp_name)?;
            Ok(StoreVersion(Some(fingerprint(&bytes))))
        });
        let Some((until, admission)) = deadline.zip(admission) else {
            return work.await;
        };
        tokio::pin!(work);
        tokio::select! {
            result = &mut work => result,
            () = tokio::time::sleep_until(until.at) => {
                // A timeout wins before rename, or the rename wins and its
                // real result is returned after the directory flush.
                if admission.swap(true, Ordering::SeqCst) {
                    until.finalizing.notify_one();
                    work.await
                } else {
                    Err(ImportExpired::error().into())
                }
            }
        }
    }
}

/// Hosts kept in `path`, usually `hosts.json` in the app's config directory.
#[derive(Clone)]
pub struct JsonHostStore {
    file: JsonFile,
    notice: Arc<Mutex<TmuxNotice>>,
    /// Where the dropped settings wait until the notice is stored for good.
    sidecar: PathBuf,
    /// The clock a report's generation is taken from, in milliseconds.
    clock: Arc<dyn Fn() -> u64 + Send + Sync>,
    /// A test makes the host write fail right after the sidecar was written.
    fail_host_write: Arc<AtomicBool>,
}

impl std::fmt::Debug for JsonHostStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JsonHostStore")
            .field("file", &self.file)
            .finish_non_exhaustive()
    }
}

/// What a file written before version 17 held in the tmux settings this
/// build drops, with the generation that orders it against any other report
/// of the same settings: the clock's reading when this report was read from
/// the old file. A newer generation is a later reading, so it carries newer
/// values. The generation travels with the report to the sidecar and to the
/// notice row, and is what ownership is decided by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TmuxReport {
    /// What the report describes: a hash of the legacy fields and of the file
    /// version they were read from. The same old file read again, by any
    /// process at any time, gives the same identity, so a notice dismissed
    /// for it is not shown for it again. A different state gives another one.
    pub identity: String,
    pub generation: u64,
    pub items: Vec<TmuxLeftover>,
}

/// The tmux settings a file written before version 17 held, waiting for the
/// code that reports them.
#[derive(Debug, Default)]
struct TmuxNotice {
    /// The fingerprint of the file the last report came from: reading the
    /// same bytes again reports nothing, so it is one report per file state.
    reported: Option<u64>,
    /// What the code that shows the notice has not taken yet.
    pending: Option<TmuxReport>,
    /// The newest report this process knows that no notice has stored: a
    /// save writes it beside the file first, so a version 17 file never
    /// replaces the only copy of what an older file held. It is let go by
    /// generation, once a row of at least that generation is durable.
    unstored: Option<TmuxReport>,
    /// The highest generation seen in this process, the sidecar or a row. A
    /// new report is numbered above it, so a clock set back never makes a
    /// later reading look older than one already stored.
    highest: u64,
}

impl TmuxNotice {
    /// The generation of a reading taken at `clock`: the clock, and above
    /// every generation seen. O(1).
    fn next_generation(&mut self, clock: u64) -> u64 {
        let next = clock.max(self.highest.saturating_add(1));
        self.highest = next;
        next
    }

    /// Takes `report` as the newest this process knows, if it is newer than
    /// the one it holds. O(n).
    fn adopt_if_newer(&mut self, report: &TmuxReport) {
        self.highest = self.highest.max(report.generation);
        if self
            .unstored
            .as_ref()
            .is_none_or(|mine| report.generation > mine.generation)
        {
            self.unstored = Some(report.clone());
        }
    }
}

impl JsonHostStore {
    pub fn new(path: PathBuf) -> Self {
        let mut sidecar = path.clone().into_os_string();
        sidecar.push(".tmux-notice.json");
        Self {
            file: JsonFile::new(path, "host list"),
            notice: Arc::default(),
            sidecar: PathBuf::from(sidecar),
            clock: Arc::new(|| {
                // Milliseconds, and strictly increasing inside the process, so
                // two readings in the same millisecond still order.
                static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
                LAST.fetch_max(now, Ordering::SeqCst);
                LAST.fetch_add(1, Ordering::SeqCst) + 1
            }),
            fail_host_write: Arc::default(),
        }
    }

    /// The same store with its own clock for generations. For tests.
    #[must_use]
    pub fn with_clock(mut self, clock: impl Fn() -> u64 + Send + Sync + 'static) -> Self {
        self.clock = Arc::new(clock);
        self
    }

    /// Makes the next host write fail after the sidecar was written, as a
    /// disk error before the rename does. For tests.
    #[doc(hidden)]
    pub fn fail_host_write_after_sidecar(&self, fail: bool) {
        self.fail_host_write.store(fail, Ordering::SeqCst);
    }

    /// A row holds this generation: later reports are numbered above it.
    /// O(1).
    pub fn observe_tmux_generation(&self, generation: u64) {
        let mut notice = self.notice.lock().unwrap_or_else(PoisonError::into_inner);
        notice.highest = notice.highest.max(generation);
    }

    /// The notice built from the report of this `generation` is stored for
    /// good: the row holds a generation at least that new, durably. What this
    /// process holds, and the copy beside the file, are let go only if they
    /// are not newer than that: a newer report, read in the meantime or by
    /// another process, stays for its own notice. Call it only after the write
    /// succeeded. O(1).
    pub fn mark_tmux_report_stored(&self, generation: u64) {
        let mut notice = self.notice.lock().unwrap_or_else(PoisonError::into_inner);
        if notice
            .unstored
            .as_ref()
            .is_some_and(|mine| mine.generation <= generation)
        {
            notice.unstored = None;
        }
        if notice
            .pending
            .as_ref()
            .is_some_and(|mine| mine.generation <= generation)
        {
            notice.pending = None;
        }
        drop(notice);
        // Under the writers' lock, so a save that writes a newer sidecar is
        // either before this check or after the removal.
        let Ok(_lock) = lock_writers(&self.file.path, "host list") else {
            return;
        };
        if read_notice_sidecar(&self.sidecar, (self.clock)())
            .is_none_or(|kept| kept.generation <= generation)
        {
            let _ = std::fs::remove_file(&self.sidecar);
        }
    }

    /// What the loaded file held in the `tmux` and tmux-tabs settings this
    /// build drops, once per state of the file, with its generation. The next
    /// save writes version 17 without them, so a later load reports nothing.
    /// O(H + G).
    pub fn take_tmux_report(&self) -> Option<TmuxReport> {
        self.notice
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pending
            .take()
    }

    /// The generation of the newest report this process holds that no notice
    /// has stored, if any. For tests.
    #[doc(hidden)]
    pub fn unstored_generation(&self) -> Option<u64> {
        self.notice
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .unstored
            .as_ref()
            .map(|r| r.generation)
    }

    /// The generation of the report beside the host file, if any. For tests.
    #[doc(hidden)]
    pub fn sidecar_generation(&self) -> Option<u64> {
        read_notice_sidecar(&self.sidecar, (self.clock)()).map(|r| r.generation)
    }

    /// The items of [`take_tmux_report`](Self::take_tmux_report).
    pub fn take_tmux_notice(&self) -> Vec<TmuxLeftover> {
        self.take_tmux_report().map_or_else(Vec::new, |r| r.items)
    }
}

impl JsonHostStore {
    fn save_host<'a>(
        &'a self,
        inventory: &'a Inventory,
        read: StoreVersion,
        deadline: Option<ImportDeadline>,
    ) -> BoxFuture<'a, Result<StoreVersion, StoreError>> {
        // Serialize here, write on the blocking pool. O(H + G).
        let bytes = format::to_json(inventory);
        let sidecar = self.sidecar.clone();
        let notice = Arc::clone(&self.notice);
        let fail = Arc::clone(&self.fail_host_write);
        let now = Arc::clone(&self.clock);
        Box::pin(async move {
            // The file is about to lose the settings an older version held:
            // what the notice still needs goes beside it first, under the
            // same lock and after the version check, so a writer whose file
            // changed under it never replaces a newer report. Which report
            // is by generation alone: the newest of this process's and the
            // one beside the file is written, and the process carries it on.
            // The file it was saved with does not matter, so a host write
            // that then fails leaves a report that any process finds.
            // The hook only picks the report and serializes it: the sidecar
            // is written by `replace_if` with the host file, and a timed
            // import renames neither unless the save is admitted.
            let before: Arc<Before> = Arc::new(move || {
                let mut notice = notice.lock().unwrap_or_else(PoisonError::into_inner);
                if notice.unstored.is_none() {
                    return Ok(Prepared::default());
                }
                if let Some(kept) = read_notice_sidecar(&sidecar, now()) {
                    notice.adopt_if_newer(&kept);
                }
                let Some(report) = &notice.unstored else {
                    return Ok(Prepared::default());
                };
                let bytes = notice_sidecar_bytes(report)?;
                drop(notice);
                Ok(Prepared {
                    companion: Some((sidecar.clone(), bytes)),
                    fail_after_companion: fail.swap(false, Ordering::SeqCst),
                })
            });
            self.file.save_at(bytes, read, Some(before), deadline).await
        })
    }
}

impl HostStore for JsonHostStore {
    fn load(&self) -> BoxFuture<'_, Result<(Inventory, StoreVersion), StoreError>> {
        let notice = Arc::clone(&self.notice);
        let sidecar = self.sidecar.clone();
        let clock = Arc::clone(&self.clock);
        Box::pin(self.file.load_at(Inventory::default, move |bytes| {
            let (inventory, dropped) = format::from_json_reporting(bytes)?;
            let mut notice = notice.lock().unwrap_or_else(PoisonError::into_inner);
            let seen = fingerprint(bytes);
            let kept = read_notice_sidecar(&sidecar, clock());
            if dropped.is_empty() {
                notice.reported = None;
                // A report a save kept beside the file, not yet stored. The
                // newest generation wins, whichever file it was saved with: a
                // process that reloads carries the newer one on.
                if let Some(kept) = &kept {
                    if notice.unstored.is_none() {
                        notice.pending = Some(kept.clone());
                    }
                    notice.adopt_if_newer(kept);
                }
            } else if notice.reported != Some(seen) {
                notice.reported = Some(seen);
                if let Some(kept) = &kept {
                    notice.highest = notice.highest.max(kept.generation);
                }
                let read = TmuxReport {
                    identity: report_identity(file_version(bytes), &dropped),
                    generation: notice.next_generation(clock()),
                    items: dropped,
                };
                // A report beside the file that is newer than this reading
                // is the one to carry.
                let newest = match &kept {
                    Some(kept) if kept.generation > read.generation => kept.clone(),
                    _ => read,
                };
                notice.pending = Some(newest.clone());
                notice.adopt_if_newer(&newest);
            }
            Ok(inventory)
        }))
    }

    fn save<'a>(
        &'a self,
        inventory: &'a Inventory,
        read: StoreVersion,
    ) -> BoxFuture<'a, Result<StoreVersion, StoreError>> {
        self.save_host(inventory, read, None)
    }

    fn save_by<'a>(
        &'a self,
        inventory: &'a Inventory,
        read: StoreVersion,
        deadline: ImportDeadline,
    ) -> BoxFuture<'a, Result<StoreVersion, StoreError>> {
        self.save_host(inventory, read, Some(deadline))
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
                let check = Check {
                    commit: None,
                    what: "sync review list",
                    strict: false,
                    expected: Some(read.0),
                    pause: &Pause::default(),
                    before: None,
                };
                replace_if(&path, &check, &bytes, &temp_name)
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

/// How long a save waits for another writer of the same file. A save of
/// 10 000 hosts takes 44 ms; the rest covers a slow disk's flush.
pub(crate) const LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// What a save checks before it writes.
struct Check<'a> {
    commit: Option<Commit<'a>>,
    /// What the file holds, for messages.
    what: &'static str,
    strict: bool,
    /// The version the file must still be at; `None` writes without a
    /// check (a store's first save before any load).
    expected: Option<Seen>,
    pause: &'a Pause,
    /// Runs under the lock, after the version check and before the file is
    /// replaced: a writer whose check failed never reaches it.
    before: Option<&'a BeforeRef>,
}

/// The deadline of a timed save and the admission it shares with the timer
/// in [`JsonFile::save_at`].
#[derive(Clone, Copy)]
struct Commit<'a> {
    until: tokio::time::Instant,
    admission: &'a AtomicBool,
    staged: &'a Pause,
    admitted: &'a Pause,
}

/// What a save's hook adds: a companion file, its path and bytes, renamed
/// right before the file itself.
#[derive(Default)]
struct Prepared {
    companion: Option<(PathBuf, Vec<u8>)>,
    /// Fails the save after the companion's rename, as a disk error before
    /// the file's rename does. For tests.
    fail_after_companion: bool,
}

/// A hook a save runs under the lock before it replaces the file.
type Before = dyn Fn() -> std::io::Result<Prepared> + Send + Sync;
type BeforeRef = dyn Fn() -> std::io::Result<Prepared> + Sync;

/// The admission of one timed save, taken once, after every temporary file
/// is written and flushed and right before the first rename. Past the
/// deadline the timer has taken it (see [`JsonFile::save_at`]), and nothing
/// is renamed. An untimed save is always admitted.
struct Gate<'a> {
    commit: Option<Commit<'a>>,
}

impl<'a> Gate<'a> {
    fn new(commit: Option<Commit<'a>>) -> Self {
        Self { commit }
    }

    fn timed(&self) -> bool {
        self.commit.is_some()
    }

    /// Admits the save, or fails with [`ImportExpired`] past its deadline.
    fn admit(&self) -> std::io::Result<()> {
        let Some(commit) = self.commit else {
            return Ok(());
        };
        commit.staged.run();
        if tokio::time::Instant::now() >= commit.until
            || commit.admission.swap(true, Ordering::SeqCst)
        {
            return Err(ImportExpired::error());
        }
        commit.admitted.run();
        Ok(())
    }
}

/// Replaces `path` with `bytes` if it still holds `check.expected`, under
/// the writers' lock: the check, the temporary files, their flush, the
/// renames and the directory's flush happen with no other writer between
/// them. The hook's companion, if any, is written and flushed with the file,
/// then the save is admitted once, then the companion is renamed, then the
/// file. A refused admission removes both temporary files. The lock drops on
/// every return.
fn replace_if(
    path: &Path,
    check: &Check<'_>,
    bytes: &[u8],
    temp_name: &str,
) -> Result<(), StoreError> {
    let _lock = lock_writers(path, check.what)?;
    if check
        .commit
        .is_some_and(|commit| tokio::time::Instant::now() >= commit.until)
    {
        return Err(ImportExpired::error().into());
    }
    if let Some(expected) = check.expected
        && read_with(path, check.strict)?.as_deref().map(fingerprint) != expected
    {
        return Err(StoreError::Conflict);
    }
    check.pause.run();
    let prepared = check.before.map(|before| before()).transpose()?;
    let prepared = prepared.unwrap_or_default();
    let companion = prepared
        .companion
        .as_ref()
        .map(|(path, bytes)| Staged::write(path, bytes, &new_id()))
        .transpose()?;
    let staged = Staged::write(path, bytes, temp_name)?;
    let gate = Gate::new(check.commit);
    gate.admit()?;
    if let Some(companion) = companion {
        let dir = companion.dir().to_owned();
        companion.rename()?;
        sync_directory(&dir)?;
    }
    if prepared.fail_after_companion {
        return Err(std::io::Error::other("the host file could not be written").into());
    }
    publish(staged, bytes, &gate, sync_directory)
}

/// An exclusive lock on `<path>.lock`, held until the handle drops; every
/// writer of `path` takes it. The data file cannot carry the lock: a rename
/// replaces it, and the next writer would lock the new file while the
/// previous one still holds the old. The lock file holds nothing and is
/// never removed, since removing it would let two writers lock two files.
///
/// `File::try_lock` is `flock(LOCK_EX)` on Unix and `LockFileEx` on
/// Windows, held per open handle, so two stores in one process exclude
/// each other as two processes do. Waits at most [`LOCK_WAIT`], then fails
/// with [`std::io::ErrorKind::TimedOut`]; a file system without locks fails
/// at once. Either way the caller writes nothing. Runs on a blocking thread.
pub(crate) fn lock_writers(path: &Path, what: &str) -> std::io::Result<std::fs::File> {
    let mut name = path.as_os_str().to_owned();
    name.push(".lock");
    if let Some(dir) = path.parent() {
        // Private, as `write_atomic` makes it: this may create it first.
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(dir)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.create(true).truncate(false).write(true);
    // A link or a FIFO planted at the name is refused, not followed or
    // waited on.
    #[cfg(unix)]
    {
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        std::os::unix::fs::OpenOptionsExt::custom_flags(
            &mut options,
            libc::O_NOFOLLOW | libc::O_NONBLOCK,
        );
    }
    let lock = options.open(PathBuf::from(name))?;
    if !lock.metadata()?.is_file() {
        return Err(std::io::Error::other("the lock file is not a regular file"));
    }
    let deadline = std::time::Instant::now() + LOCK_WAIT;
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(lock),
            Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "saves run on a blocking thread, never on an async worker"
                )]
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("another Tauminus window is saving the {what}; try again"),
                ));
            }
            Err(std::fs::TryLockError::Error(e)) => return Err(e),
        }
    }
}

/// Writes `bytes` to `path` so that readers see the old file or the new one.
/// The temporary file has an unguessable name and is created exclusively,
/// which also refuses to follow a symlink planted at that name.
fn write_atomic(path: &Path, bytes: &[u8], temp_name: &str) -> Result<(), StoreError> {
    write_atomic_by(path, bytes, temp_name, &Gate::new(None), sync_directory)
}

fn sync_directory(dir: &Path) -> std::io::Result<()> {
    // A directory cannot be opened for a flush on Windows.
    #[cfg(unix)]
    std::fs::File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

fn write_atomic_by(
    path: &Path,
    bytes: &[u8],
    temp_name: &str,
    gate: &Gate<'_>,
    sync: impl FnOnce(&Path) -> std::io::Result<()>,
) -> Result<(), StoreError> {
    let staged = Staged::write(path, bytes, temp_name)?;
    gate.admit()?;
    publish(staged, bytes, gate, sync)
}

/// Renames a written and flushed temporary file over its path, then flushes
/// the directory. A timed save that fails here may have published.
fn publish(
    staged: Staged,
    bytes: &[u8],
    gate: &Gate<'_>,
    sync: impl FnOnce(&Path) -> std::io::Result<()>,
) -> Result<(), StoreError> {
    let dir = staged.dir().to_owned();
    // A reported rename failure can be a lost acknowledgement. Once
    // rename succeeded, any directory flush failure can leave the new file visible.
    staged.rename().map_err(|error| {
        if gate.timed() {
            ImportPublicationUncertain::error(error)
        } else {
            error
        }
    })?;
    // A successful rename published these exact bytes for ordinary edits too.
    sync(&dir).map_err(|error| {
        ImportPublicationUncertain::after_rename(error, StoreVersion(Some(fingerprint(bytes))))
    })?;
    Ok(())
}

/// A temporary file beside `path`, written and flushed, removed on drop
/// unless renamed over `path`. Its name is unguessable and it is created
/// exclusively, which also refuses to follow a symlink planted at that name.
struct Staged {
    temp: PathBuf,
    path: PathBuf,
    renamed: bool,
}

impl Staged {
    fn write(path: &Path, bytes: &[u8], temp_name: &str) -> std::io::Result<Self> {
        let dir = path.parent().unwrap_or_else(|| Path::new("."));
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(dir)?;
        let name = path
            .file_name()
            .map_or_else(|| "hosts".into(), |n| n.to_string_lossy());
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let temp = dir.join(format!(".{name}.{temp_name}.tmp"));
        let mut file = options.open(&temp)?;
        // Ours from here: the drop removes it on any error. A file that was
        // already at the name is never removed.
        let staged = Self {
            temp,
            path: path.to_owned(),
            renamed: false,
        };
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(staged)
    }

    fn dir(&self) -> &Path {
        self.path.parent().unwrap_or_else(|| Path::new("."))
    }

    fn rename(mut self) -> std::io::Result<()> {
        std::fs::rename(&self.temp, &self.path)?;
        self.renamed = true;
        Ok(())
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        if !self.renamed {
            let _ = std::fs::remove_file(&self.temp);
        }
    }
}

#[cfg(test)]
mod tests;

/// One leftover as the sidecar keeps it.
#[derive(serde::Serialize, serde::Deserialize)]
struct KeptLeftover {
    group: bool,
    id: String,
    session: Option<String>,
    tabs: Option<bool>,
}

/// What the sidecar holds: the report and its generation.
#[derive(serde::Serialize, serde::Deserialize)]
struct KeptReport {
    #[serde(default)]
    identity: String,
    generation: u64,
    items: Vec<KeptLeftover>,
}

/// The sidecar's bytes for `report`. `replace_if` writes them next to
/// `hosts.json` by replacing a temporary file, so a crash leaves the old copy
/// or the new one. O(n).
fn notice_sidecar_bytes(report: &TmuxReport) -> std::io::Result<Vec<u8>> {
    let kept = KeptReport {
        identity: report.identity.clone(),
        generation: report.generation,
        items: report
            .items
            .iter()
            .map(|l| KeptLeftover {
                group: l.owner == LeftoverOwner::Group,
                id: l.id.clone(),
                session: l.session.clone(),
                tabs: l.tabs,
            })
            .collect(),
    };
    serde_json::to_vec(&kept).map_err(std::io::Error::other)
}

/// How far past the clock a report's generation may be, in milliseconds. A
/// larger one cannot come from this app and would hide every later report.
const GENERATION_SLACK: u64 = 30 * 24 * 60 * 60 * 1000;

/// The `version` a hosts file declares, 0 when it does not.
fn file_version(bytes: &[u8]) -> u64 {
    serde_json::from_slice::<serde_json::Value>(bytes)
        .ok()
        .and_then(|v| v.get("version").and_then(serde_json::Value::as_u64))
        .unwrap_or(0)
}

/// FNV-1a over `bytes` from `basis`. Fixed by its definition, so a value kept
/// on disk reads the same in any build. O(n).
fn fnv1a(basis: u64, bytes: &[u8]) -> u64 {
    bytes.iter().fold(basis, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// The identity of a report: 128 bits as 32 hex digits, from the file version
/// and the fields the report holds, in an order that does not depend on how
/// the file listed them. Not the clock, not the process. O(n log n).
fn report_identity(version: u64, items: &[TmuxLeftover]) -> String {
    let mut lines: Vec<String> = items
        .iter()
        .map(|l| {
            format!(
                "{}|{}|{:?}|{:?}",
                u8::from(l.owner == LeftoverOwner::Host),
                l.id,
                l.session,
                l.tabs
            )
        })
        .collect();
    lines.sort();
    let text = format!("v{version}\n{}", lines.join("\n"));
    format!(
        "{:016x}{:016x}",
        fnv1a(0xcbf2_9ce4_8422_2325, text.as_bytes()),
        fnv1a(0x8422_2325_cbf2_9ce4, text.as_bytes())
    )
}

/// A control character, or one that reorders or hides the text around it.
fn hides_text(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// The most leftovers a sidecar may hold.
const MAX_KEPT: usize = 100_000;

/// The report a save kept beside the file, if it is there and reads. A file
/// that does not read is ignored. O(n).
fn read_notice_sidecar(path: &Path, now: u64) -> Option<TmuxReport> {
    // A regular file reached without a link, opened so a FIFO planted there
    // does not block: the notice is locked while this reads.
    let text = read_with(path, true).ok()??;
    let kept: KeptReport = serde_json::from_slice(&text).ok()?;
    if kept.generation > now.saturating_add(GENERATION_SLACK) || kept.items.len() > MAX_KEPT {
        return None;
    }
    // Text from a file anyone with the folder can write is cleaned as the
    // hosts file's own is: a session name of the characters a name may hold,
    // an id of at most 128 characters.
    let items: Vec<TmuxLeftover> = kept
        .items
        .into_iter()
        .map(|k| TmuxLeftover {
            owner: if k.group {
                LeftoverOwner::Group
            } else {
                LeftoverOwner::Host
            },
            id: k.id.chars().filter(|c| !hides_text(*c)).take(128).collect(),
            session: k.session.map(|name| {
                let valid = name.len() <= 64
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
                if valid { name } else { "invalid".to_owned() }
            }),
            tabs: k.tabs,
        })
        .collect();
    // A copy from before reports had an identity gets the one its items give.
    let identity = if kept.identity.is_empty() || kept.identity.len() > 64 {
        report_identity(0, &items)
    } else {
        kept.identity
            .chars()
            .filter(char::is_ascii_hexdigit)
            .collect()
    };
    (!items.is_empty()).then_some(TmuxReport {
        identity,
        generation: kept.generation,
        items,
    })
}

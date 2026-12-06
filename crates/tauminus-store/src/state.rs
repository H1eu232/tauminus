// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! `state.db`: the SQLite adapter of [`StateStore`] (ADR 0042).
//!
//! Plain SQLite in WAL mode with no cipher: the file holds layout and
//! status, no secret. One connection lives on one writer thread. Every call,
//! read or write, is a job on that thread's queue, so calls apply in the
//! order they were made and a read-modify-write step cannot interleave with
//! another write.
//!
//! Durability: the connection runs with `synchronous=NORMAL` in WAL mode.
//! Every transaction is atomic, so a crash or a power loss never leaves half
//! of a write. A power loss (not a process crash) may drop the last
//! transactions that were committed but not yet synced, such as the latest
//! layout, session record or seen-mark write. Per-commit durability is not
//! promised, except through `StateStore::make_durable`, a full WAL
//! checkpoint that the settings migration uses before it lets the webview
//! delete the old copy of a value. The quarantine record is different: it and the folder are
//! flushed before the step they order (see `files::sync_dir`).
//!
//! Queue policy: the queue holds [`QUEUE_JOBS`] jobs. A call made while it is
//! full is not queued and fails at once with [`StateError::Busy`]; it never
//! waits, so an async worker is never blocked by a slow disk. Reads share the
//! queue, so a burst of writes can make a read fail with `Busy` too. A job
//! that runs longer than [`JOB_BUDGET`] is interrupted (a runaway statement
//! cannot hold the writer for good).
//!
//! Files: the folder is created 0700 and every file this store creates is
//! 0600. An exclusive lock on `state.db.lock` is held from the start of open
//! to the drop of the store, so a second window or process gets
//! [`StateError::InUse`]. A link or a non-regular file at any of the store's
//! names is refused. A file is moved only with [`files::move_no_replace`], so
//! a move never replaces a file. SQLite runs with a untrusted-schema setting
//! off, defensive mode on, cell-size checks and a page limit; the schema must
//! match the migrations exactly (no view, trigger or extra object), else the
//! file is treated as foreign and quarantined.
//!
//! The schema version is `user_version`. [`SqliteStateStore::open`]:
//!
//! 1. resumes a quarantine from its record, if one exists (see below);
//! 2. examines an existing file on a copy, so the real files are not touched: a newer
//!    version is refused in place with [`StateError::NewerVersion`], a file
//!    that is not a database or fails `integrity_check` is quarantined, and
//!    any other failure is a retryable error that moves nothing;
//! 3. migrates forward in one transaction. A failure rolls back. If the file
//!    still passes `integrity_check` it stays in place with
//!    [`StateError::Migration`]; only confirmed corruption quarantines.
//!
//! A quarantine keeps `state.db.quarantine` through four phases: renaming,
//! creating the fresh database (built under a temporary name and renamed into
//! place, so a half-written file is never reused), notice pending, and done.
//! The record is removed only by [`StateStore::dismiss_notice`]. Every open
//! reports the notice while the record exists.
//!
//! Complexity: a read or write by key is O(log n) in the rows of its table.
//! A write that adds a row to a capped table also counts the table, O(cap)
//! with cap at most 10 000 (a bounded constant, not a scan of the whole
//! file). List loads are O(rows) and refuse more rows than their cap. Open is O(size of the
//! file) for the integrity check: about 150 ms at 140 MiB. Dropping the store
//! waits for the queued jobs and the writer to finish, so drop it on a
//! blocking thread, not on an async worker, when the queue may be long.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rusqlite::config::DbConfig;
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use tauminus_app::ports::BoxFuture;
use tauminus_app::state::{
    DeviceClass, InstallRunRecord, InventoryCacheRecord, MAX_ID_BYTES, MAX_INSTALL_RUNS,
    MAX_INVENTORY_HOSTS, MAX_LAYOUT_BYTES, MAX_MAPPINGS, MAX_NAME_BYTES, MAX_NAMED_TABS,
    MAX_PANE_TREE_BYTES, MAX_PATH_BYTES, MAX_RECENT_KINDS, MAX_RECENTS_PER_KIND, MAX_SEEN_MARKS,
    MAX_SESSION_ROW_BYTES, MAX_SESSIONS, MAX_SETTING_BYTES, MAX_SETTINGS, MAX_TABS, MAX_WORKSPACES,
    ProjectSelectionRecord, QuarantineNotice, RecentRecord, SessionRecord, StateError, StateStore,
    TabRecord, WorkspaceRecord, WorkspaceSet, check_import, check_inventory, check_key,
    check_layout, check_lookup, check_pane_tree, check_seen, check_set, check_setting,
};
use tauminus_app::workspaces::CURRENT_WORKSPACE;

mod files;
mod schema;
#[cfg(test)]
mod tests;

use files::{Cause, Health, Phase, Record, state_error};

/// Jobs the writer's queue holds before a call fails with `Busy`.
pub const QUEUE_JOBS: usize = 1024;
/// Bytes of payload the queue may hold at once, next to the job count. The
/// largest single call (a replacement of 2 000 tabs with 64 KiB pane trees)
/// is about 150 MB, so one such call fits and a second waits for it.
pub const PENDING_BYTES: usize = 256 * 1024 * 1024;
/// How long one job may run before SQLite is told to interrupt it.
pub const JOB_BUDGET: Duration = Duration::from_secs(10);

type Job = Box<dyn FnOnce(&mut Connection) + Send>;

/// An opened `state.db`, and the quarantine notice still pending, if any.
#[derive(Debug)]
pub struct StateOpened {
    pub store: SqliteStateStore,
    /// Set by every open while a finished quarantine has not been dismissed,
    /// so each window can show it (ADR 0042).
    pub notice: Option<QuarantineNotice>,
}

/// The SQLite state store. Dropping it closes the connection after the
/// queued jobs have run, then releases the lock.
#[derive(Debug)]
pub struct SqliteStateStore {
    dir: PathBuf,
    queue: Option<mpsc::SyncSender<Job>>,
    writer: Option<JoinHandle<()>>,
    /// How long a job may run, in milliseconds.
    budget_ms: Arc<AtomicU64>,
    /// Payload bytes of the jobs in the queue, and the most it may hold.
    pending: Arc<AtomicUsize>,
    pending_budget: Arc<AtomicUsize>,
    /// Held until the writer stops, then explicitly unlocked before the file drops.
    lock: File,
}

impl SqliteStateStore {
    /// Opens `state.db` in `dir`, creating the folder (0700) and the file
    /// (0600). Blocking: call it off the async workers.
    ///
    /// # Errors
    /// [`StateError::InUse`] when another window holds the file;
    /// [`StateError::NewerVersion`] for a file a newer build wrote (left
    /// untouched); [`StateError::Migration`] or [`StateError::Unavailable`]
    /// for a healthy file that cannot be used now (left in place);
    /// [`StateError::Quarantine`] when a damaged file could not be set aside.
    pub fn open(dir: &Path) -> Result<StateOpened, StateError> {
        Self::open_at(dir, now_secs())
    }

    /// [`open`](Self::open) with the clock given, for the quarantine's name.
    ///
    /// # Errors
    /// As [`open`](Self::open).
    pub fn open_at(dir: &Path, now_secs: u64) -> Result<StateOpened, StateError> {
        Self::open_with(dir, now_secs, false)
    }

    /// Starts empty on the user's choice after a refusal: quarantines the
    /// existing file with its WAL and shm file, then creates a fresh one.
    ///
    /// # Errors
    /// As [`open`](Self::open).
    pub fn start_empty(dir: &Path, now_secs: u64) -> Result<StateOpened, StateError> {
        Self::open_with(dir, now_secs, true)
    }

    fn open_with(dir: &Path, now_secs: u64, reset: bool) -> Result<StateOpened, StateError> {
        create_dir_private(dir)?;
        let lock = lock(dir)?;
        files::check_regular(dir)?;
        // Starting empty also clears what stops a start: a record that
        // cannot be read, or one whose resume fails, is moved aside and
        // listed in the notice. Nothing is deleted.
        let mut earlier: Vec<String> = Vec::new();
        let mut record = match files::read_record(dir) {
            Ok(record) => record,
            Err(_) if reset => {
                earlier.push(files::archive_record(dir, now_secs)?);
                None
            }
            Err(error) => return Err(error),
        };
        let mut fresh_made = false;
        let mut resumed = false;
        if reset && let Some(current) = record.clone().filter(|r| r.phase != Phase::NoticePending) {
            if let Ok((done, made)) = advance(dir, current.clone()) {
                fresh_made = made;
                resumed = true;
                record = Some(done);
            } else {
                // The record is archived, so what it did is carried forward:
                // its own paths and every file already moved under its
                // stamp, which the record may not yet list. Files still at
                // their original names are moved by the quarantine below.
                // A set keeps this linear in the paths.
                let mut seen: std::collections::HashSet<String> = earlier.iter().cloned().collect();
                for path in current
                    .paths
                    .iter()
                    .cloned()
                    .chain(files::archived_paths(dir, &current.stamp))
                {
                    if seen.insert(path.clone()) {
                        earlier.push(path);
                    }
                }
                earlier.push(files::archive_record(dir, now_secs)?);
                record = None;
            }
        }
        if record.is_none()
            || record
                .as_ref()
                .is_some_and(|r| r.phase == Phase::NoticePending)
        {
            files::remove_stray_creating(dir);
        }
        if !resumed
            && record
                .as_ref()
                .is_none_or(|r| r.phase == Phase::NoticePending)
            && (files::any_exists(dir) || (reset && !earlier.is_empty()))
        {
            let damaged = reset || {
                // Sidecars without a main file are quarantined too: a WAL
                // can hold committed transactions.
                !files::main_path(dir).exists() || files::diagnose(dir)? != Health::Healthy
            };
            if damaged {
                earlier.extend(record.take().map(|r| r.paths).unwrap_or_default());
                record = Some(files::begin(dir, now_secs, std::mem::take(&mut earlier))?);
            }
        }
        if let Some(current) = record.take() {
            if current.phase == Phase::NoticePending {
                // Shown only once the record is known durable, as in the
                // other phases.
                files::sync_dir(dir)?;
                record = Some(current);
            } else {
                let (current, made) = advance(dir, current)?;
                fresh_made = fresh_made || made;
                record = Some(current);
            }
        }
        let conn = match connect(&files::main_path(dir)) {
            Ok(conn) => conn,
            Err(failure) => match failure.corrupt() {
                // A file that was healthy a moment ago and now migrates into
                // corruption evidence: set it aside once. A fresh file that
                // fails is an environment problem and is not moved.
                Some(_) if !fresh_made => {
                    let started = begin(dir, now_secs, record.take())?;
                    let (current, _) = advance(dir, started)?;
                    record = Some(current);
                    connect(&files::main_path(dir)).map_err(Failure::into_error)?
                }
                _ => return Err(failure.into_error()),
            },
        };
        let notice = record.as_ref().map(|r| r.notice(dir));
        Ok(StateOpened {
            store: Self::spawn(dir.to_path_buf(), conn, lock),
            notice,
        })
    }

    fn spawn(dir: PathBuf, mut conn: Connection, lock: File) -> Self {
        let (queue, jobs) = mpsc::sync_channel::<Job>(QUEUE_JOBS);
        let budget_ms = Arc::new(AtomicU64::new(
            u64::try_from(JOB_BUDGET.as_millis()).unwrap_or(u64::MAX),
        ));
        let deadline = Arc::new(AtomicU64::new(u64::MAX));
        let base = Instant::now();
        let elapsed = move || u64::try_from(base.elapsed().as_millis()).unwrap_or(u64::MAX);
        {
            let deadline = Arc::clone(&deadline);
            // Called every 1000 SQLite virtual-machine steps; true interrupts.
            let _ = conn.progress_handler(
                1000,
                Some(move || elapsed() > deadline.load(Ordering::Relaxed)),
            );
        }
        let budget = Arc::clone(&budget_ms);
        let writer = std::thread::Builder::new()
            .name("tauminus-state".into())
            .spawn(move || {
                for job in jobs {
                    let limit = elapsed().saturating_add(budget.load(Ordering::Relaxed));
                    deadline.store(limit, Ordering::Relaxed);
                    job(&mut conn);
                    deadline.store(u64::MAX, Ordering::Relaxed);
                }
            })
            .ok();
        Self {
            dir,
            queue: Some(queue),
            writer,
            budget_ms,
            pending: Arc::new(AtomicUsize::new(0)),
            pending_budget: Arc::new(AtomicUsize::new(PENDING_BYTES)),
            lock,
        }
    }

    /// Queues `work` now and returns the future of its result. A full queue
    /// fails the call with `Busy` without waiting.
    fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Connection) -> Result<T, StateError> + Send + 'static,
    ) -> BoxFuture<'_, Result<T, StateError>> {
        self.run_sized(0, work)
    }

    /// [`run`](Self::run) for a call that carries `bytes` of payload. The
    /// bytes count against [`PENDING_BYTES`] from admission until the job has
    /// run or was dropped: past the budget the call fails with `Busy`, or
    /// with `Limit` when it alone is over the budget. The caller has checked
    /// the payload's bounds first, so a refused call is never queued.
    fn run_sized<T: Send + 'static>(
        &self,
        bytes: usize,
        work: impl FnOnce(&mut Connection) -> Result<T, StateError> + Send + 'static,
    ) -> BoxFuture<'_, Result<T, StateError>> {
        let reservation = match self.reserve(bytes) {
            Ok(reservation) => reservation,
            Err(error) => return Box::pin(std::future::ready(Err(error))),
        };
        let (reply, answer) = tokio::sync::oneshot::channel();
        let job: Job = Box::new(move |conn| {
            let _held = reservation;
            let _ = reply.send(work(conn));
        });
        let sent = match &self.queue {
            Some(queue) => match queue.try_send(job) {
                Ok(()) => Ok(()),
                Err(mpsc::TrySendError::Full(_)) => Err(StateError::Busy),
                Err(mpsc::TrySendError::Disconnected(_)) => Err(StateError::Closed),
            },
            None => Err(StateError::Closed),
        };
        Box::pin(async move {
            sent?;
            answer.await.unwrap_or(Err(StateError::Closed))
        })
    }

    fn reserve(&self, bytes: usize) -> Result<Reservation, StateError> {
        let budget = self.pending_budget.load(Ordering::Relaxed);
        if bytes > budget {
            return Err(StateError::Limit {
                what: "bytes of one call",
                max: budget,
            });
        }
        let mut current = self.pending.load(Ordering::Relaxed);
        loop {
            if current.saturating_add(bytes) > budget {
                return Err(StateError::Busy);
            }
            match self.pending.compare_exchange_weak(
                current,
                current + bytes,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    return Ok(Reservation {
                        pending: Arc::clone(&self.pending),
                        bytes,
                    });
                }
                Err(seen) => current = seen,
            }
        }
    }

    /// Sets the payload bytes the queue may hold. The default is
    /// [`PENDING_BYTES`].
    pub fn set_pending_budget(&self, bytes: usize) {
        self.pending_budget.store(bytes, Ordering::Relaxed);
    }

    /// Sets how long one job may run before it is interrupted. The default is
    /// [`JOB_BUDGET`].
    pub fn set_job_budget(&self, budget: Duration) {
        self.budget_ms.store(
            u64::try_from(budget.as_millis()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
    }
}

impl Drop for SqliteStateStore {
    fn drop(&mut self) {
        self.queue = None;
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
        if let Err(error) = self.lock.unlock() {
            tracing::warn!(path = %self.dir.display(), error = %error, "cannot release state store lock");
        }
    }
}

/// Payload bytes held against the queue's budget until dropped.
struct Reservation {
    pending: Arc<AtomicUsize>,
    bytes: usize,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.pending.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

/// A call refused before it was queued.
fn refuse<T: Send + 'static>(error: StateError) -> BoxFuture<'static, Result<T, StateError>> {
    Box::pin(std::future::ready(Err(error)))
}

/// Checks a call's bounds before it is queued, so an invalid payload is
/// never held by the queue.
macro_rules! early {
    ($check:expr) => {
        match $check {
            Ok(value) => value,
            Err(error) => return refuse(error),
        }
    };
}

fn tab_bytes(tab: &TabRecord) -> usize {
    len(&tab.id)
        + len(&tab.workspace_id)
        + opt(tab.host_id.as_deref())
        + opt(tab.project_id.as_deref())
        + opt(tab.kind.as_deref())
        + opt(tab.folder.as_deref())
        + opt(tab.session_id.as_deref())
        + len(&tab.title)
}

fn len(text: &str) -> usize {
    text.len()
}

fn opt(text: Option<&str>) -> usize {
    text.map_or(0, str::len)
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Creates the folder, 0700 on Unix where it is new.
fn create_dir_private(dir: &Path) -> Result<(), StateError> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir).map_err(|e| {
        tracing::warn!(path = %dir.display(), error = %e, "cannot create the state folder");
        StateError::Unavailable("the folder for the workspace file could not be created".into())
    })
}

/// Takes the exclusive lock on `state.db.lock`; it lasts as long as the
/// returned file lives. The lock file is created new (never through a link)
/// or opened when it exists as a regular file.
fn lock(dir: &Path) -> Result<File, StateError> {
    let path = dir.join(files::LOCK);
    let file =
        match files::create_new_private(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                files::check_regular(dir)?;
                File::options().read(true).write(true).open(&path).map_err(|e| {
                tracing::warn!(path = %path.display(), error = %e, "cannot open the lock file");
                StateError::Unavailable("the lock file could not be opened".into())
            })?
            }
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "cannot create the lock file");
                return Err(StateError::Unavailable(
                    "the lock file could not be created".into(),
                ));
            }
        };
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(StateError::InUse),
        Err(std::fs::TryLockError::Error(e)) => {
            tracing::warn!(path = %path.display(), error = %e, "cannot lock");
            Err(StateError::Unavailable(
                "the lock file could not be locked".into(),
            ))
        }
    }
}

/// Why a connection could not be made ready.
enum Failure {
    /// The file is corrupt, foreign, or failed its checks after a migration.
    Corrupt(String),
    Error(StateError),
}

impl Failure {
    fn corrupt(&self) -> Option<&str> {
        match self {
            Self::Corrupt(why) => Some(why),
            Self::Error(_) => None,
        }
    }

    fn into_error(self) -> StateError {
        match self {
            Self::Corrupt(why) => StateError::Corrupt(why),
            Self::Error(error) => error,
        }
    }
}

/// A SQLite error while making the connection ready.
fn setup_failure(error: &rusqlite::Error) -> Failure {
    if files::cause(error) == Cause::Corrupt {
        Failure::Corrupt(files::safe_text(error))
    } else {
        Failure::Error(state_error(error))
    }
}

/// Starts a quarantine. `earlier` is a notice nobody dismissed: its
/// preserved paths carry over into the new record.
fn begin(dir: &Path, now_secs: u64, earlier: Option<Record>) -> Result<Record, StateError> {
    files::begin(dir, now_secs, earlier.map(|r| r.paths).unwrap_or_default())
}

/// Drives a record to phase 3: finishes the renames (phase 1), creates the
/// fresh database (phase 2) and records that the notice is pending. Returns
/// whether this call created the fresh database.
fn advance(dir: &Path, mut record: Record) -> Result<(Record, bool), StateError> {
    let mut made = false;
    if record.phase == Phase::Renaming {
        record = files::finish_renames(dir, record)?;
    }
    if record.phase == Phase::Creating {
        // The phase 2 record must be durable before a fresh state.db can
        // appear beside the moved files.
        files::sync_dir(dir)?;
        made = create_fresh(dir)?;
        record = files::notice_pending(dir, record)?;
    }
    Ok((record, made))
}

/// Phase 2. A `state.db` here was placed complete, so it is kept if it
/// examines as healthy. Otherwise the fresh database is built under a
/// temporary name, closed (which folds its WAL in) and linked to `state.db`
/// without replacing anything; a leftover temporary file from a crashed
/// attempt is this store's own and is discarded, never reused. Returns
/// whether a database was created.
fn create_fresh(dir: &Path) -> Result<bool, StateError> {
    let main = files::main_path(dir);
    if main.exists() {
        files::remove_stray_creating(dir);
        return match files::diagnose(dir)? {
            Health::Healthy => Ok(false),
            Health::Corrupt(why) => {
                tracing::warn!(path = %main.display(), %why, "the fresh database is unusable");
                Err(StateError::Quarantine(
                    "the fresh state.db is unusable; starting empty sets it aside".into(),
                ))
            }
        };
    }
    let building = dir.join("state.db.creating");
    files::remove_stray_creating(dir);
    drop(connect(&building).map_err(Failure::into_error)?);
    for suffix in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(dir.join(format!("state.db.creating{suffix}")));
    }
    files::move_no_replace(&building, &main).map_err(|e| {
        tracing::warn!(error = %e, "cannot place the fresh database");
        StateError::Quarantine("the fresh state.db could not be put in place".into())
    })?;
    Ok(true)
}

/// Opens the file, hardens the connection, inspects it, migrates, and then
/// sets WAL. A failed migration is judged by [`judge_migration`].
fn connect(path: &Path) -> Result<Connection, Failure> {
    connect_with(path, schema::MIGRATIONS)
}

/// [`connect`] with the migration steps given, so a test can make one fail.
///
/// The order matters. The file is inspected first (version, foreign
/// objects), with nothing written. The migration comes next, in the file's
/// own journal mode: a migration that fails rolls back and leaves the main
/// file's bytes as they were. A migration that commits and is followed by a
/// failed schema check does not: the file then holds the migrated schema, and
/// the quarantine rules apply to it. Only after a migration and a schema
/// check that both passed does the journal switch to WAL, which rewrites the
/// header.
///
/// Closing the connection on any failure return does not checkpoint
/// (`NO_CKPT_ON_CLOSE` is still on), so a WAL-mode file keeps its WAL as it
/// is, the committed migration frames included, and the quarantine moves
/// `state.db`, `-wal` and `-shm` together.
fn connect_with(path: &Path, steps: &[&str]) -> Result<Connection, Failure> {
    // Create the file private before SQLite does: its WAL and shm files
    // take the main file's permissions.
    match files::create_new_private(path) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => {
            tracing::warn!(error = %e, "cannot create the database file");
            return Err(Failure::Error(StateError::Unavailable(
                "state.db could not be created".into(),
            )));
        }
    }
    let flags = OpenFlags::default() | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    let mut conn = Connection::open_with_flags(path, flags).map_err(|e| setup_failure(&e))?;
    harden(&conn).map_err(|e| setup_failure(&e))?;
    // Until the migration and the schema check have passed, closing the
    // connection must not checkpoint its WAL into the main file.
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
        .map_err(|e| setup_failure(&e))?;
    conn.busy_timeout(Duration::from_secs(2))
        .map_err(|e| setup_failure(&e))?;
    conn.pragma_update(None, "foreign_keys", true)
        .map_err(|e| setup_failure(&e))?;
    let version = schema::version(&conn).map_err(|e| setup_failure(&e))?;
    let supported = schema::latest();
    // Refused here as well as in the diagnosis: a file swapped between the
    // two, or a caller that skipped the diagnosis, is still not written to.
    if version > supported {
        return Err(Failure::Error(StateError::NewerVersion {
            found: version,
            supported,
        }));
    }
    if version < 0 {
        return Err(Failure::Corrupt("the schema version is negative".into()));
    }
    if version == 0 && schema::foreign(&conn).map_err(|e| setup_failure(&e))? {
        return Err(Failure::Corrupt(
            "the file holds tables this store did not create".into(),
        ));
    }
    let at = usize::try_from(version).unwrap_or(usize::MAX);
    if version > 0 && at < steps.len() {
        match schema::verify_before(&conn, steps, at) {
            Ok(None) => {}
            Ok(Some(problem)) => return Err(Failure::Corrupt(problem)),
            Err(e) => return Err(setup_failure(&e)),
        }
    }
    if let Err(error) = schema::migrate(&mut conn, steps) {
        return Err(judge_migration(&conn, &error));
    }
    match schema::verify(&conn) {
        Ok(None) => {}
        Ok(Some(problem)) => return Err(Failure::Corrupt(problem)),
        Err(e) => return Err(setup_failure(&e)),
    }
    // Only now, with the migration and the schema check passed, may closing
    // the connection checkpoint. Until here a failed migration leaves the
    // main file's bytes and the WAL as found, in any journal mode. If the
    // migration committed and the schema check failed, the file has the
    // migrated schema; closing still does not checkpoint, so a WAL keeps its
    // frames, and the quarantine renames the database with its WAL and shm.
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, false)
        .map_err(|e| setup_failure(&e))?;
    conn.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get::<_, String>(0))
        .map_err(|e| setup_failure(&e))?;
    conn.pragma_update(None, "journal_size_limit", files::WAL_KEEP_BYTES)
        .map_err(|e| setup_failure(&e))?;
    conn.pragma_update(None, "synchronous", "NORMAL")
        .map_err(|e| setup_failure(&e))?;
    Ok(conn)
}

/// Settings for a file that may not be ours: schema functions and views
/// untrusted, defensive mode, cell-size checks, and a page limit from the
/// size bound.
fn harden(conn: &Connection) -> rusqlite::Result<()> {
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false)?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
    conn.pragma_update(None, "cell_size_check", true)?;
    let page_size: i64 = conn.query_row("PRAGMA page_size", [], |r| r.get(0))?;
    let pages = schema::MAX_DB_BYTES / page_size.max(512);
    conn.pragma_update_and_check(None, "max_page_count", pages, |row| row.get::<_, i64>(0))?;
    Ok(())
}

/// A migration failed and rolled back. A file that still passes
/// `integrity_check` is healthy: the error is retryable and the file stays.
/// Corruption, or an integrity check that cannot run because of it, is the
/// only verdict that leads to quarantine. The SQL is logged, never shown.
fn judge_migration(conn: &Connection, error: &rusqlite::Error) -> Failure {
    tracing::warn!(%error, "the schema migration failed and was rolled back");
    if files::cause(error) == Cause::Corrupt {
        return Failure::Corrupt(files::safe_text(error));
    }
    match files::integrity(conn) {
        Ok(Some(problem)) => Failure::Corrupt(problem),
        Err(check) if files::cause(&check) == Cause::Corrupt => {
            Failure::Corrupt(files::safe_text(&check))
        }
        Ok(None) | Err(_) => Failure::Error(StateError::Migration(files::safe_text(error))),
    }
}

// Queries. Each runs on the writer thread.

fn db<T>(result: rusqlite::Result<T>) -> Result<T, StateError> {
    result.map_err(|e| state_error(&e))
}

/// Runs `work` in an immediate transaction and commits when it returns Ok.
fn write<T>(
    conn: &mut Connection,
    work: impl FnOnce(&Transaction<'_>) -> Result<T, StateError>,
) -> Result<T, StateError> {
    let tx = db(conn.transaction_with_behavior(TransactionBehavior::Immediate))?;
    let value = work(&tx)?;
    db(tx.commit())?;
    Ok(value)
}

fn exists(tx: &Transaction<'_>, sql: &str, key: &str) -> Result<bool, StateError> {
    db(tx.query_row(sql, [key], |_| Ok(())).optional()).map(|row| row.is_some())
}

/// Refuses a new row when `table` holds `max` rows. The count is O(rows),
/// and rows are at most `max`: a bounded constant per new row.
fn room(
    tx: &Transaction<'_>,
    table: &str,
    max: usize,
    what: &'static str,
) -> Result<(), StateError> {
    let rows: i64 = db(tx.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0)))?;
    if usize::try_from(rows).unwrap_or(usize::MAX) >= max {
        return Err(StateError::Limit { what, max });
    }
    Ok(())
}

fn position(value: i64) -> u32 {
    u32::try_from(value).unwrap_or(0)
}

/// SQL that is true when any listed text column is over its byte bound. A
/// stored value past the bound means a file this store did not write; the
/// row mapper turns it into an error.
fn over(columns: &[(&str, usize)]) -> String {
    let tests: Vec<String> = columns
        .iter()
        .map(|(column, max)| format!("length(CAST({column} AS BLOB)) > {max}"))
        .collect();
    format!("COALESCE({}, 0)", tests.join(" OR "))
}

fn check_over(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<()> {
    if row.get::<_, bool>(index)? {
        return Err(rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Integer,
            Box::new(files::OverLimit),
        ));
    }
    Ok(())
}

/// Collects at most `cap` rows; one more is [`StateError::Limit`].
fn capped<T>(
    rows: impl Iterator<Item = rusqlite::Result<T>>,
    cap: usize,
    what: &'static str,
) -> Result<Vec<T>, StateError> {
    let all = rows.take(cap + 1).map(db).collect::<Result<Vec<_>, _>>()?;
    if all.len() > cap {
        return Err(StateError::Limit { what, max: cap });
    }
    Ok(all)
}

const TAB_COLUMNS: &str =
    "id, workspace_id, position, host_id, project_id, folder, title, session_id, kind";

fn tab_over() -> String {
    over(&[
        ("id", MAX_ID_BYTES),
        ("workspace_id", MAX_ID_BYTES),
        ("host_id", MAX_ID_BYTES),
        ("project_id", MAX_ID_BYTES),
        ("session_id", MAX_ID_BYTES),
        ("folder", MAX_PATH_BYTES),
        ("title", MAX_NAME_BYTES),
        ("kind", MAX_ID_BYTES),
    ])
}

fn tab_from(row: &rusqlite::Row<'_>) -> rusqlite::Result<TabRecord> {
    check_over(row, 9)?;
    Ok(TabRecord {
        id: row.get(0)?,
        workspace_id: row.get(1)?,
        position: position(row.get(2)?),
        host_id: row.get(3)?,
        project_id: row.get(4)?,
        kind: row.get(8)?,
        folder: row.get(5)?,
        title: row.get(6)?,
        session_id: row.get(7)?,
    })
}

fn tab_query(filter: &str, limit: usize) -> String {
    format!(
        "SELECT {TAB_COLUMNS}, {} FROM tabs {filter} LIMIT {}",
        tab_over(),
        limit + 1
    )
}

fn session_over() -> String {
    over(&[
        ("id", MAX_ID_BYTES),
        ("host_id", MAX_ID_BYTES),
        ("kind", MAX_NAME_BYTES),
        ("status", MAX_NAME_BYTES),
    ])
}

fn session_from(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionRecord> {
    check_over(row, 6)?;
    Ok(SessionRecord {
        id: row.get(0)?,
        host_id: row.get(1)?,
        kind: row.get(2)?,
        status: row.get(3)?,
        created_ms: row.get(4)?,
        updated_ms: row.get(5)?,
    })
}

fn session_query(filter: &str, limit: usize) -> String {
    format!(
        "SELECT id, host_id, kind, status, created_ms, updated_ms, {} FROM sessions {filter} LIMIT {}",
        session_over(),
        limit + 1
    )
}

/// A value read back, rejected when over its bound.
fn bounded_text(
    conn: &Connection,
    table: &str,
    value: &str,
    key_column: &str,
    key: &str,
    max: usize,
) -> Result<Option<String>, StateError> {
    let flag = over(&[(value, max)]);
    let sql = format!("SELECT {value}, {flag} FROM {table} WHERE {key_column} = ?1");
    db(conn
        .query_row(&sql, [key], |row| {
            check_over(row, 1)?;
            row.get(0)
        })
        .optional())
}

/// Key and value pairs of a two-column table, in key order, capped.
fn pairs(
    conn: &Connection,
    table: &str,
    key: (&str, usize),
    value: (&str, usize),
    cap: usize,
    what: &'static str,
) -> Result<Vec<(String, String)>, StateError> {
    let sql = format!(
        "SELECT {k}, {v}, {flag} FROM {table} ORDER BY {k} LIMIT {limit}",
        k = key.0,
        v = value.0,
        flag = over(&[key, value]),
        limit = cap + 1
    );
    let mut statement = db(conn.prepare_cached(&sql))?;
    let rows = db(statement.query_map([], |r| {
        check_over(r, 2)?;
        Ok((r.get(0)?, r.get(1)?))
    }))?;
    capped(rows, cap, what)
}

fn delete_by_key(conn: &Connection, sql: &str, key: &str) -> Result<bool, StateError> {
    Ok(db(conn.execute(sql, [key]))? > 0)
}

fn upsert_install_run(tx: &Transaction<'_>, run: &InstallRunRecord) -> Result<(), StateError> {
    db(tx.execute(
        "INSERT INTO install_runs (id, host_id, runtime, account, argv, argv_digest,
            binding, root, started_ms, ended_ms, phase, outcome, why, inherits_since_ms, endpoint, programs, step_token, step_sent_ms, dispatched_ms, recovery,
            seq)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20,
            (SELECT COALESCE(MAX(seq), 0) + 1 FROM install_runs))
         ON CONFLICT (id) DO UPDATE SET
            host_id = excluded.host_id, runtime = excluded.runtime,
            account = excluded.account, argv = excluded.argv,
            argv_digest = excluded.argv_digest, binding = excluded.binding,
            root = excluded.root, started_ms = excluded.started_ms,
            ended_ms = excluded.ended_ms, phase = excluded.phase,
            outcome = excluded.outcome, why = excluded.why,
            inherits_since_ms = excluded.inherits_since_ms, endpoint = excluded.endpoint, programs = excluded.programs,
            step_token = excluded.step_token, step_sent_ms = excluded.step_sent_ms,
            dispatched_ms = excluded.dispatched_ms, recovery = excluded.recovery",
        params![
            run.id,
            run.host_id,
            run.runtime,
            run.account,
            run.argv,
            run.argv_digest,
            run.binding,
            run.root,
            run.started_ms,
            run.ended_ms,
            run.phase,
            run.outcome,
            run.why,
            run.inherits_since_ms,
            run.endpoint,
            run.programs,
            run.step_token,
            run.step_sent_ms,
            run.dispatched_ms,
            run.recovery
        ],
    ))?;
    Ok(())
}

fn upsert_tab(tx: &Transaction<'_>, tab: &TabRecord) -> Result<(), StateError> {
    db(tx.execute(
        "INSERT INTO tabs (id, workspace_id, position, host_id, project_id, folder, title, session_id, kind)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT (id) DO UPDATE SET
            workspace_id = excluded.workspace_id,
            position = excluded.position,
            host_id = excluded.host_id,
            project_id = excluded.project_id,
            folder = excluded.folder,
            title = excluded.title,
            session_id = excluded.session_id,
            kind = excluded.kind",
        params![
            tab.id,
            tab.workspace_id,
            tab.position,
            tab.host_id,
            tab.project_id,
            tab.folder,
            tab.title,
            tab.session_id,
            tab.kind
        ],
    ))?;
    Ok(())
}

fn upsert_workspace(tx: &Transaction<'_>, w: &WorkspaceRecord) -> Result<(), StateError> {
    db(tx.execute(
        "INSERT INTO workspaces (id, name, position, active_tab)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (id) DO UPDATE SET
            name = excluded.name,
            position = excluded.position,
            active_tab = excluded.active_tab",
        params![w.id, w.name, w.position, w.active_tab],
    ))?;
    Ok(())
}

fn upsert_pane_tree(tx: &Transaction<'_>, tab_id: &str, tree: &str) -> Result<(), StateError> {
    db(tx.execute(
        "INSERT INTO pane_trees (tab_id, tree) VALUES (?1, ?2)
         ON CONFLICT (tab_id) DO UPDATE SET tree = excluded.tree",
        params![tab_id, tree],
    ))?;
    Ok(())
}

/// Bytes a set holds, for the writer's queue budget.
fn set_bytes(set: &WorkspaceSet) -> usize {
    len(&set.workspace.id)
        + len(&set.workspace.name)
        + opt(set.workspace.active_tab.as_deref())
        + set.tabs.iter().map(tab_bytes).sum::<usize>()
        + set
            .pane_trees
            .iter()
            .map(|(id, tree)| len(id) + len(tree))
            .sum::<usize>()
        + set
            .selections
            .iter()
            .map(|s| len(&s.project_id) + len(&s.tab_id))
            .sum::<usize>()
}

/// Writes a checked set inside `tx`: the row, then the tabs (the old ones go
/// first, their trees by cascade), the trees and the selections. A tab id
/// another workspace holds is refused.
fn write_set(tx: &Transaction<'_>, set: &WorkspaceSet) -> Result<(), StateError> {
    upsert_workspace(tx, &set.workspace)?;
    db(tx.execute(
        "DELETE FROM project_selections WHERE workspace_id = ?1",
        [&set.workspace.id],
    ))?;
    db(tx.execute(
        "DELETE FROM tabs WHERE workspace_id = ?1",
        [&set.workspace.id],
    ))?;
    for tab in &set.tabs {
        if exists(tx, "SELECT 1 FROM tabs WHERE id = ?1", &tab.id)? {
            return Err(StateError::Invalid {
                what: "tab id",
                why: "another workspace uses it",
            });
        }
        upsert_tab(tx, tab)?;
    }
    for (tab_id, tree) in &set.pane_trees {
        upsert_pane_tree(tx, tab_id, tree)?;
    }
    for selection in &set.selections {
        db(tx.execute(
            "INSERT INTO project_selections (workspace_id, project_id, tab_id) VALUES (?1, ?2, ?3)",
            params![set.workspace.id, selection.project_id, selection.tab_id],
        ))?;
    }
    Ok(())
}

/// Rows in `table`. O(rows), the table being bounded.
fn count(tx: &Transaction<'_>, table: &str) -> Result<usize, StateError> {
    let rows: i64 = db(tx.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0)))?;
    Ok(usize::try_from(rows).unwrap_or(usize::MAX))
}

fn named_count(tx: &Transaction<'_>, sql: &str) -> Result<usize, StateError> {
    let count: i64 = db(tx.query_row(sql, [CURRENT_WORKSPACE], |r| r.get(0)))?;
    Ok(usize::try_from(count).unwrap_or(usize::MAX))
}

fn named_tab_room(tx: &Transaction<'_>, adding: usize) -> Result<(), StateError> {
    let named_tabs = named_count(tx, "SELECT COUNT(*) FROM tabs WHERE workspace_id <> ?1")?;
    if named_tabs + adding > MAX_NAMED_TABS {
        return Err(StateError::Limit {
            what: "stored tabs in named workspaces",
            max: MAX_NAMED_TABS,
        });
    }
    if count(tx, "tabs")? + adding > MAX_TABS {
        return Err(StateError::Limit {
            what: "tabs",
            max: MAX_TABS,
        });
    }
    Ok(())
}

fn workspace_room(tx: &Transaction<'_>, id: &str) -> Result<(), StateError> {
    if id != CURRENT_WORKSPACE
        && named_count(tx, "SELECT COUNT(*) FROM workspaces WHERE id <> ?1")? >= MAX_WORKSPACES
    {
        return Err(StateError::Limit {
            what: "workspaces",
            max: MAX_WORKSPACES,
        });
    }
    Ok(())
}

/// Loads tab rows, at most `limit`; one more is [`StateError::Limit`]. The
/// port calls it with `MAX_TABS`, ADR 0042's read-back bound; the 10 000-row
/// timing test calls it with a larger `limit`. One workspace's tabs come in
/// position order from the index; all tabs come from a table scan in id order
/// and one in-memory sort, cheaper than a lookup per row for the same order.
/// O(rows) plus O(n log n) for the sort.
fn load_tabs(
    conn: &Connection,
    workspace_id: Option<&str>,
    limit: usize,
) -> Result<Vec<TabRecord>, StateError> {
    if let Some(workspace_id) = workspace_id {
        let sql = tab_query("WHERE workspace_id = ?1 ORDER BY position, id", limit);
        let mut statement = db(conn.prepare_cached(&sql))?;
        let rows = db(statement.query_map([workspace_id], tab_from))?;
        return capped(rows, limit, "tabs");
    }
    let sql = tab_query("", limit);
    let mut statement = db(conn.prepare_cached(&sql))?;
    let rows = db(statement.query_map([], tab_from))?;
    let mut tabs = capped(rows, limit, "tabs")?;
    tabs.sort_unstable_by(|a, b| {
        (&a.workspace_id, a.position, &a.id).cmp(&(&b.workspace_id, b.position, &b.id))
    });
    Ok(tabs)
}

impl StateStore for SqliteStateStore {
    fn put_workspace(&self, w: WorkspaceRecord) -> BoxFuture<'_, Result<(), StateError>> {
        early!(w.check());
        self.run_sized(
            len(&w.id) + len(&w.name) + opt(w.active_tab.as_deref()),
            move |conn| {
                write(conn, |tx| {
                    if !exists(tx, "SELECT 1 FROM workspaces WHERE id = ?1", &w.id)? {
                        workspace_room(tx, &w.id)?;
                    }
                    upsert_workspace(tx, &w)
                })
            },
        )
    }

    fn workspaces(&self) -> BoxFuture<'_, Result<Vec<WorkspaceRecord>, StateError>> {
        self.run(|conn| {
            let sql = format!(
                "SELECT id, name, position, active_tab, {} FROM workspaces
                 ORDER BY position, id LIMIT {}",
                over(&[
                    ("id", MAX_ID_BYTES),
                    ("name", MAX_NAME_BYTES),
                    ("active_tab", MAX_ID_BYTES)
                ]),
                MAX_WORKSPACES + 2
            );
            let mut statement = db(conn.prepare_cached(&sql))?;
            let rows = db(statement.query_map([], |r| {
                check_over(r, 4)?;
                Ok(WorkspaceRecord {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    position: position(r.get(2)?),
                    active_tab: r.get(3)?,
                })
            }))?;
            let all = capped(rows, MAX_WORKSPACES + 1, "workspaces")?;
            if all.iter().filter(|r| r.id != CURRENT_WORKSPACE).count() > MAX_WORKSPACES {
                return Err(StateError::Limit {
                    what: "workspaces",
                    max: MAX_WORKSPACES,
                });
            }
            Ok(all)
        })
    }

    fn delete_workspace(&self, id: String) -> BoxFuture<'_, Result<bool, StateError>> {
        early!(check_lookup("key", &id));
        self.run_sized(len(&id), move |conn| {
            write(conn, |tx| {
                delete_by_key(tx, "DELETE FROM workspaces WHERE id = ?1", &id)
            })
        })
    }

    fn put_tab(&self, tab: TabRecord) -> BoxFuture<'_, Result<(), StateError>> {
        early!(tab.check());
        self.run_sized(tab_bytes(&tab), move |conn| {
            write(conn, |tx| {
                if !exists(
                    tx,
                    "SELECT 1 FROM workspaces WHERE id = ?1",
                    &tab.workspace_id,
                )? {
                    return Err(StateError::Missing("workspace"));
                }
                if !exists(tx, "SELECT 1 FROM tabs WHERE id = ?1", &tab.id)? {
                    room(tx, "tabs", MAX_TABS, "tabs")?;
                }
                // A tab that moves to another project or workspace, or out
                // of a project, is no longer selected where it was.
                db(tx.execute(
                    "DELETE FROM project_selections
                     WHERE tab_id = ?1 AND (project_id IS NOT ?2 OR workspace_id IS NOT ?3)",
                    params![tab.id, tab.project_id, tab.workspace_id],
                ))?;
                upsert_tab(tx, &tab)
            })
        })
    }

    fn tabs(&self, workspace_id: String) -> BoxFuture<'_, Result<Vec<TabRecord>, StateError>> {
        early!(check_lookup("key", &workspace_id));
        self.run_sized(len(&workspace_id), move |conn| {
            load_tabs(conn, Some(&workspace_id), MAX_TABS)
        })
    }

    fn all_tabs(&self) -> BoxFuture<'_, Result<Vec<TabRecord>, StateError>> {
        self.run(|conn| load_tabs(conn, None, MAX_TABS))
    }

    fn save_workspace(&self, set: WorkspaceSet) -> BoxFuture<'_, Result<(), StateError>> {
        early!(check_set(&set));
        self.run_sized(set_bytes(&set), move |conn| {
            write(conn, |tx| {
                if !exists(
                    tx,
                    "SELECT 1 FROM workspaces WHERE id = ?1",
                    &set.workspace.id,
                )? {
                    workspace_room(tx, &set.workspace.id)?;
                }
                // What remains after this workspace's tabs belongs to others.
                let own: i64 = db(tx.query_row(
                    "SELECT COUNT(*) FROM tabs WHERE workspace_id = ?1",
                    [&set.workspace.id],
                    |r| r.get(0),
                ))?;
                let others =
                    count(tx, "tabs")?.saturating_sub(usize::try_from(own).unwrap_or(usize::MAX));
                if others + set.tabs.len() > MAX_TABS {
                    return Err(StateError::Limit {
                        what: "tabs",
                        max: MAX_TABS,
                    });
                }
                write_set(tx, &set)
            })
        })
    }

    fn create_named_workspace(
        &self,
        mut set: WorkspaceSet,
    ) -> BoxFuture<'_, Result<(), StateError>> {
        early!(check_set(&set));
        self.run_sized(set_bytes(&set), move |conn| {
            write(conn, |tx| {
                if set.workspace.id == CURRENT_WORKSPACE
                    || exists(
                        tx,
                        "SELECT 1 FROM workspaces WHERE id = ?1",
                        &set.workspace.id,
                    )?
                {
                    return Err(StateError::Invalid {
                        what: "workspace id",
                        why: "it already exists or is reserved",
                    });
                }
                let duplicate: bool = db(tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM workspaces WHERE id <> ?1 AND name = ?2)",
                    params![CURRENT_WORKSPACE, set.workspace.name],
                    |r| r.get(0),
                ))?;
                if duplicate {
                    return Err(StateError::Invalid {
                        what: "workspace name",
                        why: "a workspace already uses this name",
                    });
                }
                workspace_room(tx, &set.workspace.id)?;
                named_tab_room(tx, set.tabs.len())?;
                let last: u32 = db(tx.query_row(
                    "SELECT COALESCE(MAX(position), 0) FROM workspaces",
                    [],
                    |r| r.get(0),
                ))?;
                set.workspace.position = last.saturating_add(1);
                write_set(tx, &set)
            })
        })
    }

    fn project_selections(
        &self,
        workspace_id: String,
    ) -> BoxFuture<'_, Result<Vec<ProjectSelectionRecord>, StateError>> {
        early!(check_lookup("key", &workspace_id));
        self.run_sized(len(&workspace_id), move |conn| {
            let sql = format!(
                "SELECT project_id, tab_id, {} FROM project_selections
                 WHERE workspace_id = ?1 ORDER BY project_id LIMIT {}",
                over(&[("project_id", MAX_ID_BYTES), ("tab_id", MAX_ID_BYTES)]),
                MAX_TABS + 1
            );
            let mut statement = db(conn.prepare_cached(&sql))?;
            let rows = db(statement.query_map([&workspace_id], |r| {
                check_over(r, 2)?;
                Ok(ProjectSelectionRecord {
                    project_id: r.get(0)?,
                    tab_id: r.get(1)?,
                })
            }))?;
            capped(rows, MAX_TABS, "project selections")
        })
    }

    fn import_workspaces(
        &self,
        sets: Vec<WorkspaceSet>,
        marker: (String, String),
    ) -> BoxFuture<'_, Result<(), StateError>> {
        early!(check_import(&sets, &marker));
        let bytes = sets.iter().map(set_bytes).sum::<usize>() + len(&marker.0) + len(&marker.1);
        self.run_sized(bytes, move |conn| {
            write(conn, |tx| {
                // In this transaction: of two overlapping imports, one commits.
                if exists(tx, "SELECT 1 FROM device_settings WHERE id = ?1", &marker.0)? {
                    return Err(StateError::Invalid {
                        what: "import marker",
                        why: "an import already ran",
                    });
                }
                for set in &sets {
                    if exists(
                        tx,
                        "SELECT 1 FROM workspaces WHERE id = ?1",
                        &set.workspace.id,
                    )? {
                        return Err(StateError::Invalid {
                            what: "workspace id",
                            why: "it already exists",
                        });
                    }
                }
                if named_count(tx, "SELECT COUNT(*) FROM workspaces WHERE id <> ?1")? + sets.len()
                    > MAX_WORKSPACES
                {
                    return Err(StateError::Limit {
                        what: "workspaces",
                        max: MAX_WORKSPACES,
                    });
                }
                let adding: usize = sets.iter().map(|set| set.tabs.len()).sum();
                named_tab_room(tx, adding)?;
                room(tx, "device_settings", MAX_SETTINGS, "settings")?;
                for set in &sets {
                    write_set(tx, set)?;
                }
                db(tx.execute(
                    "INSERT INTO device_settings (id, value) VALUES (?1, ?2)",
                    params![marker.0, marker.1],
                ))?;
                Ok(())
            })
        })
    }

    fn delete_tab(&self, id: String) -> BoxFuture<'_, Result<bool, StateError>> {
        early!(check_lookup("key", &id));
        self.run_sized(len(&id), move |conn| {
            write(conn, |tx| {
                delete_by_key(tx, "DELETE FROM tabs WHERE id = ?1", &id)
            })
        })
    }

    fn put_pane_tree(&self, tab_id: String, tree: String) -> BoxFuture<'_, Result<(), StateError>> {
        early!(check_key("tab id", &tab_id));
        early!(check_pane_tree(&tree));
        self.run_sized(len(&tab_id) + len(&tree), move |conn| {
            write(conn, |tx| {
                if !exists(tx, "SELECT 1 FROM tabs WHERE id = ?1", &tab_id)? {
                    return Err(StateError::Missing("tab"));
                }
                upsert_pane_tree(tx, &tab_id, &tree)
            })
        })
    }

    fn pane_tree(&self, tab_id: String) -> BoxFuture<'_, Result<Option<String>, StateError>> {
        early!(check_lookup("key", &tab_id));
        self.run_sized(len(&tab_id), move |conn| {
            bounded_text(
                conn,
                "pane_trees",
                "tree",
                "tab_id",
                &tab_id,
                MAX_PANE_TREE_BYTES,
            )
        })
    }

    fn put_layout(
        &self,
        class: DeviceClass,
        layout: String,
    ) -> BoxFuture<'_, Result<(), StateError>> {
        early!(check_layout(&layout));
        self.run_sized(len(&layout), move |conn| {
            db(conn.execute(
                "INSERT INTO device_layouts (class, layout) VALUES (?1, ?2)
                 ON CONFLICT (class) DO UPDATE SET layout = excluded.layout",
                params![class.as_str(), layout],
            ))?;
            Ok(())
        })
    }

    fn layout(&self, class: DeviceClass) -> BoxFuture<'_, Result<Option<String>, StateError>> {
        self.run(move |conn| {
            bounded_text(
                conn,
                "device_layouts",
                "layout",
                "class",
                class.as_str(),
                MAX_LAYOUT_BYTES,
            )
        })
    }

    fn put_setting(&self, id: String, value: String) -> BoxFuture<'_, Result<(), StateError>> {
        early!(check_setting(&id, &value));
        self.run_sized(len(&id) + len(&value), move |conn| {
            write(conn, |tx| {
                if !exists(tx, "SELECT 1 FROM device_settings WHERE id = ?1", &id)? {
                    room(tx, "device_settings", MAX_SETTINGS, "settings")?;
                }
                db(tx.execute(
                    "INSERT INTO device_settings (id, value) VALUES (?1, ?2)
                     ON CONFLICT (id) DO UPDATE SET value = excluded.value",
                    params![id, value],
                ))?;
                Ok(())
            })
        })
    }

    fn swap_setting(
        &self,
        id: String,
        expected: Option<String>,
        value: String,
    ) -> BoxFuture<'_, Result<bool, StateError>> {
        early!(check_setting(&id, &value));
        self.run_sized(len(&id) + len(&value), move |conn| {
            write(conn, |tx| {
                if let Some(old) = &expected {
                    return Ok(db(tx.execute(
                        "UPDATE device_settings SET value = ?2 WHERE id = ?1 AND value = ?3",
                        params![id, value, old],
                    ))? == 1);
                }
                if !exists(tx, "SELECT 1 FROM device_settings WHERE id = ?1", &id)? {
                    room(tx, "device_settings", MAX_SETTINGS, "settings")?;
                }
                Ok(db(tx.execute(
                    "INSERT INTO device_settings (id, value) VALUES (?1, ?2)
                     ON CONFLICT (id) DO NOTHING",
                    params![id, value],
                ))? == 1)
            })
        })
    }

    fn setting(&self, id: String) -> BoxFuture<'_, Result<Option<String>, StateError>> {
        early!(check_lookup("key", &id));
        self.run_sized(len(&id), move |conn| {
            bounded_text(
                conn,
                "device_settings",
                "value",
                "id",
                &id,
                MAX_SETTING_BYTES,
            )
        })
    }

    fn settings(&self) -> BoxFuture<'_, Result<Vec<(String, String)>, StateError>> {
        self.run(|conn| {
            pairs(
                conn,
                "device_settings",
                ("id", MAX_ID_BYTES),
                ("value", MAX_SETTING_BYTES),
                MAX_SETTINGS,
                "settings",
            )
        })
    }

    fn delete_setting(&self, id: String) -> BoxFuture<'_, Result<bool, StateError>> {
        early!(check_lookup("key", &id));
        self.run_sized(len(&id), move |conn| {
            delete_by_key(conn, "DELETE FROM device_settings WHERE id = ?1", &id)
        })
    }

    fn make_durable(&self) -> BoxFuture<'_, Result<(), StateError>> {
        // Runs on the writer thread behind every earlier job. A full
        // checkpoint syncs the WAL, copies it into the main file and syncs
        // that file, so what was committed before it survives a power loss.
        self.run(|conn| {
            let (busy, _, _): (i64, i64, i64) =
                db(conn.query_row("PRAGMA wal_checkpoint(FULL)", [], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                }))?;
            if busy != 0 {
                return Err(StateError::Unavailable(
                    "the workspace file could not be written out; try again".to_owned(),
                ));
            }
            Ok(())
        })
    }

    fn put_session(&self, s: SessionRecord) -> BoxFuture<'_, Result<(), StateError>> {
        early!(s.check());
        self.run_sized(
            len(&s.id) + len(&s.host_id) + len(&s.kind) + opt(s.status.as_deref()),
            move |conn| {
                write(conn, |tx| {
                    if !exists(tx, "SELECT 1 FROM sessions WHERE id = ?1", &s.id)? {
                        room(tx, "sessions", MAX_SESSIONS, "session records")?;
                    }
                    db(tx.execute(
                        "INSERT INTO sessions (id, host_id, kind, status, created_ms, updated_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                     ON CONFLICT (id) DO UPDATE SET
                        host_id = excluded.host_id,
                        kind = excluded.kind,
                        status = excluded.status,
                        created_ms = excluded.created_ms,
                        updated_ms = excluded.updated_ms",
                        params![
                            s.id,
                            s.host_id,
                            s.kind,
                            s.status,
                            s.created_ms,
                            s.updated_ms
                        ],
                    ))?;
                    Ok(())
                })
            },
        )
    }

    fn session(&self, id: String) -> BoxFuture<'_, Result<Option<SessionRecord>, StateError>> {
        early!(check_lookup("key", &id));
        self.run_sized(len(&id), move |conn| {
            db(conn
                .query_row(&session_query("WHERE id = ?1", 0), [&id], session_from)
                .optional())
        })
    }

    fn sessions(&self) -> BoxFuture<'_, Result<Vec<SessionRecord>, StateError>> {
        self.run(|conn| {
            let sql = session_query("ORDER BY id", MAX_SESSIONS);
            let mut statement = db(conn.prepare_cached(&sql))?;
            let rows = db(statement.query_map([], session_from))?;
            capped(rows, MAX_SESSIONS, "session records")
        })
    }

    fn delete_session(&self, id: String) -> BoxFuture<'_, Result<bool, StateError>> {
        early!(check_lookup("key", &id));
        self.run_sized(len(&id), move |conn| {
            delete_by_key(conn, "DELETE FROM sessions WHERE id = ?1", &id)
        })
    }

    fn note_seen(&self, session_id: String, seq: u64) -> BoxFuture<'_, Result<u64, StateError>> {
        let seq = early!(check_seen(&session_id, seq));
        self.run(move |conn| {
            write(conn, |tx| {
                if !exists(
                    tx,
                    "SELECT 1 FROM seen_marks WHERE session_id = ?1",
                    &session_id,
                )? {
                    room(tx, "seen_marks", MAX_SEEN_MARKS, "seen marks")?;
                }
                let mark: i64 = db(tx.query_row(
                    "INSERT INTO seen_marks (session_id, seq) VALUES (?1, ?2)
                     ON CONFLICT (session_id) DO UPDATE SET seq = MAX(seq, excluded.seq)
                     RETURNING seq",
                    params![session_id, seq],
                    |r| r.get(0),
                ))?;
                Ok(u64::try_from(mark).unwrap_or(0))
            })
        })
    }

    fn seen(&self, session_id: String) -> BoxFuture<'_, Result<Option<u64>, StateError>> {
        early!(check_lookup("key", &session_id));
        self.run_sized(len(&session_id), move |conn| {
            let mark: Option<i64> = db(conn
                .query_row(
                    "SELECT seq FROM seen_marks WHERE session_id = ?1",
                    [&session_id],
                    |r| r.get(0),
                )
                .optional())?;
            Ok(mark.map(|m| u64::try_from(m).unwrap_or(0)))
        })
    }

    fn forget_seen(&self, session_id: String) -> BoxFuture<'_, Result<bool, StateError>> {
        early!(check_lookup("key", &session_id));
        self.run_sized(len(&session_id), move |conn| {
            delete_by_key(
                conn,
                "DELETE FROM seen_marks WHERE session_id = ?1",
                &session_id,
            )
        })
    }

    fn put_mapping(
        &self,
        session_id: String,
        project_id: String,
    ) -> BoxFuture<'_, Result<(), StateError>> {
        early!(check_key("session id", &session_id));
        early!(check_key("project id", &project_id));
        self.run_sized(len(&session_id) + len(&project_id), move |conn| {
            write(conn, |tx| {
                if !exists(
                    tx,
                    "SELECT 1 FROM mappings WHERE session_id = ?1",
                    &session_id,
                )? {
                    room(tx, "mappings", MAX_MAPPINGS, "mappings")?;
                }
                db(tx.execute(
                    "INSERT INTO mappings (session_id, project_id) VALUES (?1, ?2)
                     ON CONFLICT (session_id) DO UPDATE SET project_id = excluded.project_id",
                    params![session_id, project_id],
                ))?;
                Ok(())
            })
        })
    }

    fn mapping(&self, session_id: String) -> BoxFuture<'_, Result<Option<String>, StateError>> {
        early!(check_lookup("key", &session_id));
        self.run_sized(len(&session_id), move |conn| {
            bounded_text(
                conn,
                "mappings",
                "project_id",
                "session_id",
                &session_id,
                MAX_ID_BYTES,
            )
        })
    }

    fn mappings(&self) -> BoxFuture<'_, Result<Vec<(String, String)>, StateError>> {
        self.run(|conn| {
            pairs(
                conn,
                "mappings",
                ("session_id", MAX_ID_BYTES),
                ("project_id", MAX_ID_BYTES),
                MAX_MAPPINGS,
                "mappings",
            )
        })
    }

    fn delete_mapping(&self, session_id: String) -> BoxFuture<'_, Result<bool, StateError>> {
        early!(check_lookup("key", &session_id));
        self.run_sized(len(&session_id), move |conn| {
            delete_by_key(
                conn,
                "DELETE FROM mappings WHERE session_id = ?1",
                &session_id,
            )
        })
    }

    fn put_inventory(
        &self,
        host_id: String,
        entry: InventoryCacheRecord,
    ) -> BoxFuture<'_, Result<(), StateError>> {
        early!(check_inventory(&host_id, &entry));
        self.run_sized(len(&host_id) + len(&entry.payload), move |conn| {
            write(conn, |tx| {
                if !exists(
                    tx,
                    "SELECT 1 FROM inventory_cache WHERE host_id = ?1",
                    &host_id,
                )? {
                    room(
                        tx,
                        "inventory_cache",
                        MAX_INVENTORY_HOSTS,
                        "cached inventories",
                    )?;
                }
                db(tx.execute(
                    "INSERT INTO inventory_cache (host_id, payload, fetched_ms) VALUES (?1, ?2, ?3)
                     ON CONFLICT (host_id) DO UPDATE SET
                        payload = excluded.payload, fetched_ms = excluded.fetched_ms",
                    params![host_id, entry.payload, entry.fetched_ms],
                ))?;
                Ok(())
            })
        })
    }

    fn inventory(
        &self,
        host_id: String,
    ) -> BoxFuture<'_, Result<Option<InventoryCacheRecord>, StateError>> {
        early!(check_lookup("key", &host_id));
        self.run_sized(len(&host_id), move |conn| {
            let sql = format!(
                "SELECT payload, fetched_ms, {} FROM inventory_cache WHERE host_id = ?1",
                over(&[("payload", MAX_SESSION_ROW_BYTES)])
            );
            db(conn
                .query_row(&sql, [&host_id], |r| {
                    check_over(r, 2)?;
                    Ok(InventoryCacheRecord {
                        payload: r.get(0)?,
                        fetched_ms: r.get(1)?,
                    })
                })
                .optional())
        })
    }

    fn delete_inventory(&self, host_id: String) -> BoxFuture<'_, Result<bool, StateError>> {
        early!(check_lookup("key", &host_id));
        self.run_sized(len(&host_id), move |conn| {
            delete_by_key(
                conn,
                "DELETE FROM inventory_cache WHERE host_id = ?1",
                &host_id,
            )
        })
    }

    fn put_install_run(&self, run: InstallRunRecord) -> BoxFuture<'_, Result<(), StateError>> {
        self.put_install_runs(vec![run])
    }

    fn put_install_runs(
        &self,
        runs: Vec<InstallRunRecord>,
    ) -> BoxFuture<'_, Result<(), StateError>> {
        for run in &runs {
            early!(run.check());
        }
        let size = runs.iter().map(|r| len(&r.id) + len(&r.argv)).sum();
        self.run_sized(size, move |conn| {
            // One transaction: every row or none.
            write(conn, |tx| {
                for run in &runs {
                    upsert_install_run(tx, run)?;
                }
                // Over the cap, the oldest ended rows go first; an open row is never dropped.
                // O(log n + rows dropped): the count reads the primary index.
                let rows: i64 =
                    db(tx.query_row("SELECT COUNT(*) FROM install_runs", [], |r| r.get(0)))?;
                let over = rows - i64::try_from(MAX_INSTALL_RUNS).unwrap_or(i64::MAX);
                if over > 0 {
                    db(tx.execute(
                        "DELETE FROM install_runs WHERE id IN (
                            SELECT id FROM install_runs WHERE phase = 'ended'
                            ORDER BY started_ms, id LIMIT ?1)",
                        [over],
                    ))?;
                }
                Ok(())
            })
        })
    }

    fn open_install_runs(&self) -> BoxFuture<'_, Result<Vec<InstallRunRecord>, StateError>> {
        self.run_sized(0, move |conn| {
            let mut statement = db(conn.prepare(
                "SELECT id, host_id, runtime, account, argv, argv_digest, binding, root,
                        started_ms, ended_ms, phase, outcome, why, inherits_since_ms, endpoint, programs, step_token, step_sent_ms, dispatched_ms, recovery
                 FROM install_runs WHERE phase != 'ended' ORDER BY seq",
            ))?;
            let rows = db(statement.query_map([], |r| {
                Ok(InstallRunRecord {
                    id: r.get(0)?,
                    host_id: r.get(1)?,
                    runtime: r.get(2)?,
                    account: r.get(3)?,
                    argv: r.get(4)?,
                    argv_digest: r.get(5)?,
                    binding: r.get(6)?,
                    root: r.get(7)?,
                    started_ms: r.get(8)?,
                    ended_ms: r.get(9)?,
                    phase: r.get(10)?,
                    outcome: r.get(11)?,
                    why: r.get(12)?,
                    inherits_since_ms: r.get(13)?,
                    endpoint: r.get(14)?,
                    programs: r.get(15)?,
                    step_token: r.get(16)?,
                    step_sent_ms: r.get(17)?,
                    dispatched_ms: r.get(18)?,
                    recovery: r.get(19)?,
                })
            }))?;
            let mut runs = Vec::new();
            for row in rows {
                let run = db(row)?;
                // A row this build would not have written is damage, not a run to act on.
                run.check()
                    .map_err(|e| StateError::Corrupt(e.to_string()))?;
                runs.push(run);
            }
            Ok(runs)
        })
    }

    fn delete_install_runs(&self, host_id: String) -> BoxFuture<'_, Result<usize, StateError>> {
        early!(check_lookup("key", &host_id));
        self.run_sized(len(&host_id), move |conn| {
            db(conn.execute("DELETE FROM install_runs WHERE host_id = ?1", [&host_id]))
        })
    }

    fn push_recent(&self, recent: RecentRecord) -> BoxFuture<'_, Result<(), StateError>> {
        early!(recent.check());
        self.run_sized(len(&recent.kind) + len(&recent.item), move |conn| {
            write(conn, |tx| {
                if !exists(tx, "SELECT 1 FROM recents WHERE kind = ?1", &recent.kind)? {
                    let kinds: i64 = db(tx.query_row(
                        "SELECT COUNT(DISTINCT kind) FROM recents",
                        [],
                        |r| r.get(0),
                    ))?;
                    if usize::try_from(kinds).unwrap_or(usize::MAX) >= MAX_RECENT_KINDS {
                        return Err(StateError::Limit {
                            what: "recent kinds",
                            max: MAX_RECENT_KINDS,
                        });
                    }
                }
                db(tx.execute(
                    "INSERT INTO recents (kind, item, used_ms) VALUES (?1, ?2, ?3)
                     ON CONFLICT (kind, item) DO UPDATE SET used_ms = excluded.used_ms",
                    params![recent.kind, recent.item, recent.used_ms],
                ))?;
                // Keeps the newest rows a read returns; the rest, rows over
                // their bounds among them, go.
                let trim = format!(
                    "DELETE FROM recents WHERE kind = ?1 AND item NOT IN (
                        SELECT item FROM recents WHERE kind = ?1 AND NOT {}
                        ORDER BY used_ms DESC, item ASC LIMIT ?2)",
                    over(&[("kind", MAX_ID_BYTES), ("item", MAX_PATH_BYTES)]),
                );
                db(tx.execute(
                    &trim,
                    params![
                        recent.kind,
                        i64::try_from(MAX_RECENTS_PER_KIND).unwrap_or(i64::MAX)
                    ],
                ))?;
                Ok(())
            })
        })
    }

    fn forget_recent(&self, kind: String, item: String) -> BoxFuture<'_, Result<(), StateError>> {
        early!(tauminus_app::state::check_recent_lookup(&kind, &item));
        self.run_sized(len(&kind) + len(&item), move |conn| {
            db(conn.execute(
                "DELETE FROM recents WHERE kind = ?1 AND item = ?2",
                params![kind, item],
            ))?;
            Ok(())
        })
    }

    fn recents(&self, kind: String) -> BoxFuture<'_, Result<Vec<RecentRecord>, StateError>> {
        early!(check_lookup("key", &kind));
        // Recents are a hint, not a record: a row over its bound (written by
        // hand or by a newer build) is skipped, and rows past the cap are
        // left for the next push to trim, so a read never fails on them.
        self.run_sized(len(&kind), move |conn| {
            let sql = format!(
                "SELECT kind, item, used_ms FROM recents WHERE kind = ?1 AND NOT {}
                 ORDER BY used_ms DESC, item LIMIT {}",
                over(&[("kind", MAX_ID_BYTES), ("item", MAX_PATH_BYTES)]),
                MAX_RECENTS_PER_KIND
            );
            let mut statement = db(conn.prepare_cached(&sql))?;
            let rows = db(statement.query_map([&kind], |r| {
                Ok(RecentRecord {
                    kind: r.get(0)?,
                    item: r.get(1)?,
                    used_ms: r.get(2)?,
                })
            }))?;
            rows.map(db).collect()
        })
    }

    fn pending_notice(&self) -> BoxFuture<'_, Result<Option<QuarantineNotice>, StateError>> {
        let dir = self.dir.clone();
        self.run(move |_| {
            Ok(files::read_record(&dir)?
                .filter(|r| r.phase == Phase::NoticePending)
                .map(|r| r.notice(&dir)))
        })
    }

    fn dismiss_notice(&self) -> BoxFuture<'_, Result<(), StateError>> {
        let dir = self.dir.clone();
        self.run(move |_| files::done(&dir))
    }
}

// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! SFTP sessions to saved hosts, and the transfer queue.
//!
//! A browse session is SFTP on the connection forwards share for its host,
//! so it needs no second login when one is live. A transfer is a queue item
//! of its own and holds no browse session: closing the view that queued it
//! stops nothing (spec 13.1-R8). The queue lives here, in the backend.
//!
//! [`tauminus_domain::TransferMachine`] decides which item runs and which
//! moves are legal. This module runs what it decides: at most
//! `files.concurrent` workers at once, each with an SFTP session of its own
//! on the host's shared connection, each reporting progress through a watch
//! and stopping when its cancel sender is dropped. A pause leaves the part
//! file and its record for a resume. A cancel removes them.
//!
//! A dropped connection leaves the item Transferring while its worker logs
//! in again after 2, 5 and 10 s, then Failed with the cause. An item is
//! Completed only after the adapter's size check and with every byte
//! counted. One refused or cancelled login for a host fails every waiting
//! item of that host once, and the verdict stands until the user retries,
//! resumes or opens a session to that host.
//!
//! Complexity: scheduling is O(1) amortized per event (see the machine). A
//! listing is O(n log n) for n items, at most [`MAX_QUEUED`] live plus the
//! history.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tauminus_domain::{
    HostId, LocalOs, Start, TransferLimits, TransferMachine, TransferOutcome, TransferStop,
    TransferTransitionError, local_name, remote_join,
};
pub use tauminus_domain::{MAX_LIVE_TRANSFERS as MAX_QUEUED, TransferEffect, TransferStatus};
use thiserror::Error;
use tokio::sync::watch;

use crate::connections::{Connections, Login};
use crate::ports::{
    ConnectError, Download, HostCopy, OWNER_ID_BITS, Prompter, SftpError, SftpPort, TransferJob,
    TransferProgress, Upload,
};

/// Most SFTP sessions open at once.
pub const MAX_SESSIONS: usize = 16;

#[derive(Debug, Error)]
pub enum FilesError {
    #[error(transparent)]
    Connect(#[from] ConnectError),
    #[error(transparent)]
    Sftp(#[from] SftpError),
    #[error("no such file session")]
    NoSession,
    #[error("at most {MAX_SESSIONS} file sessions at once")]
    TooManySessions,
    #[error("at most {MAX_QUEUED} transfers waiting at once")]
    TooManyTransfers,
    #[error("{0:?} cannot be a local file name: {1}")]
    Name(String, tauminus_domain::SftpNameError),
    #[error("{0} is already being downloaded")]
    Busy(String),
    #[error("{0} is the file being copied: choose another folder or another host")]
    SameFile(String),
    #[error("no such transfer")]
    NoTransfer,
    #[error("{0}")]
    Transition(TransferTransitionError),
}

impl From<TransferTransitionError> for FilesError {
    fn from(error: TransferTransitionError) -> Self {
        match error {
            TransferTransitionError::Unknown => Self::NoTransfer,
            TransferTransitionError::Full => Self::TooManyTransfers,
            other @ TransferTransitionError::Illegal { .. } => Self::Transition(other),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Download,
    Upload,
    /// From one host to another, through this machine.
    Copy,
}

/// One transfer as the view lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferState {
    pub id: u64,
    /// The browse session that queued it. It may be closed since.
    pub session: u64,
    pub direction: Direction,
    /// The file's name, for the list.
    pub name: String,
    /// Where the bytes come from: a path on this machine or on the host.
    pub source: String,
    /// Where they go.
    pub destination: String,
    pub progress: TransferProgress,
    pub status: TransferStatus,
    /// Why it failed.
    pub cause: Option<String>,
    /// What a Transferring item waits for, such as the connection.
    pub note: Option<String>,
    /// A pause or a cancel was asked and the worker has not ended yet.
    pub stopping: bool,
    /// What a resume would do, once known (after a pause or a failure):
    /// `Resume` continues the part file, `Fresh` transfers it all again.
    pub resume: Option<Start>,
    /// Bytes a second, once 3 s of samples exist.
    pub speed: Option<u64>,
    /// Seconds left at that speed.
    pub seconds_left: Option<u64>,
    /// Set on a Cancelled row whose part file could not be removed, and
    /// why. Cleared when a later session removes it.
    pub leftover: Option<String>,
    /// A discard of its part files, or a retry of one, is running for this
    /// Cancelled row. `leftover` is final once this is false. A discard that
    /// waits for a session to the host is not running, and its `leftover`
    /// note says so.
    pub cleaning: bool,
    /// Moves on with every change of what the row shows. An acknowledgement
    /// names the one the view handled.
    pub revision: u64,
}

struct Session {
    host: HostId,
    sftp: Arc<dyn SftpPort>,
    login: Login,
    prompter: Arc<dyn Prompter>,
}

/// What a transfer needs to reach a host on its own.
#[derive(Clone)]
struct Side {
    host: HostId,
    login: Login,
    prompter: Arc<dyn Prompter>,
}

/// What a transfer needs to reach its host on its own. A host-to-host copy
/// has the destination here and the source in `origin`.
#[derive(Clone)]
struct Target {
    host: HostId,
    login: Login,
    prompter: Arc<dyn Prompter>,
    job: TransferJob,
    origin: Option<Side>,
}

impl Target {
    /// The destination, as a side.
    fn side(&self) -> Side {
        Side {
            host: self.host.clone(),
            login: self.login.clone(),
            prompter: Arc::clone(&self.prompter),
        }
    }

    /// Whether the transfer reaches the server of `login`, on either side,
    /// as the same account.
    fn uses(&self, login: &Login) -> bool {
        (self.host == login.host && same_login(&self.login, login))
            || self
                .origin
                .as_ref()
                .is_some_and(|o| o.host == login.host && same_login(&o.login, login))
    }
}

/// A discard to try again.
struct Pending {
    id: u64,
    key: String,
    target: Target,
    tries: u8,
}

/// Times a discard is tried again, one per session that opens.
const DISCARD_TRIES: u8 = 5;

struct Item {
    session: u64,
    direction: Direction,
    name: String,
    source: String,
    destination: String,
    target: Target,
    progress_tx: watch::Sender<TransferProgress>,
    progress: watch::Receiver<TransferProgress>,
    /// Dropped to stop the running worker.
    stop: Option<watch::Sender<()>>,
    resume: Option<Start>,
    note: Option<String>,
    /// Why its part file could not be removed (see [`TransferState`]).
    leftover: Option<String>,
    /// The file it writes, as `writing` keys it.
    key: String,
    /// A worker has started it at least once, so part files may exist.
    ran: bool,
    /// When it last took its target, counted across items. A row whose
    /// target a later item took has no say over the part files any more.
    taken: u64,
    /// The last session its worker had, kept to discard part files. It may
    /// be dead: a download's part files are local.
    last: Option<Arc<dyn SftpPort>>,
}

/// A refused login: the login it was, and the error. A verdict belongs to that
/// login, not to every later login to a host of the same id.
struct Refusal {
    login: Login,
    cause: String,
}

/// A session left idle, the number of its stay, and the login it was opened
/// with.
type IdleSession = (Arc<dyn SftpPort>, u64, Login);

/// What a login resolves to, as a short hash: the same comparison as
/// [`same_login`], made storable. It changes when the host is edited to
/// another endpoint, route or identity.
fn login_fingerprint(login: &Login) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write;
    let digest = Sha256::new()
        .chain_update(format!("{:?}\n{:?}", login.target, login.identity).as_bytes())
        .finalize();
    digest.iter().take(16).fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

/// Whether two logins reach the same server as the same account: the same
/// resolved target (endpoint, jump hosts, proxy, authentication and host key
/// policy) and identity. This is the comparison the shared connection pool
/// makes, so a host edited since is a different login even with the same id.
fn same_login(a: &Login, b: &Login) -> bool {
    a.target == b.target && a.identity == b.identity
}

#[derive(Default)]
struct State {
    sessions: HashMap<u64, Session>,
    next_session: u64,
    machine: TransferMachine,
    items: HashMap<u64, Item>,
    limits: TransferLimits,
    /// Files a transfer is writing: local paths, and `host/remote path` on
    /// a server, so two never share a partial copy or race to rename.
    /// Each key maps to the item that holds it, so an item that is gone
    /// from the list can still free the key it took.
    writing: HashMap<String, u64>,
    /// Part files that could not be removed for want of a session, tried
    /// again when a session to the host opens.
    pending: Vec<Pending>,
    /// Items whose part files are being removed right now.
    cleaning: HashSet<u64>,
    /// Items with a `leftover` note, so a new transfer of their file finds
    /// them without scanning every row.
    left: HashSet<u64>,
    /// Counts how many times a target was taken, for [`Item::taken`].
    take_seq: u64,
    /// Counts the sessions left idle, so each has its own expiry.
    idle_seq: u64,
    /// Hosts whose login was refused or cancelled, with the error.
    refused: Vec<Refusal>,
    /// Sessions a worker left for the next transfer of the host, for
    /// [`IDLE_AFTER`]. A transfer starting takes one instead of opening
    /// another, so a folder of small files pays the open once per slot.
    idle: HashMap<HostId, Vec<IdleSession>>,
    /// One login at a time per host, so a refusal is seen by the workers
    /// that waited behind it.
    gates: HashMap<HostId, Arc<tokio::sync::Mutex<()>>>,
}

struct Inner {
    connections: Arc<Connections>,
    state: Mutex<State>,
    started: tokio::time::Instant,
    /// Seconds since the epoch when this run began, the high bits of every
    /// owner token: item ids restart at 1 in each run, so a part file's
    /// owner from an earlier run is told from a live one by them.
    epoch: u64,
}

pub struct Files {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for Files {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Files").finish_non_exhaustive()
    }
}

impl Inner {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn now_ms(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }
}

impl Files {
    pub fn new(connections: Arc<Connections>) -> Self {
        Self {
            inner: Arc::new(Inner {
                connections,
                state: Mutex::default(),
                started: tokio::time::Instant::now(),
                epoch: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(1, |d| d.as_secs().max(1)),
            }),
        }
    }

    /// The owner token of item `id` in this run: see [`Inner::epoch`] and
    /// [`OWNER_ID_BITS`].
    pub fn owner_token(&self, id: u64) -> u64 {
        (self.inner.epoch << OWNER_ID_BITS) | (id & ((1 << OWNER_ID_BITS) - 1))
    }

    /// What the queue reads from the settings now.
    pub fn limits(&self) -> TransferLimits {
        self.inner.lock().limits
    }

    /// Applies the settings the queue reads (`files.concurrent` and
    /// `files.historyKeep`). A raised concurrency starts queued items at
    /// once; a lowered one stops nothing and holds the next item back until
    /// fewer than that run. A smaller history drops the oldest rows.
    pub fn set_limits(&self, limits: TransferLimits) {
        let limits = TransferLimits {
            concurrent: limits.concurrent.clamp(1, 8),
            history_keep: limits.history_keep.min(tauminus_domain::DEFAULT_HISTORY),
        };
        {
            let mut state = self.inner.lock();
            state.limits = limits;
            prune(&mut state);
        }
        pump(&self.inner);
    }

    /// Opens SFTP to `login`'s host, on its shared connection.
    pub async fn open(
        &self,
        login: &Login,
        prompter: Arc<dyn Prompter>,
    ) -> Result<u64, FilesError> {
        if self.inner.lock().sessions.len() >= MAX_SESSIONS {
            return Err(FilesError::TooManySessions);
        }
        let connection = self
            .inner
            .connections
            .acquire(login, Arc::clone(&prompter))
            .await?;
        let sftp = connection.open_sftp().await?;
        let mut state = self.inner.lock();
        if state.sessions.len() >= MAX_SESSIONS {
            return Err(FilesError::TooManySessions);
        }
        // The user is logging in to this host again on purpose.
        state.refused.retain(|r| r.login.host != login.host);
        let session = Arc::clone(&sftp);
        state.next_session += 1;
        let id = state.next_session;
        state.sessions.insert(
            id,
            Session {
                host: login.host.clone(),
                sftp,
                login: login.clone(),
                prompter,
            },
        );
        drop(state);
        retry_discards(&self.inner, login, session);
        Ok(id)
    }

    /// Ends a browse session. Transfers it queued go on: they hold their
    /// own sessions.
    pub fn close(&self, id: u64) {
        self.inner.lock().sessions.remove(&id);
    }

    /// The session's files, for listing and changes.
    pub fn sftp(&self, id: u64) -> Result<Arc<dyn SftpPort>, FilesError> {
        self.inner
            .lock()
            .sessions
            .get(&id)
            .map(|s| Arc::clone(&s.sftp))
            .ok_or(FilesError::NoSession)
    }

    /// Queues `remote` to be copied into the local folder `into`, under its
    /// own name once that is checked: a name the server chose never leaves
    /// the folder or hides what it is.
    pub fn download(
        &self,
        id: u64,
        remote: &str,
        into: &Path,
        overwrite: bool,
    ) -> Result<u64, FilesError> {
        let base = remote
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or(remote);
        let name = local_name(base, LocalOs::current())
            .map_err(|e| FilesError::Name(base.to_owned(), e))?
            .to_owned();
        let (host, login, prompter) = self.session_parts(id)?;
        let local = into.join(&name);
        let key = target_key(&local.display().to_string());
        let job = Download {
            remote: remote.to_owned(),
            local: local.clone(),
            host: host.to_string(),
            overwrite,
            resume: true,
            max: None,
            owner: 0,
        };
        self.queue(
            id,
            Direction::Download,
            name,
            remote.to_owned(),
            local.display().to_string(),
            key,
            Target {
                host,
                login,
                prompter,
                job: TransferJob::Download(job),
                origin: None,
            },
        )
    }

    /// Queues the local file `local` to be copied into the remote folder
    /// `into`, under its name. `state` keeps what a resume needs.
    pub fn upload(
        &self,
        id: u64,
        local: &Path,
        into: &str,
        overwrite: bool,
        state: PathBuf,
    ) -> Result<u64, FilesError> {
        let name = local
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .ok_or_else(|| {
                FilesError::Sftp(SftpError::Local(std::io::Error::other("not a file")))
            })?;
        let (host, login, prompter) = self.session_parts(id)?;
        let remote = remote_join(into, &name);
        // By host, not session: two sessions to one host share the file.
        let key = remote_key(&host, &remote);
        let job = Upload {
            local: local.to_owned(),
            remote: remote.clone(),
            host: host.to_string(),
            overwrite,
            state,
            resume: true,
            owner: 0,
        };
        self.queue(
            id,
            Direction::Upload,
            name,
            local.display().to_string(),
            remote,
            key,
            Target {
                host,
                login,
                prompter,
                job: TransferJob::Upload(job),
                origin: None,
            },
        )
    }

    /// Queues the file `from` of the session `source` to be copied into the
    /// folder `into` of the session `destination`, under its name. The
    /// bytes stream through this machine and touch no file on it: `state`
    /// keeps only the small record a resume needs. The two sessions may be
    /// to one host or to two.
    ///
    /// # Errors
    /// [`FilesError::NoSession`], [`FilesError::Name`], [`FilesError::Busy`]
    /// or [`FilesError::TooManyTransfers`].
    pub fn copy(
        &self,
        source: u64,
        from: &str,
        destination: u64,
        into: &str,
        overwrite: bool,
        state: PathBuf,
    ) -> Result<u64, FilesError> {
        let base = from
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or(from);
        let name = local_name(base, LocalOs::Unix)
            .map_err(|e| FilesError::Name(base.to_owned(), e))?
            .to_owned();
        let (from_host, from_login, from_prompter) = self.session_parts(source)?;
        let (host, login, prompter) = self.session_parts(destination)?;
        let to = remote_join(into, &name);
        // The target is `into/name`, so a folder that holds the source
        // gives the source itself. Compared by path on the same saved host;
        // the copy compares what the server resolves before it starts.
        if from_host == host && lexical(from) == lexical(&to) {
            return Err(FilesError::SameFile(to));
        }
        let key = remote_key(&host, &to);
        let job = HostCopy {
            from: from.to_owned(),
            from_host: from_host.to_string(),
            to: to.clone(),
            to_host: host.to_string(),
            from_login: login_fingerprint(&from_login),
            to_login: login_fingerprint(&login),
            overwrite,
            state,
            resume: true,
            owner: 0,
        };
        self.queue(
            destination,
            Direction::Copy,
            name,
            format!("{from_host}:{from}"),
            format!("{host}:{to}"),
            key,
            Target {
                host,
                login,
                prompter,
                job: TransferJob::Copy(job),
                origin: Some(Side {
                    host: from_host,
                    login: from_login,
                    prompter: from_prompter,
                }),
            },
        )
    }

    /// Stops a running transfer and keeps its part file, or holds a queued
    /// one back. Pausing is not possible once it ended.
    ///
    /// # Errors
    /// [`FilesError::NoTransfer`] or [`FilesError::Transition`].
    pub fn pause(&self, transfer: u64) -> Result<(), FilesError> {
        let mut state = self.inner.lock();
        let effect = state.machine.pause(transfer)?;
        if effect == TransferEffect::Signal {
            signal(&mut state, transfer);
        }
        Ok(())
    }

    /// Puts a paused transfer back in the queue at its old place. The tail
    /// check of the resume rules runs when it starts.
    ///
    /// # Errors
    /// [`FilesError::NoTransfer`], [`FilesError::Transition`] or
    /// [`FilesError::Busy`] when another transfer took its target.
    pub fn resume(&self, transfer: u64) -> Result<(), FilesError> {
        self.requeue(transfer, TransferMachine::resume)
    }

    /// Queues a failed transfer again. It resumes from its part file or
    /// transfers again, as the resume rules decide when it starts.
    ///
    /// # Errors
    /// As [`Files::resume`].
    pub fn retry(&self, transfer: u64) -> Result<(), FilesError> {
        self.requeue(transfer, TransferMachine::retry)
    }

    fn requeue(
        &self,
        transfer: u64,
        step: fn(&mut TransferMachine, u64) -> Result<(), TransferTransitionError>,
    ) -> Result<(), FilesError> {
        {
            let mut state = self.inner.lock();
            let (host, origin) = state
                .items
                .get(&transfer)
                .map(|i| {
                    (
                        i.target.host.clone(),
                        i.target.origin.as_ref().map(|o| o.host.clone()),
                    )
                })
                .ok_or(FilesError::NoTransfer)?;
            let took = claim(&mut state, transfer)?;
            // The target and source of other transfers may have changed
            // hands since this one stopped.
            let target = state
                .items
                .get(&transfer)
                .map(|i| (i.target.clone(), i.key.clone()));
            if let Some((target, key)) = target
                && let Err(error) = check_source(&state, Some(transfer), &target, &key)
            {
                if took {
                    release(&mut state, transfer);
                }
                return Err(error);
            }
            if let Err(error) = step(&mut state.machine, transfer) {
                if took {
                    release(&mut state, transfer);
                }
                return Err(error.into());
            }
            // A user action clears the verdict of the hosts it reaches.
            state.refused.retain(|r| r.login.host != host);
            if let Some(origin) = origin {
                state.refused.retain(|r| r.login.host != origin);
            }
            if let Some(item) = state.items.get_mut(&transfer) {
                item.note = None;
            }
        }
        pump(&self.inner);
        Ok(())
    }

    /// Stops a transfer for good and removes its part files. False when it
    /// had already ended.
    pub fn cancel(&self, transfer: u64) -> bool {
        cancel_one(&self.inner, transfer)
    }

    /// Cancels each of `transfers`, a group, and returns how many were
    /// still cancellable.
    pub fn cancel_many(&self, transfers: &[u64]) -> usize {
        // A group is at most the items there can be.
        let mut seen = HashSet::new();
        transfers
            .iter()
            .take(2 * MAX_QUEUED)
            .filter(|id| seen.insert(**id))
            .filter(|id| cancel_one(&self.inner, **id))
            .count()
    }

    /// Removes the finished rows: Completed, Failed and Cancelled. It
    /// names no file and deletes none, so what was transferred stays. A
    /// part file a Failed item left stays too, and adding the same file
    /// again resumes it. Returns how many rows went.
    pub fn clear_history(&self) -> usize {
        let mut state = self.inner.lock();
        let gone = state.machine.clear_history();
        for id in &gone {
            state.items.remove(id);
        }
        gone.len()
    }

    /// Every transfer waiting, running, paused, or finished lately, oldest
    /// first. O(n log n). A finished row is returned until the view
    /// acknowledges it ([`Files::acknowledge`]); a Failed row stays until it
    /// is retried, cancelled or cleared.
    pub fn transfers(&self) -> Vec<TransferState> {
        let state = self.inner.lock();
        let rows: Vec<TransferState> = state
            .machine
            .list()
            .into_iter()
            .filter_map(|shown| {
                let item = state.items.get(&shown.id)?;
                let progress = *item.progress.borrow();
                let (speed, seconds_left) = state
                    .machine
                    .rate(shown.id, progress.total.saturating_sub(progress.done));
                Some(TransferState {
                    id: shown.id,
                    session: item.session,
                    direction: item.direction,
                    name: item.name.clone(),
                    source: item.source.clone(),
                    destination: item.destination.clone(),
                    progress,
                    status: shown.status,
                    cause: shown.cause,
                    note: item.note.clone().filter(|_| {
                        shown.status == TransferStatus::Transferring && !shown.stopping
                    }),
                    stopping: shown.stopping,
                    resume: item.resume.filter(|_| {
                        matches!(
                            shown.status,
                            TransferStatus::Paused | TransferStatus::Failed
                        )
                    }),
                    speed,
                    seconds_left,
                    leftover: item.leftover.clone(),
                    cleaning: state.cleaning.contains(&shown.id),
                    revision: shown.revision,
                })
            })
            .collect();
        rows
    }

    /// The view handled the outcome of each finished transfer named by
    /// `(id, revision)`: it applied the row as [`Files::transfers`] gave it
    /// and is still showing it. Those rows may now go, as the history
    /// setting says. Until then a finished row stays, so a view that closed
    /// with a read in flight, or that never asked, leaves its outcome for the
    /// next one. An acknowledgement of a row that is still being cleaned, or
    /// that changed since the revision named (a cleanup ended, a note was
    /// set), does nothing, and neither does one for an unknown, unfinished or
    /// already acknowledged row. Unread rows are bounded like Failed ones,
    /// the oldest going first.
    pub fn acknowledge(&self, acks: &[(u64, u64)]) {
        let mut state = self.inner.lock();
        let acks: Vec<(u64, u64)> = acks
            .iter()
            .take(2 * MAX_QUEUED)
            .filter(|(id, _)| !state.cleaning.contains(id))
            .copied()
            .collect();
        state.machine.acknowledge(&acks);
        prune(&mut state);
    }

    fn session_parts(&self, id: u64) -> Result<(HostId, Login, Arc<dyn Prompter>), FilesError> {
        let state = self.inner.lock();
        let session = state.sessions.get(&id).ok_or(FilesError::NoSession)?;
        Ok((
            session.host.clone(),
            session.login.clone(),
            Arc::clone(&session.prompter),
        ))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "one call site per direction, each naming every part of the item"
    )]
    fn queue(
        &self,
        session: u64,
        direction: Direction,
        name: String,
        source: String,
        destination: String,
        key: String,
        target: Target,
    ) -> Result<u64, FilesError> {
        let (progress_tx, progress) = watch::channel(TransferProgress::default());
        let id = {
            let mut state = self.inner.lock();
            if state.writing.contains_key(&key) {
                return Err(FilesError::Busy(key));
            }
            check_source(&state, None, &target, &key)?;
            let id = state.machine.add()?;
            state.writing.insert(key.clone(), id);
            state.take_seq += 1;
            let taken = state.take_seq;
            // The part file is recorded as this item's, so a discard for an
            // older row of the same file leaves it alone.
            let mut target = target;
            let owner = self.owner_token(id);
            match &mut target.job {
                TransferJob::Download(job) => job.owner = owner,
                TransferJob::Upload(job) => job.owner = owner,
                TransferJob::Copy(job) => job.owner = owner,
            }
            // A new transfer of the file resumes or replaces what a
            // cancelled one could not remove.
            supersede(&mut state, &key, id);
            state.items.insert(
                id,
                Item {
                    session,
                    direction,
                    name,
                    source,
                    destination,
                    target,
                    progress_tx,
                    progress,
                    stop: None,
                    resume: None,
                    note: None,
                    leftover: None,
                    key,
                    ran: false,
                    taken,
                    last: None,
                },
            );
            id
        };
        pump(&self.inner);
        Ok(id)
    }
}

/// The key `writing` holds for `path` on `host`, the same for every
/// spelling of one file (`/srv//f`, `/srv/./f`, `/x/../srv/f`). Not
/// normalized: letter case on hosts whose file names ignore it, and
/// backslashes and drive letters on Windows hosts.
fn remote_key(host: &impl std::fmt::Display, path: &str) -> String {
    format!("{host}/{}", lexical(path))
}

/// A copy reads its source until it ends: nothing writes there meanwhile,
/// and a copy does not start from a file being written. `me` is the item
/// being checked again (a retry or a resume), when it is not new.
fn check_source(
    state: &State,
    me: Option<u64>,
    target: &Target,
    key: &str,
) -> Result<(), FilesError> {
    if let TransferJob::Copy(job) = &target.job {
        let source = remote_key(&job.from_host, &job.from);
        if state.writing.contains_key(&source) {
            return Err(FilesError::Busy(source));
        }
    }
    let reads_it = state
        .writing
        .values()
        .filter(|holder| Some(**holder) != me)
        .filter_map(|holder| state.items.get(holder))
        .any(|item| match &item.target.job {
            TransferJob::Copy(job) => remote_key(&job.from_host, &job.from) == key,
            _ => false,
        });
    if reads_it {
        return Err(FilesError::Busy(key.to_owned()));
    }
    Ok(())
}

/// `path` with repeated and trailing separators, `.` and `..` folded, as an
/// absolute or relative remote path. Links are not followed, so a `..`
/// after a link is folded as if the link were a folder: `/l/../f` is `/f`
/// here and the link's parent's `f` on the server. Two spellings that
/// differ only so are not seen as one file; the copy asks the server for
/// the real paths when it starts.
fn lexical(path: &str) -> String {
    let absolute = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|last| *last != "..") {
                    parts.pop();
                } else if !absolute {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    format!("{}{}", if absolute { "/" } else { "" }, parts.join("/"))
}

/// A target as `writing` keys it. On macOS and Windows, file names ignore
/// case, so `Report.pdf` and `report.pdf` are one file there.
fn target_key(path: &str) -> String {
    if cfg!(any(target_os = "macos", windows)) {
        path.to_lowercase()
    } else {
        path.to_owned()
    }
}

/// Takes the item's target again for a retry or a resume. True when it
/// took it, false when the item held it already.
fn claim(state: &mut State, id: u64) -> Result<bool, FilesError> {
    let Some(item) = state.items.get(&id) else {
        return Err(FilesError::NoTransfer);
    };
    let key = item.key.clone();
    match state.writing.get(&key) {
        Some(owner) if *owner == id => Ok(false),
        Some(_) => Err(FilesError::Busy(key)),
        None => {
            state.writing.insert(key, id);
            state.take_seq += 1;
            let taken = state.take_seq;
            if let Some(item) = state.items.get_mut(&id) {
                item.taken = taken;
            }
            Ok(true)
        }
    }
}

/// Frees the item's target.
fn release(state: &mut State, id: u64) {
    if let Some(item) = state.items.get(&id) {
        let key = item.key.clone();
        release_key(state, &key, id);
    }
}

/// Frees `key` if `id` holds it. It works for an item that has left the
/// list, which the key is captured for.
fn release_key(state: &mut State, key: &str, id: u64) {
    if state.writing.get(key) == Some(&id) {
        state.writing.remove(key);
    }
}

/// Drops the oldest finished rows past the history setting.
fn prune(state: &mut State) {
    let keep = state.limits.history_keep;
    let State {
        machine,
        cleaning,
        items,
        ..
    } = state;
    for id in machine.prune_history(keep, cleaning) {
        items.remove(&id);
    }
}

fn signal(state: &mut State, id: u64) {
    if let Some(item) = state.items.get_mut(&id) {
        item.stop = None;
    }
}

/// Cancels one item. A running one stops and discards on its way out; one
/// that holds no worker is Cancelled at once and its part files go in the
/// background, with its target kept busy until they are gone.
fn cancel_one(inner: &Arc<Inner>, id: u64) -> bool {
    let discard = {
        let mut state = inner.lock();
        let Ok(effect) = state.machine.cancel(id) else {
            return false;
        };
        match effect {
            TransferEffect::Signal => {
                signal(&mut state, id);
                None
            }
            TransferEffect::Discard => {
                let job = take_for_discard(&mut state, id);
                prune(&mut state);
                job
            }
            TransferEffect::None => None,
        }
    };
    if let Some((target, key, hint)) = discard {
        let inner = Arc::clone(inner);
        tokio::spawn(async move {
            discard_and_report(&inner, id, &target, &key, hint.as_ref()).await;
        });
    }
    true
}

/// A job to discard, the target key to free after, and the last session.
type Discard = (Target, String, Option<Arc<dyn SftpPort>>);

/// What a cancelled item without a worker needs to remove its part files:
/// its job, the target it keeps busy until then, and its last session.
/// `None` when there is nothing of its own to remove: it never ran, or
/// another transfer uses the same files now.
fn take_for_discard(state: &mut State, id: u64) -> Option<Discard> {
    let item = state.items.get_mut(&id)?;
    item.note = None;
    let (ran, key) = (item.ran, item.key.clone());
    let taken = (item.target.clone(), item.last.clone());
    set_leftover(state, id, None);
    let held = state.writing.get(&key) == Some(&id);
    let mine = state.items.get(&id).map_or(0, |i| i.taken);
    let superseded = state
        .items
        .iter()
        .any(|(other, item)| *other != id && item.key == key && item.taken > mine);
    if !held && superseded {
        // A later job took this file: its part file is not this row's to
        // remove, and the row just goes.
        return None;
    }
    if !ran {
        if held {
            state.writing.remove(&key);
        }
        return None;
    }
    if !held && state.writing.contains_key(&key) {
        return None;
    }
    // The discard task frees the key when it is done. The row says it is
    // being cleaned from the moment the cancel answers.
    state.writing.insert(key.clone(), id);
    state.cleaning.insert(id);
    state.machine.touch(id);
    Some((taken.0, key, taken.1))
}

/// Said on a row whose part file waits for a session.
fn left_note(upload: bool) -> String {
    format!(
        "The part file was left {}; it is removed or resumed the next time this file is transferred",
        if upload {
            "on the host"
        } else {
            "on this computer"
        }
    )
}

/// Said when no more tries are left to remove a part file.
const EXHAUSTED: &str = "The part file could not be removed and no more tries are left; it stays until this file is transferred again";

/// Said on an upload row whose part file may still be on the host after a
/// new upload to the same name: that one no longer knows the old part file.
const MAY_REMAIN: &str = "A part file left by this upload may remain on the host; a new upload to the same name replaced its record";

fn cause_note(cause: impl std::fmt::Display) -> String {
    format!("The part file could not be removed: {cause}")
}

/// Sets or clears the note of `id`, keeping the set of noted rows.
fn set_leftover(state: &mut State, id: u64, note: Option<String>) {
    if note.is_some() {
        state.left.insert(id);
    } else {
        state.left.remove(&id);
    }
    if let Some(item) = state.items.get_mut(&id) {
        item.leftover = note;
    }
    state.machine.touch(id);
}

/// A new transfer `new` of `key` takes over what earlier rows of the same
/// file left. Their waiting discards are dropped. A download's part file
/// is resumed or replaced, so its note goes. An upload's may stay on the
/// host, since the new one overwrites the record that names it, and its
/// note says so.
fn supersede(state: &mut State, key: &str, new: u64) {
    state.pending.retain(|p| p.key != key);
    let noted: Vec<u64> = state.left.iter().copied().collect();
    for id in noted {
        let Some(item) = state.items.get(&id) else {
            state.left.remove(&id);
            continue;
        };
        if id == new || item.key != key {
            continue;
        }
        let note = (item.direction == Direction::Upload).then(|| MAY_REMAIN.to_owned());
        set_leftover(state, id, note);
    }
}

/// Queues a discard to try again, at most [`MAX_QUEUED`] of them: the
/// oldest is dropped and its row says no tries are left.
fn push_pending(state: &mut State, pending: Pending) {
    if state.pending.len() >= MAX_QUEUED {
        let dropped = state.pending.remove(0);
        set_leftover(state, dropped.id, Some(EXHAUSTED.to_owned()));
    }
    state.pending.push(pending);
}

/// Frees `key` for `id` when dropped, whatever ends the task that holds
/// it, a panic included.
struct KeyGuard {
    inner: Arc<Inner>,
    key: String,
    id: u64,
}

impl KeyGuard {
    fn new(inner: &Arc<Inner>, key: &str, id: u64) -> Self {
        Self {
            inner: Arc::clone(inner),
            key: key.to_owned(),
            id,
        }
    }
}

impl Drop for KeyGuard {
    fn drop(&mut self) {
        let mut state = self.inner.lock();
        release_key(&mut state, &self.key, self.id);
        if state.cleaning.remove(&self.id) {
            state.machine.touch(self.id);
        }
    }
}

/// Removes the part files of cancelled item `id` while it holds `key`,
/// says on its row what could not be removed and why, and frees the key by
/// the name captured here, so a row dropped meanwhile or a panic cannot
/// leak it.
async fn discard_and_report(
    inner: &Arc<Inner>,
    id: u64,
    target: &Target,
    key: &str,
    hint: Option<&Arc<dyn SftpPort>>,
) {
    let _held = KeyGuard::new(inner, key, id);
    let result = discard_target(inner, target, hint).await;
    let mut state = inner.lock();
    let upload = matches!(target.job, TransferJob::Upload(_) | TransferJob::Copy(_));
    let leftover = match result {
        Discarded::Done => None,
        Discarded::Unreachable => {
            push_pending(
                &mut state,
                Pending {
                    id,
                    key: key.to_owned(),
                    target: target.clone(),
                    tries: 0,
                },
            );
            Some(left_note(upload))
        }
        Discarded::Failed(cause) => Some(cause_note(cause)),
    };
    // The note first, then the end of the cleaning, in one lock section, so
    // a reader that sees the cleaning over sees the final note.
    set_leftover(&mut state, id, leftover);
    state.cleaning.remove(&id);
    // The final note is news to the reader, whatever it saw while cleaning.
    state.machine.touch(id);
}

/// Tries again the discards that waited for a session to `host`, on
/// `session`: once per session that opens, and at most [`DISCARD_TRIES`]
/// times. Entries stay in the list until each is claimed, so a transfer of
/// the file added meanwhile still supersedes them. A panic in one leaves
/// the others to run.
fn retry_discards(inner: &Arc<Inner>, login: &Login, session: Arc<dyn SftpPort>) {
    let due: Vec<u64> = inner
        .lock()
        .pending
        .iter()
        .filter(|p| p.target.host == login.host && same_login(&p.target.login, login))
        .map(|p| p.id)
        .collect();
    if due.is_empty() {
        return;
    }
    let inner = Arc::clone(inner);
    tokio::spawn(async move {
        for id in due {
            let _ = tokio::spawn(retry_one(Arc::clone(&inner), Arc::clone(&session), id)).await;
        }
    });
}

/// One waiting discard, claimed only if nothing else holds its file.
async fn retry_one(inner: Arc<Inner>, session: Arc<dyn SftpPort>, id: u64) {
    let pending = {
        let mut state = inner.lock();
        let Some(at) = state.pending.iter().position(|p| p.id == id) else {
            return;
        };
        let pending = state.pending.remove(at);
        if state.writing.contains_key(&pending.key) {
            // A newer transfer of the file has it now.
            let upload = matches!(
                pending.target.job,
                TransferJob::Upload(_) | TransferJob::Copy(_)
            );
            set_leftover(&mut state, id, upload.then(|| MAY_REMAIN.to_owned()));
            return;
        }
        state.writing.insert(pending.key.clone(), id);
        state.cleaning.insert(id);
        state.machine.touch(id);
        pending
    };
    let _held = KeyGuard::new(&inner, &pending.key, id);
    let result = session.discard(&pending.target.job).await;
    let mut state = inner.lock();
    match result {
        Ok(()) => set_leftover(&mut state, id, None),
        Err(SftpError::Closed) if pending.tries + 1 < DISCARD_TRIES => {
            let tries = pending.tries + 1;
            push_pending(&mut state, Pending { tries, ..pending });
        }
        Err(SftpError::Closed) => set_leftover(&mut state, id, Some(EXHAUSTED.to_owned())),
        Err(error) => set_leftover(&mut state, id, Some(cause_note(error))),
    }
    state.cleaning.remove(&id);
    state.machine.touch(id);
}

/// The error a refused login gave, if the target is that login. A verdict
/// belongs to the login it was given for: an edited host is another login
/// and is not refused by it. Opening or retrying a host clears its verdicts.
fn refusal_for(state: &State, login: &Login) -> Option<String> {
    state
        .refused
        .iter()
        .find(|r| r.login.host == login.host && same_login(&r.login, login))
        .map(|r| r.cause.clone())
}

/// Starts queued items while fewer than the limit run.
fn pump(inner: &Arc<Inner>) {
    let mut runs = Vec::new();
    {
        let mut state = inner.lock();
        loop {
            let limit = state.limits.concurrent;
            let Some(id) = state.machine.start_next(limit) else {
                break;
            };
            let Some(item) = state.items.get(&id) else {
                let _ = state.machine.finish(id, TransferOutcome::Stopped);
                continue;
            };
            let target = item.target.clone();
            let refusal = refusal_of(&state, &target);
            if let Some(cause) = refusal {
                let _ = state.machine.finish(id, TransferOutcome::Failed(cause));
                release(&mut state, id);
                prune(&mut state);
                continue;
            }
            let (stop, cancel) = watch::channel(());
            let Some(item) = state.items.get_mut(&id) else {
                continue;
            };
            item.stop = Some(stop);
            item.note = None;
            item.ran = true;
            runs.push(Run {
                id,
                key: item.key.clone(),
                target,
                progress: item.progress_tx.clone(),
                cancel,
            });
        }
    }
    for run in runs {
        let inner = Arc::clone(inner);
        let (id, key) = (run.id, run.key.clone());
        let worker = tokio::spawn(work(Arc::clone(&inner), run));
        // A worker that panics would keep its slot, and its target, for good.
        tokio::spawn(async move {
            if worker.await.is_err() {
                rescue(&inner, id, &key);
            }
        });
    }
}

struct Run {
    id: u64,
    /// The target key, captured so it can be freed after the row is gone.
    key: String,
    target: Target,
    progress: watch::Sender<TransferProgress>,
    cancel: watch::Receiver<()>,
}

/// How a worker's attempts ended.
enum Ended {
    Ran(Result<u64, SftpError>),
    /// It could not get a session in the tries it had.
    Failed(String),
    /// The login was refused or cancelled.
    Refused(String),
}

/// Runs one transfer: its attempts, then the bookkeeping of how it ended.
async fn work(inner: Arc<Inner>, run: Run) {
    let mut sftp: Option<Arc<dyn SftpPort>> = None;
    let mut last: Option<Arc<dyn SftpPort>> = None;
    let mut origin: Option<Arc<dyn SftpPort>> = None;
    let ended = {
        let attempts = attempt(&inner, &run, &mut sftp, &mut last, &mut origin);
        tokio::pin!(attempts);
        let mut tick = tokio::time::interval(SAMPLE_EVERY);
        loop {
            tokio::select! {
                ended = &mut attempts => break ended,
                _ = tick.tick() => {
                    let done = run.progress.borrow().done;
                    let at = inner.now_ms();
                    inner.lock().machine.sample(run.id, at, done);
                }
            }
        }
    };
    let finished_ok = {
        let progress = *run.progress.borrow();
        progress.done >= progress.total
    };
    let mut outcome = match ended {
        Ended::Ran(Ok(_)) if finished_ok => TransferOutcome::Done,
        Ended::Ran(Ok(_)) => TransferOutcome::Failed("the file arrived incomplete".to_owned()),
        Ended::Ran(Err(SftpError::Cancelled)) => TransferOutcome::Stopped,
        Ended::Ran(Err(error)) => TransferOutcome::Failed(error.to_string()),
        Ended::Failed(cause) | Ended::Refused(cause) => TransferOutcome::Failed(cause),
    };
    // What a resume would do, asked while the session is at hand, unless
    // the item is on its way to be cancelled and has no use for it.
    let cancelling = inner.lock().machine.stop_of(run.id) == Some(TransferStop::Cancel);
    let plan = match &last {
        Some(session) if !cancelling && !matches!(outcome, TransferOutcome::Done) => {
            session.resume_plan(&run.target.job).await.ok()
        }
        _ => None,
    };
    // The stop is read where the move is made, so a cancel that arrives
    // while this runs is seen. A stop was asked and something else went
    // wrong meanwhile: the user wanted it stopped.
    let clean = matches!(outcome, TransferOutcome::Done);
    let status = {
        let mut state = inner.lock();
        if matches!(outcome, TransferOutcome::Failed(_)) && state.machine.stop_of(run.id).is_some()
        {
            outcome = TransferOutcome::Stopped;
        }
        let status = state.machine.finish(run.id, outcome);
        if status == Ok(TransferStatus::Cancelled) {
            // Its part files go next: the row says so from the first read.
            state.cleaning.insert(run.id);
        }
        if let Some(item) = state.items.get_mut(&run.id) {
            item.stop = None;
            item.note = None;
            item.resume = plan;
            // A download's part files are local, so its dead session still
            // serves a discard. An upload's session is let go.
            item.last = last
                .clone()
                .filter(|_| item.direction == Direction::Download);
        }
        status.ok()
    };
    // Only a session that carried a transfer to its end serves the next
    // one. One cut by a pause or a cancel, or that ended with an error,
    // is not handed on.
    if let Some(session) = sftp
        && clean
    {
        keep_idle(&inner, &run.target.login, session);
    }
    // The slot is free. A cancelled item still holds its target while its
    // part files go.
    if status == Some(TransferStatus::Cancelled) {
        discard_and_report(&inner, run.id, &run.target, &run.key, last.as_ref()).await;
    }
    {
        let mut state = inner.lock();
        if status.is_some_and(|s| s != TransferStatus::Paused) {
            release_key(&mut state, &run.key, run.id);
        }
        prune(&mut state);
    }
    pump(&inner);
}

/// Frees the slot and fails the item of a worker that panicked, and frees
/// its target by the key captured when it started.
fn rescue(inner: &Arc<Inner>, id: u64, key: &str) {
    {
        let mut state = inner.lock();
        let outcome = TransferOutcome::Failed("the transfer stopped unexpectedly".to_owned());
        if state.machine.finish(id, outcome).is_ok()
            && let Some(item) = state.items.get_mut(&id)
        {
            item.stop = None;
        }
        release_key(&mut state, key, id);
        prune(&mut state);
    }
    pump(inner);
}

/// How long a session waits for the next transfer of its host.
#[cfg(not(test))]
const IDLE_AFTER: Duration = Duration::from_secs(30);
#[cfg(test)]
const IDLE_AFTER: Duration = Duration::from_millis(200);

/// Leaves `session` for the next transfer of `host`, at most 8 per host,
/// and closes it by dropping it after [`IDLE_AFTER`]. Each stay has its own
/// number, so the expiry of an earlier stay never evicts a session that was
/// taken and left again.
fn keep_idle(inner: &Arc<Inner>, login: &Login, session: Arc<dyn SftpPort>) {
    let host = &login.host;
    let stay = {
        let mut state = inner.lock();
        state.idle_seq += 1;
        let stay = state.idle_seq;
        let pool = state.idle.entry(host.clone()).or_default();
        if pool.len() >= 8 {
            return;
        }
        pool.push((session, stay, login.clone()));
        stay
    };
    let inner = Arc::clone(inner);
    let host = host.clone();
    tokio::spawn(async move {
        tokio::time::sleep(IDLE_AFTER).await;
        let mut state = inner.lock();
        if let Some(pool) = state.idle.get_mut(&host) {
            pool.retain(|(_, n, _)| *n != stay);
            if pool.is_empty() {
                state.idle.remove(&host);
            }
        }
    });
}

/// An idle session opened with `login`, if one waits. Idle sessions of the
/// same host id that were opened with another login (the host was edited
/// since) are dropped, which closes them: they reach the old server or
/// account.
fn take_idle(inner: &Inner, login: &Login) -> Option<Arc<dyn SftpPort>> {
    let mut state = inner.lock();
    let pool = state.idle.get_mut(&login.host)?;
    pool.retain(|(_, _, opened_with)| same_login(opened_with, login));
    let taken = pool.pop().map(|(session, _, _)| session);
    if pool.is_empty() {
        state.idle.remove(&login.host);
    }
    taken
}

/// How often a running transfer's byte count is sampled for its speed.
const SAMPLE_EVERY: Duration = Duration::from_millis(250);

/// How long to wait before each new try after a connection drops.
#[cfg(not(test))]
const RETRY_AFTER: [Duration; 3] = [
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(10),
];
/// The same number of tries, quickly, for tests.
#[cfg(test)]
const RETRY_AFTER: [Duration; 3] = [Duration::from_millis(5); 3];

/// Tries the transfer, and again on a new session after a dropped
/// connection, a few times, waiting longer each time. The item stays
/// Transferring meanwhile and says what it waits for.
async fn attempt(
    inner: &Arc<Inner>,
    run: &Run,
    sftp: &mut Option<Arc<dyn SftpPort>>,
    last: &mut Option<Arc<dyn SftpPort>>,
    origin: &mut Option<Arc<dyn SftpPort>>,
) -> Ended {
    let mut cancelled = run.cancel.clone();
    let mut why = SftpError::Closed.to_string();
    // Why the source side of a copy could not be opened, for `why`.
    let mut later: Option<String> = None;
    // A session another transfer left may have died since: it costs no try.
    let mut pooled = false;
    if let Some(session) = take_idle(inner, &run.target.login) {
        *sftp = Some(Arc::clone(&session));
        *last = Some(session);
        pooled = true;
    }
    let mut waits = RETRY_AFTER.iter();
    loop {
        if let Some(cause) = verdict(inner, &run.target) {
            return Ended::Refused(cause);
        }
        set_note(inner, run.id, None);
        let session = if let Some(session) = sftp.clone() {
            Some(session)
        } else {
            let side = run.target.side();
            let opened = tokio::select! {
                biased;
                _ = cancelled.changed() => return Ended::Ran(Err(SftpError::Cancelled)),
                opened = open_side(inner, &side) => opened,
            };
            match opened {
                Ok(session) => {
                    *sftp = Some(Arc::clone(&session));
                    *last = Some(Arc::clone(&session));
                    Some(session)
                }
                Err(Opened::Refused(cause)) => return Ended::Refused(cause),
                Err(Opened::Later(cause)) => {
                    why = cause;
                    None
                }
            }
        };
        if let Some(session) = session {
            let result = match &run.target.job {
                TransferJob::Download(job) => {
                    session
                        .download(job, run.progress.clone(), run.cancel.clone())
                        .await
                }
                TransferJob::Upload(job) => {
                    session
                        .upload(job, run.progress.clone(), run.cancel.clone())
                        .await
                }
                TransferJob::Copy(job) => {
                    match copy_job(inner, run, origin, &*session, job, &mut later).await {
                        Ok(result) => result,
                        Err(ended) => return ended,
                    }
                }
            };
            match result {
                Err(SftpError::Closed) => {
                    *sftp = None;
                    *origin = None;
                    why = later
                        .take()
                        .unwrap_or_else(|| SftpError::Closed.to_string());
                    if pooled {
                        pooled = false;
                        continue;
                    }
                }
                other => return Ended::Ran(other),
            }
        }
        pooled = false;
        let Some(wait) = waits.next() else { break };
        set_note(
            inner,
            run.id,
            Some(format!(
                "Waiting for the connection, retry in {} s",
                wait.as_secs().max(1)
            )),
        );
        let slept = tokio::select! {
            () = tokio::time::sleep(*wait) => true,
            _ = cancelled.changed() => false,
        };
        if !slept {
            return Ended::Ran(Err(SftpError::Cancelled));
        }
    }
    Ended::Failed(why)
}

/// The error of a refused login on either host of the transfer, if any.
fn refusal_of(state: &State, target: &Target) -> Option<String> {
    refusal_for(state, &target.login).or_else(|| {
        let from = target.origin.as_ref()?;
        refusal_for(state, &from.login)
    })
}

fn verdict(inner: &Inner, target: &Target) -> Option<String> {
    refusal_of(&inner.lock(), target)
}

/// Runs a host-to-host copy to `session`, the destination, opening the
/// source side first. `Err` ends the worker: the login was refused, or the
/// transfer was cancelled meanwhile. A source that cannot be reached for
/// now is a closed connection, with its cause in `later`.
async fn copy_job(
    inner: &Arc<Inner>,
    run: &Run,
    origin: &mut Option<Arc<dyn SftpPort>>,
    session: &dyn SftpPort,
    job: &HostCopy,
    later: &mut Option<String>,
) -> Result<Result<u64, SftpError>, Ended> {
    // The source gets a session of its own, so a copy holds one per side
    // whatever the hosts are.
    let from = if let Some(from) = origin.clone() {
        from
    } else if let Some(side) = &run.target.origin {
        let mut cancelled = run.cancel.clone();
        let opened = tokio::select! {
            biased;
            _ = cancelled.changed() => return Err(Ended::Ran(Err(SftpError::Cancelled))),
            opened = open_side(inner, side) => opened,
        };
        match opened {
            Ok(from) => {
                *origin = Some(Arc::clone(&from));
                from
            }
            Err(Opened::Refused(cause)) => return Err(Ended::Refused(cause)),
            Err(Opened::Later(cause)) => {
                *later = Some(cause);
                return Ok(Err(SftpError::Closed));
            }
        }
    } else {
        return Ok(Err(SftpError::Closed));
    };
    Ok(crate::copy::copy(
        &*from,
        session,
        job,
        run.progress.clone(),
        run.cancel.clone(),
    )
    .await)
}

fn set_note(inner: &Inner, id: u64, note: Option<String>) {
    if let Some(item) = inner.lock().items.get_mut(&id) {
        item.note = note;
    }
}

enum Opened {
    /// Logging in again may work after the next wait.
    Later(String),
    /// Refused or cancelled: logging in again would only ask again or
    /// count against the account.
    Refused(String),
}

/// An SFTP session of its own on the host's shared connection. One login
/// at a time per host: a worker that waited behind a refusal finds the
/// verdict instead of asking again.
async fn open_side(inner: &Arc<Inner>, side: &Side) -> Result<Arc<dyn SftpPort>, Opened> {
    let gate = Arc::clone(inner.lock().gates.entry(side.host.clone()).or_default());
    let connection = {
        let _one = gate.lock().await;
        if let Some(cause) = refusal_for(&inner.lock(), &side.login) {
            return Err(Opened::Refused(cause));
        }
        match inner
            .connections
            .acquire(&side.login, Arc::clone(&side.prompter))
            .await
        {
            Ok(connection) => connection,
            Err(
                error @ (ConnectError::AuthFailed { .. }
                | ConnectError::Cancelled
                | ConnectError::HostKeyChanged { .. }
                | ConnectError::HostKeyRevoked { .. }
                | ConnectError::HostKeyRejected { .. }),
            ) => {
                let cause = error.to_string();
                refuse(inner, &side.login, &cause);
                return Err(Opened::Refused(cause));
            }
            Err(error) => return Err(Opened::Later(error.to_string())),
        }
    };
    let session = connection
        .open_sftp()
        .await
        .map_err(|error| Opened::Later(error.to_string()))?;
    retry_discards(inner, &side.login, Arc::clone(&session));
    Ok(session)
}

/// Records the refusal and fails every waiting item of that login, once.
/// Items of the same host id under another login (it was edited) are not
/// touched.
fn refuse(inner: &Arc<Inner>, login: &Login, cause: &str) {
    let mut state = inner.lock();
    state
        .refused
        .retain(|r| !(r.login.host == login.host && same_login(&r.login, login)));
    // One verdict per login, a few at most: hosts are few.
    if state.refused.len() >= 64 {
        state.refused.remove(0);
    }
    state.refused.push(Refusal {
        login: login.clone(),
        cause: cause.to_owned(),
    });
    let waiting: Vec<u64> = state
        .items
        .iter()
        .filter(|(_, item)| item.target.uses(login))
        .map(|(id, _)| *id)
        .collect();
    for id in waiting {
        if state.machine.fail_queued(id, cause).is_ok() {
            release(&mut state, id);
        }
    }
}

/// How far removing a transfer's part files got.
enum Discarded {
    Done,
    /// No session could be reached: the files wait for one.
    Unreachable,
    /// The session answered with an error other than a lost connection.
    Failed(String),
}

/// Removes the part files of a transfer that will not run again, through
/// `hint`, a browse session of the host, or a connection that is live now.
/// It never logs in or asks: a cancel must not start a prompt, and what
/// cannot be reached stays for the next transfer of the same file to
/// resume or replace.
async fn discard_target(
    inner: &Arc<Inner>,
    target: &Target,
    hint: Option<&Arc<dyn SftpPort>>,
) -> Discarded {
    if let Some(session) = hint {
        match session.discard(&target.job).await {
            Ok(()) => return Discarded::Done,
            Err(SftpError::Closed) => {}
            Err(error) => return Discarded::Failed(error.to_string()),
        }
    }
    let browse = inner
        .lock()
        .sessions
        .values()
        .find(|s| s.host == target.host && same_login(&s.login, &target.login))
        .map(|s| Arc::clone(&s.sftp));
    if let Some(session) = browse {
        match session.discard(&target.job).await {
            Ok(()) => return Discarded::Done,
            Err(SftpError::Closed) => {}
            Err(error) => return Discarded::Failed(error.to_string()),
        }
    }
    if let Some(connection) = inner.connections.live(&target.login)
        && let Ok(session) = connection.open_sftp().await
    {
        match session.discard(&target.job).await {
            Ok(()) => return Discarded::Done,
            Err(SftpError::Closed) => {}
            Err(error) => return Discarded::Failed(error.to_string()),
        }
    }
    Discarded::Unreachable
}

#[cfg(test)]
mod tests;

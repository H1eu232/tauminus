// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! An SSH connector and connection for use case tests, with no network.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tauminus_domain::{
    AuthOptions, Bind, BindAddress, Destination, Endpoint, Forward, HostId, HostName, ProcessName,
    Route, SessionOptions, SshTarget, TerminalSize, UserName,
};
use tokio::sync::watch;

use crate::connections::Login;
use crate::ports::{
    Answer, BoxFuture, Clock, ConnectError, Credentials, ForwardHandle, ForwardStatus, LocalPorts,
    Prompt, Prompter, ScriptOutcome, ServiceProbe, SshConnection, SshConnector, TerminalStream,
    TunnelError,
};

/// How the fake server or network refuses a listener, instead of the port
/// being busy.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Fault {
    /// This account may not bind.
    Permission,
    /// The server refuses a remote rule.
    Denied,
}

/// What the fake destination answers to a probe, and how often it was asked.
pub(crate) struct FakeService {
    pub(crate) asked: AtomicUsize,
    pub(crate) answer: Mutex<Result<(), String>>,
    /// How long the destination takes to answer.
    pub(crate) delay: Mutex<Duration>,
}

impl Default for FakeService {
    fn default() -> Self {
        Self {
            asked: AtomicUsize::new(0),
            answer: Mutex::new(Ok(())),
            delay: Mutex::new(Duration::ZERO),
        }
    }
}

/// Wall-clock milliseconds a test sets.
#[derive(Default)]
pub(crate) struct FakeClock(pub(crate) AtomicU64);

impl Clock for FakeClock {
    fn unix_ms(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// This machine's ports, as a test sets them: which are taken, who holds
/// them, and how many lookups were made.
#[derive(Default)]
pub(crate) struct FakePorts {
    /// Shared with the connector, whose listeners fail on these.
    pub(crate) taken: Arc<Mutex<HashSet<u16>>>,
    pub(crate) owners: Mutex<HashMap<u16, String>>,
    /// The address and port each owner lookup was asked about.
    pub(crate) owner_asked: Mutex<Vec<(std::net::IpAddr, u16)>>,
    pub(crate) owner_lookups: AtomicUsize,
    pub(crate) free_checks: AtomicUsize,
    /// The destination of a remote rule's probe: connects made, and what
    /// each one found.
    pub(crate) connects: AtomicUsize,
    pub(crate) connect_answer: Mutex<Option<String>>,
}

impl LocalPorts for FakePorts {
    fn owner(&self, address: std::net::IpAddr, port: u16) -> BoxFuture<'_, Option<ProcessName>> {
        self.owner_asked.lock().unwrap().push((address, port));
        self.owner_lookups.fetch_add(1, Ordering::Relaxed);
        let name = self.owners.lock().unwrap().get(&port).cloned();
        Box::pin(async move { name.and_then(|n| ProcessName::new(&n)) })
    }

    fn is_free(&self, _address: BindAddress, port: u16) -> bool {
        self.free_checks.fetch_add(1, Ordering::Relaxed);
        !self.taken.lock().unwrap().contains(&port)
    }

    fn connect<'a>(&'a self, _to: &'a Destination) -> BoxFuture<'a, Result<(), String>> {
        self.connects.fetch_add(1, Ordering::Relaxed);
        let answer = self.connect_answer.lock().unwrap().clone();
        Box::pin(async move { answer.map_or(Ok(()), Err) })
    }
}

#[derive(Default)]
pub(crate) struct FakeConnector {
    /// Logins made so far, with whether each forwards the agent.
    pub(crate) logins: Mutex<Vec<bool>>,
    /// How long each login takes.
    pub(crate) delay: Duration,
    pub(crate) fetch_password: bool,
    /// Every connection made, so a test can close one.
    pub(crate) made: Mutex<Vec<Arc<FakeConnection>>>,
    pub(crate) refuse: AtomicBool,
    /// Files each new connection's server holds, by path.
    pub(crate) seeded: Mutex<std::collections::BTreeMap<String, FakeFile>>,
    /// Fails logins as an unreachable network would, for a while.
    pub(crate) unreachable: AtomicBool,
    /// Ports other processes hold: a listener on one fails as busy.
    pub(crate) busy: Arc<Mutex<HashSet<u16>>>,
    pub(crate) fault: Arc<Mutex<Option<Fault>>>,
    /// Refuses the next listener only.
    pub(crate) fault_once: Arc<Mutex<Option<Fault>>>,
    pub(crate) service: Arc<FakeService>,
}

impl SshConnector for FakeConnector {
    fn connection<'a>(
        &'a self,
        _target: &'a SshTarget,
        _prompter: Arc<dyn Prompter>,
        credentials: Arc<Credentials>,
        forward_agent: bool,
    ) -> BoxFuture<'a, Result<Arc<dyn SshConnection>, ConnectError>> {
        Box::pin(async move {
            tokio::time::sleep(self.delay).await;
            if self.refuse.load(Ordering::Relaxed) {
                return Err(ConnectError::Cancelled);
            }
            if self.unreachable.load(Ordering::Relaxed) {
                return Err(ConnectError::Timeout {
                    host: "db".into(),
                    port: 22,
                    seconds: 15,
                });
            }
            if self.fetch_password {
                credentials
                    .fetch(tauminus_domain::SecretSlot::Password)
                    .await?;
            }
            self.logins.lock().unwrap().push(forward_agent);
            let connection = Arc::new(FakeConnection {
                busy: Arc::clone(&self.busy),
                fault: Arc::clone(&self.fault),
                fault_once: Arc::clone(&self.fault_once),
                service: Arc::clone(&self.service),
                ..FakeConnection::default()
            });
            // Files every new connection's server holds from the start.
            for (path, file) in self.seeded.lock().unwrap().iter() {
                connection
                    .sftp
                    .store
                    .files
                    .lock()
                    .unwrap()
                    .insert(path.clone(), file.clone());
            }
            self.made.lock().unwrap().push(Arc::clone(&connection));
            Ok(connection as Arc<dyn SshConnection>)
        })
    }

    fn run_script<'a>(
        &'a self,
        _target: &'a SshTarget,
        _prompter: Arc<dyn Prompter>,
        _credentials: Arc<Credentials>,
        _script: &'a str,
    ) -> BoxFuture<'a, Result<ScriptOutcome, ConnectError>> {
        Box::pin(async { Err(ConnectError::Cancelled) })
    }
}

impl FakeConnector {
    pub(crate) fn logins(&self) -> usize {
        self.logins.lock().unwrap().len()
    }
}

#[derive(Default)]
pub(crate) struct FakeConnection {
    pub(crate) closed: AtomicBool,
    pub(crate) next_port: AtomicUsize,
    /// Forwards started, kept so a test can end them.
    pub(crate) forwards: Mutex<Vec<Arc<watch::Sender<ForwardStatus>>>>,
    /// One per forward started; closed once its handle drops.
    pub(crate) stops: Mutex<Vec<watch::Receiver<()>>>,
    pub(crate) sftp: Arc<FakeSftp>,
    /// SFTP sessions opened on this connection.
    pub(crate) sftp_opens: AtomicUsize,
    pub(crate) busy: Arc<Mutex<HashSet<u16>>>,
    pub(crate) fault: Arc<Mutex<Option<Fault>>>,
    pub(crate) fault_once: Arc<Mutex<Option<Fault>>>,
    pub(crate) service: Arc<FakeService>,
    /// Each listener started: its port, and how many listeners of this
    /// connection were still held at that moment.
    pub(crate) starts: Mutex<Vec<(u16, usize)>>,
    /// Each listener's port, with the receiver that closes when it stops.
    pub(crate) listening: Mutex<Vec<(bool, Bind, watch::Receiver<()>)>>,
    /// Each preview listener started on this connection.
    pub(crate) previews: Arc<Mutex<Vec<FakePreview>>>,
    /// While set, a preview listener does not finish starting until it is
    /// notified, so a test can close a preview that is still opening.
    pub(crate) preview_gate: Arc<Mutex<Option<Arc<tokio::sync::Notify>>>>,
    /// While set, a preview listener's port is not free until the test
    /// drops its `finished` sender, so teardown can be seen in progress.
    pub(crate) preview_hold: Arc<AtomicBool>,
}

/// A preview listener the fake connection opened.
pub(crate) struct FakePreview {
    pub(crate) port: u16,
    pub(crate) read_only: bool,
    /// Closes once the listener is dropped.
    pub(crate) stopped: watch::Receiver<()>,
    /// Lets a test report what the listener saw.
    pub(crate) status: Arc<watch::Sender<crate::preview::PreviewStatus>>,
    /// Kept while the listener is held; dropping it frees the port.
    pub(crate) finished: Mutex<Option<watch::Sender<()>>>,
}

/// Bytes in the fake's file when a test sets none.
const FAKE_SIZE: u64 = 10;

/// SFTP whose transfers take `delay` each, move a file of `size` bytes one
/// at a time, leave a partial copy when stopped, and remember what ran.
#[derive(Default)]
pub(crate) struct FakeSftp {
    pub(crate) delay: Mutex<Duration>,
    pub(crate) running: AtomicUsize,
    pub(crate) most_at_once: AtomicUsize,
    pub(crate) downloads: Mutex<Vec<crate::ports::Download>>,
    pub(crate) uploads: Mutex<Vec<crate::ports::Upload>>,
    /// Transfers that fail as a dropped connection would, before one works.
    pub(crate) drops: AtomicUsize,
    /// Bytes in the file; [`FAKE_SIZE`] when 0.
    pub(crate) size: AtomicU64,
    /// Bytes of the partial copy a stopped transfer left, if any.
    pub(crate) part: Mutex<Option<u64>>,
    /// Fails the next transfer with this server error once `size / 2`
    /// bytes are in place, leaving the partial copy.
    pub(crate) fail: Mutex<Option<String>>,
    /// Connection drops that cut a transfer once `size / 2` bytes are in
    /// place, leaving the partial copy, one per count.
    pub(crate) cut: AtomicUsize,
    /// The server gives no modification time: nothing can resume.
    pub(crate) restart: AtomicBool,
    /// How long a plan and a discard take, for tests that cancel meanwhile.
    pub(crate) plan_delay: Mutex<Duration>,
    pub(crate) discard_delay: Mutex<Duration>,
    /// The source of the part file: a remote path, and for an upload also
    /// the local one. A job of another source finds no part file of its own.
    pub(crate) part_owner: Mutex<Option<String>>,
    /// Makes every discard fail: `"closed"` for a lost connection, else a
    /// server error with this text. The part file stays.
    pub(crate) discard_error: Mutex<Option<String>>,
    pub(crate) discard_calls: AtomicUsize,
    /// Panics inside the next discard, once, as a bug in an adapter would.
    pub(crate) discard_panics: AtomicBool,
    pub(crate) plans: Mutex<Vec<crate::ports::TransferJob>>,
    pub(crate) discards: Mutex<Vec<crate::ports::TransferJob>>,
    /// The files this server holds, and what a host-to-host copy keeps.
    pub(crate) store: Arc<Store>,
}

/// File data in memory, for host-to-host copies.
#[derive(Clone, Default)]
pub(crate) struct FakeFile {
    pub(crate) data: Vec<u8>,
    pub(crate) modified: Option<u64>,
    pub(crate) mode: Option<u32>,
}

/// A partial copy on the destination, as the adapter's part file and
/// record keep it.
#[derive(Clone, Default)]
pub(crate) struct FakePart {
    pub(crate) data: Vec<u8>,
    pub(crate) acked: u64,
    /// Size and time of the source it copies.
    pub(crate) source: (u64, Option<u64>, String, String),
}

/// Bytes read from a source and not yet acknowledged by a destination,
/// shared by the two fakes of a copy so the most at once is seen.
#[derive(Default)]
pub(crate) struct Meter {
    pub(crate) held: AtomicUsize,
    pub(crate) peak: AtomicUsize,
}

impl Meter {
    fn take(&self, bytes: usize) {
        let now = self.held.fetch_add(bytes, Ordering::SeqCst) + bytes;
        self.peak.fetch_max(now, Ordering::SeqCst);
    }

    fn give(&self, bytes: usize) {
        self.held.fetch_sub(bytes, Ordering::SeqCst);
    }
}

/// The state of a fake server's files, shared with its readers and writers.
#[derive(Default)]
pub(crate) struct Store {
    pub(crate) files: Mutex<std::collections::BTreeMap<String, FakeFile>>,
    pub(crate) parts: Mutex<std::collections::BTreeMap<String, FakePart>>,
    pub(crate) meter: Mutex<Arc<Meter>>,
    pub(crate) read_delay: Mutex<Duration>,
    pub(crate) write_delay: Mutex<Duration>,
    /// Writes at or past this offset fail as a dropped connection, once.
    pub(crate) cut_at: Mutex<Option<u64>>,
    /// Reads (offset, len) in the order they were asked.
    pub(crate) reads: Mutex<Vec<(u64, u32)>>,
    /// Sessions ended by [`crate::ports::RemoteRead::close`].
    pub(crate) closed_reads: AtomicUsize,
    pub(crate) checkpoints: AtomicUsize,
    /// Paths the fake server resolves to another (links), for `canonicalize`.
    pub(crate) resolves: Mutex<std::collections::BTreeMap<String, String>>,
    /// Opening a file for reading never answers.
    pub(crate) stall_open_read: AtomicBool,
    /// Opening the destination of a copy never answers, once it has made
    /// its part file (which it removes again when dropped, as the adapter
    /// does).
    pub(crate) stall_open_write: AtomicBool,
    /// Reads never answer.
    pub(crate) stall_read: AtomicBool,
    /// The server reports no size for a file it opens for reading.
    pub(crate) no_size: AtomicBool,
    /// `canonicalize` fails as a lost link, this many times.
    pub(crate) canon_lost: AtomicUsize,
    /// `canonicalize` never answers.
    pub(crate) canon_stalls: AtomicBool,
    /// `canonicalize` fails.
    pub(crate) canon_fails: AtomicBool,
    /// What `fstat` says the time of the open file is, over the file's.
    pub(crate) fstat_modified: Mutex<Option<u64>>,
    /// The copies opened on this server, as the adapter received them.
    pub(crate) opened: Mutex<Vec<crate::ports::HostCopy>>,
    /// Targets whose record of a partial copy is on disk.
    pub(crate) records: Mutex<std::collections::BTreeSet<String>>,
    /// How long `finish` takes.
    pub(crate) finish_delay: Mutex<Duration>,
    /// How many partial copies were dropped for a mismatch.
    pub(crate) restarts: AtomicUsize,
    /// Every [`RemoteWrite::feed`](crate::ports::RemoteWrite::feed), in order.
    pub(crate) fed: Mutex<Vec<(u64, Vec<u8>)>>,
    /// Mode and time each finished copy was given.
    pub(crate) finished: Mutex<Vec<(String, crate::ports::CopyMeta)>>,
    /// Bytes the fake gives per read and takes per write.
    pub(crate) chunk: AtomicUsize,
}

impl Store {
    fn chunk(&self) -> u32 {
        match self.chunk.load(Ordering::SeqCst) {
            0 => 64 * 1024,
            n => u32::try_from(n).unwrap_or(u32::MAX),
        }
    }
}

struct FakeReader {
    store: Arc<Store>,
    entry: crate::ports::RemoteEntry,
}

impl crate::ports::RemoteRead for FakeReader {
    fn entry(&self) -> &crate::ports::RemoteEntry {
        &self.entry
    }
    fn chunk(&self) -> u32 {
        self.store.chunk()
    }
    fn read(
        &self,
        offset: u64,
        len: u32,
    ) -> BoxFuture<'_, Result<Vec<u8>, crate::ports::SftpError>> {
        let meter = Arc::clone(&self.store.meter.lock().unwrap());
        meter.take(len as usize);
        self.store.reads.lock().unwrap().push((offset, len));
        let delay = *self.store.read_delay.lock().unwrap();
        let stalled = self.store.stall_read.load(Ordering::SeqCst);
        Box::pin(async move {
            if stalled {
                std::future::pending::<()>().await;
            }
            tokio::time::sleep(delay).await;
            let files = self.store.files.lock().unwrap();
            let data = files.get(&self.entry.name).map_or(&[][..], |f| &f.data[..]);
            let from = usize::try_from(offset).unwrap_or(usize::MAX);
            let to = from.saturating_add(len as usize);
            if to > data.len() {
                meter.give(len as usize);
                return Err(crate::ports::SftpError::Changed);
            }
            Ok(data[from..to].to_vec())
        })
    }
    fn fstat(&self) -> BoxFuture<'_, Result<crate::ports::RemoteEntry, crate::ports::SftpError>> {
        let found = self
            .store
            .files
            .lock()
            .unwrap()
            .get(&self.entry.name)
            .cloned();
        let mut entry = self.entry.clone();
        if let Some(file) = found {
            entry.size = file.data.len() as u64;
            entry.modified = file.modified;
        }
        if let Some(modified) = *self.store.fstat_modified.lock().unwrap() {
            entry.modified = Some(modified);
        }
        Box::pin(async move { Ok(entry) })
    }
    fn close(&self) -> BoxFuture<'_, ()> {
        self.store.closed_reads.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {})
    }
}

struct FakeWriter {
    store: Arc<Store>,
    job: crate::ports::HostCopy,
    offset: AtomicU64,
    ended: AtomicBool,
}

impl crate::ports::RemoteWrite for FakeWriter {
    fn offset(&self) -> u64 {
        self.offset.load(Ordering::SeqCst)
    }
    fn chunk(&self) -> u32 {
        self.store.chunk()
    }
    fn tail(&self, from: u64, to: u64) -> BoxFuture<'_, Option<Vec<u8>>> {
        let part = self.store.parts.lock().unwrap().get(&self.job.to).cloned();
        Box::pin(async move {
            let part = part?;
            let (from, to) = (usize::try_from(from).ok()?, usize::try_from(to).ok()?);
            part.data.get(from..to).map(<[u8]>::to_vec)
        })
    }
    fn restart(&self) -> BoxFuture<'_, Result<(), crate::ports::SftpError>> {
        self.store.restarts.fetch_add(1, Ordering::SeqCst);
        if let Some(part) = self.store.parts.lock().unwrap().get_mut(&self.job.to) {
            part.data.clear();
            part.acked = 0;
        }
        self.offset.store(0, Ordering::SeqCst);
        Box::pin(async { Ok(()) })
    }
    fn feed(&self, at: u64, data: &[u8]) {
        self.store.fed.lock().unwrap().push((at, data.to_vec()));
    }
    fn write(
        &self,
        offset: u64,
        data: Vec<u8>,
    ) -> BoxFuture<'_, Result<(), crate::ports::SftpError>> {
        let delay = *self.store.write_delay.lock().unwrap();
        let meter = Arc::clone(&self.store.meter.lock().unwrap());
        Box::pin(async move {
            tokio::time::sleep(delay).await;
            let len = data.len();
            let cut = {
                let mut cut = self.store.cut_at.lock().unwrap();
                if cut.is_some_and(|at| offset >= at) {
                    cut.take();
                    true
                } else {
                    false
                }
            };
            if cut {
                meter.give(len);
                return Err(crate::ports::SftpError::Closed);
            }
            if let Some(part) = self.store.parts.lock().unwrap().get_mut(&self.job.to) {
                let at = usize::try_from(offset).unwrap_or(usize::MAX);
                if part.data.len() < at + len {
                    part.data.resize(at + len, 0);
                }
                part.data[at..at + len].copy_from_slice(&data);
            }
            meter.give(len);
            Ok(())
        })
    }
    fn checkpoint(&self) -> BoxFuture<'_, ()> {
        self.store.checkpoints.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {})
    }
    fn acked(&self, upto: u64) {
        if let Some(part) = self.store.parts.lock().unwrap().get_mut(&self.job.to) {
            part.acked = upto;
        }
    }
    fn finish(
        &self,
        meta: crate::ports::CopyMeta,
    ) -> BoxFuture<'_, Result<(), crate::ports::SftpError>> {
        self.ended.store(true, Ordering::SeqCst);
        let delay = *self.store.finish_delay.lock().unwrap();
        Box::pin(async move {
            tokio::time::sleep(delay).await;
            let mut files = self.store.files.lock().unwrap();
            if !self.job.overwrite && files.contains_key(&self.job.to) {
                // A file appeared there meanwhile: the part and its record go.
                self.store.parts.lock().unwrap().remove(&self.job.to);
                self.store.records.lock().unwrap().remove(&self.job.to);
                return Err(crate::ports::SftpError::Exists(self.job.to.clone()));
            }
            let part = self.store.parts.lock().unwrap().remove(&self.job.to);
            self.store.records.lock().unwrap().remove(&self.job.to);
            let existing = files.get(&self.job.to).and_then(|f| f.mode);
            files.insert(
                self.job.to.clone(),
                FakeFile {
                    data: part.map(|p| p.data).unwrap_or_default(),
                    modified: meta.modified,
                    mode: Some(tauminus_domain::copy_mode(meta.mode, existing)),
                },
            );
            self.store
                .finished
                .lock()
                .unwrap()
                .push((self.job.to.clone(), meta));
            Ok(())
        })
    }
    fn abort(&self, keep: bool) -> BoxFuture<'_, ()> {
        if self.ended.load(Ordering::SeqCst) {
            return Box::pin(async {});
        }
        if keep {
            self.store
                .records
                .lock()
                .unwrap()
                .insert(self.job.to.clone());
        } else {
            self.store.parts.lock().unwrap().remove(&self.job.to);
            self.store.records.lock().unwrap().remove(&self.job.to);
        }
        Box::pin(async {})
    }
}

impl FakeSftp {
    fn total(&self) -> u64 {
        match self.size.load(Ordering::SeqCst) {
            0 => FAKE_SIZE,
            n => n,
        }
    }

    async fn transfer(
        &self,
        owner: String,
        resume: bool,
        progress: watch::Sender<crate::ports::TransferProgress>,
        mut cancel: watch::Receiver<()>,
    ) -> Result<u64, crate::ports::SftpError> {
        let dropped = self
            .drops
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok();
        if dropped {
            return Err(crate::ports::SftpError::Closed);
        }
        let total = self.total();
        let now = self.running.fetch_add(1, Ordering::SeqCst) + 1;
        self.most_at_once.fetch_max(now, Ordering::SeqCst);
        let step = *self.delay.lock().unwrap() / u32::try_from(total).unwrap_or(1);
        let ours = self.part_owner.lock().unwrap().as_ref() == Some(&owner);
        *self.part_owner.lock().unwrap() = Some(owner);
        let from = if resume && ours && !self.restart.load(Ordering::SeqCst) {
            self.part.lock().unwrap().unwrap_or(0).min(total)
        } else {
            0
        };
        let failing = self.fail.lock().unwrap().take();
        progress.send_replace(crate::ports::TransferProgress {
            done: from,
            total,
            resumed_from: from,
        });
        *self.part.lock().unwrap() = Some(from);
        let cut = self
            .cut
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok();
        let mut result = Ok(total - from);
        for at in from..total {
            if cut && at >= total / 2 {
                result = Err(crate::ports::SftpError::Closed);
                break;
            }
            if failing.is_some() && at >= total / 2 {
                result = Err(crate::ports::SftpError::Server(failing.clone().unwrap()));
                break;
            }
            let stopped = tokio::select! {
                () = tokio::time::sleep(step) => false,
                _ = cancel.changed() => true,
            };
            if stopped {
                result = Err(crate::ports::SftpError::Cancelled);
                break;
            }
            progress.send_modify(|p| p.done = at + 1);
            *self.part.lock().unwrap() = Some(at + 1);
        }
        if result.is_ok() {
            *self.part.lock().unwrap() = None;
        }
        self.running.fetch_sub(1, Ordering::SeqCst);
        result
    }
}

impl crate::ports::SftpPort for FakeSftp {
    fn list<'a>(
        &'a self,
        _dir: &'a str,
    ) -> BoxFuture<'a, Result<Vec<crate::ports::RemoteEntry>, crate::ports::SftpError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn stat<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<crate::ports::RemoteEntry, crate::ports::SftpError>> {
        let found = self.store.files.lock().unwrap().get(path).cloned();
        Box::pin(async move {
            match found {
                Some(file) => Ok(crate::ports::RemoteEntry {
                    name: path.to_owned(),
                    kind: crate::ports::EntryKind::File,
                    size: file.data.len() as u64,
                    modified: file.modified,
                    mode: file.mode,
                }),
                None => Err(crate::ports::SftpError::Server(format!("no {path}"))),
            }
        })
    }
    fn open_read<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<Arc<dyn crate::ports::RemoteRead>, crate::ports::SftpError>> {
        let store = Arc::clone(&self.store);
        let found = store.files.lock().unwrap().get(path).cloned();
        let unsized_source = store.no_size.load(Ordering::SeqCst);
        let stalled = store.stall_open_read.load(Ordering::SeqCst);
        Box::pin(async move {
            if stalled {
                std::future::pending::<()>().await;
            }
            if unsized_source {
                return Err(crate::ports::SftpError::Server(
                    "the source host does not report the file size".into(),
                ));
            }
            let file =
                found.ok_or_else(|| crate::ports::SftpError::Server(format!("no {path}")))?;
            Ok(Arc::new(FakeReader {
                store,
                entry: crate::ports::RemoteEntry {
                    // The path, so the reader finds the file again.
                    name: path.to_owned(),
                    kind: crate::ports::EntryKind::File,
                    size: file.data.len() as u64,
                    modified: file.modified,
                    mode: file.mode,
                },
            }) as Arc<dyn crate::ports::RemoteRead>)
        })
    }
    fn open_write<'a>(
        &'a self,
        job: &'a crate::ports::HostCopy,
        source: &'a crate::ports::RemoteEntry,
    ) -> BoxFuture<'a, Result<Arc<dyn crate::ports::RemoteWrite>, crate::ports::SftpError>> {
        let store = Arc::clone(&self.store);
        store.opened.lock().unwrap().push(job.clone());
        Box::pin(async move {
            if !job.overwrite && store.files.lock().unwrap().contains_key(&job.to) {
                return Err(crate::ports::SftpError::Exists(job.to.clone()));
            }
            let now = (
                source.size,
                source.modified,
                job.from_login.clone(),
                job.to_login.clone(),
            );
            let offset = {
                let mut parts = store.parts.lock().unwrap();
                let kept = parts
                    .get(&job.to)
                    .filter(|p| {
                        job.resume
                            && now.1.is_some()
                            && p.source == now
                            && p.acked > 0
                            && p.acked < source.size
                    })
                    .map(|p| p.acked);
                let offset = kept.unwrap_or(0);
                if let Some(acked) = kept
                    && let Some(part) = parts.get_mut(&job.to)
                {
                    part.data
                        .truncate(usize::try_from(acked).unwrap_or(usize::MAX));
                } else {
                    parts.insert(
                        job.to.clone(),
                        FakePart {
                            source: now,
                            ..FakePart::default()
                        },
                    );
                }
                offset
            };
            if store.stall_open_write.load(Ordering::SeqCst) {
                // The adapter's guard: a part file this try made goes when
                // the open is dropped; one it continues stays.
                struct Made(Arc<Store>, String, bool);
                impl Drop for Made {
                    fn drop(&mut self) {
                        if self.2 {
                            self.0.parts.lock().unwrap().remove(&self.1);
                        }
                    }
                }
                let _guard = Made(Arc::clone(&store), job.to.clone(), offset == 0);
                std::future::pending::<()>().await;
            }
            Ok(Arc::new(FakeWriter {
                store,
                job: job.clone(),
                offset: AtomicU64::new(offset),
                ended: AtomicBool::new(false),
            }) as Arc<dyn crate::ports::RemoteWrite>)
        })
    }
    fn canonicalize<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<String, crate::ports::SftpError>> {
        let resolved = self.store.resolves.lock().unwrap().get(path).cloned();
        let broken = self.store.canon_fails.load(Ordering::SeqCst);
        let stalled = self.store.canon_stalls.load(Ordering::SeqCst);
        let lost = self
            .store
            .canon_lost
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok();
        Box::pin(async move {
            if lost {
                return Err(crate::ports::SftpError::Closed);
            }
            if stalled {
                std::future::pending::<()>().await;
            }
            if broken {
                return Err(crate::ports::SftpError::Server("no realpath".into()));
            }
            Ok(resolved.unwrap_or_else(|| {
                if path == "." {
                    "/home/ops".to_owned()
                } else {
                    path.to_owned()
                }
            }))
        })
    }
    fn mkdir<'a>(&'a self, _path: &'a str) -> BoxFuture<'a, Result<(), crate::ports::SftpError>> {
        Box::pin(async { Ok(()) })
    }
    fn remove_file<'a>(
        &'a self,
        _path: &'a str,
    ) -> BoxFuture<'a, Result<(), crate::ports::SftpError>> {
        Box::pin(async { Ok(()) })
    }
    fn remove_dir<'a>(
        &'a self,
        _path: &'a str,
    ) -> BoxFuture<'a, Result<(), crate::ports::SftpError>> {
        Box::pin(async { Ok(()) })
    }
    fn rename<'a>(
        &'a self,
        _from: &'a str,
        _to: &'a str,
    ) -> BoxFuture<'a, Result<(), crate::ports::SftpError>> {
        Box::pin(async { Ok(()) })
    }
    fn chmod<'a>(
        &'a self,
        _path: &'a str,
        _mode: u32,
    ) -> BoxFuture<'a, Result<(), crate::ports::SftpError>> {
        Box::pin(async { Ok(()) })
    }
    fn download<'a>(
        &'a self,
        job: &'a crate::ports::Download,
        progress: watch::Sender<crate::ports::TransferProgress>,
        cancel: watch::Receiver<()>,
    ) -> BoxFuture<'a, Result<u64, crate::ports::SftpError>> {
        self.downloads.lock().unwrap().push(job.clone());
        Box::pin(self.transfer(job.remote.clone(), job.resume, progress, cancel))
    }
    fn upload<'a>(
        &'a self,
        job: &'a crate::ports::Upload,
        progress: watch::Sender<crate::ports::TransferProgress>,
        cancel: watch::Receiver<()>,
    ) -> BoxFuture<'a, Result<u64, crate::ports::SftpError>> {
        self.uploads.lock().unwrap().push(job.clone());
        let owner = format!("{}\n{}", job.remote, job.local.display());
        Box::pin(self.transfer(owner, job.resume, progress, cancel))
    }
    fn resume_plan<'a>(
        &'a self,
        job: &'a crate::ports::TransferJob,
    ) -> BoxFuture<'a, Result<tauminus_domain::Start, crate::ports::SftpError>> {
        self.plans.lock().unwrap().push(job.clone());
        let (resume, owner) = match job {
            crate::ports::TransferJob::Download(d) => (d.resume, d.remote.clone()),
            crate::ports::TransferJob::Upload(u) => {
                (u.resume, format!("{}\n{}", u.remote, u.local.display()))
            }
            crate::ports::TransferJob::Copy(c) => (c.resume, format!("{}\n{}", c.to, c.from)),
        };
        let (resume, part) = if let crate::ports::TransferJob::Copy(c) = job {
            (
                resume,
                self.store.parts.lock().unwrap().get(&c.to).map(|p| p.acked),
            )
        } else {
            let ours = self.part_owner.lock().unwrap().as_ref() == Some(&owner);
            (resume && ours, *self.part.lock().unwrap())
        };
        let total = self.total();
        let delay = *self.plan_delay.lock().unwrap();
        Box::pin(async move {
            tokio::time::sleep(delay).await;
            Ok(match part {
                Some(offset)
                    if resume
                        && !self.restart.load(Ordering::SeqCst)
                        && offset > 0
                        && offset < total =>
                {
                    tauminus_domain::Start::Resume { offset }
                }
                _ => tauminus_domain::Start::Fresh,
            })
        })
    }
    fn discard<'a>(
        &'a self,
        job: &'a crate::ports::TransferJob,
    ) -> BoxFuture<'a, Result<(), crate::ports::SftpError>> {
        let delay = *self.discard_delay.lock().unwrap();
        let owner = match job {
            crate::ports::TransferJob::Download(d) => d.remote.clone(),
            crate::ports::TransferJob::Upload(u) => {
                format!("{}\n{}", u.remote, u.local.display())
            }
            crate::ports::TransferJob::Copy(c) => format!("{}\n{}", c.to, c.from),
        };
        Box::pin(async move {
            tokio::time::sleep(delay).await;
            self.discard_calls.fetch_add(1, Ordering::SeqCst);
            assert!(
                !self.discard_panics.swap(false, Ordering::SeqCst),
                "the adapter panicked"
            );
            match self.discard_error.lock().unwrap().clone() {
                Some(why) if why == "closed" => return Err(crate::ports::SftpError::Closed),
                Some(why) => return Err(crate::ports::SftpError::Server(why)),
                None => {}
            }
            // A part file of another source is not this job's to remove.
            let mut part = self.part_owner.lock().unwrap();
            if part.as_ref().is_some_and(|mine| *mine != owner) {
                return Ok(());
            }
            *part = None;
            drop(part);
            self.discards.lock().unwrap().push(job.clone());
            if let crate::ports::TransferJob::Copy(c) = job {
                self.store.parts.lock().unwrap().remove(&c.to);
            }
            *self.part.lock().unwrap() = None;
            Ok(())
        })
    }
}

impl FakeConnection {
    /// The way to open a preview listener for a rule instance whose stop
    /// signal is `rule_stop`: as the adapter does, it is refused once the
    /// instance stopped, and the listener ends, with a terminal state, when
    /// the instance stops.
    fn preview_starter(&self, rule_stop: watch::Receiver<()>) -> crate::preview::PreviewStarter {
        let previews = Arc::clone(&self.previews);
        let gate = Arc::clone(&self.preview_gate);
        let pinned = Arc::clone(&self.preview_hold);
        crate::preview::PreviewStarter::new(move |read_only| {
            // As the adapter: a preview belongs to its rule instance.
            if rule_stop.has_changed().is_err() {
                return Box::pin(async { Err(TunnelError::Closed) });
            }
            let mut previews = previews.lock().unwrap();
            let port = 41_000 + u16::try_from(previews.len()).unwrap();
            let (status_tx, status) = watch::channel(crate::preview::PreviewStatus::default());
            let (stop, stopped) = watch::channel(());
            let (finished_tx, finished) = watch::channel(());
            let status_tx = Arc::new(status_tx);
            let mut rule = rule_stop.clone();
            let ended = Arc::clone(&status_tx);
            tokio::spawn(async move {
                while rule.changed().await.is_ok() {}
                ended.send_modify(|s| {
                    s.failure = Some(tauminus_domain::PreviewFailure::TunnelNotRunning);
                    s.ended = true;
                });
            });
            previews.push(FakePreview {
                port,
                read_only,
                stopped,
                status: Arc::clone(&status_tx),
                finished: Mutex::new(pinned.load(Ordering::Relaxed).then_some(finished_tx)),
            });
            let listener = crate::preview::PreviewListener::new(port, status, stop, finished);
            let gate = gate.lock().unwrap().clone();
            Box::pin(async move {
                if let Some(gate) = gate {
                    gate.notified().await;
                }
                Ok(listener)
            })
        })
    }
}

impl FakeConnection {
    /// Forwards whose handle is still held.
    pub(crate) fn live_forwards(&self) -> usize {
        self.stops
            .lock()
            .unwrap()
            .iter()
            .filter(|stop| stop.has_changed().is_ok())
            .count()
    }
}

impl FakeConnection {
    /// Ends every forward this connection runs, as a dropped link does.
    pub(crate) fn drop_link(&self) {
        self.closed.store(true, Ordering::Relaxed);
        for status in self.forwards.lock().unwrap().iter() {
            status.send_modify(|s| s.ended = Some("the connection closed".into()));
        }
    }
}

impl SshConnection for FakeConnection {
    fn open_shell<'a>(
        &'a self,
        _size: TerminalSize,
        _options: &'a SessionOptions,
    ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>> {
        Box::pin(async { Err(ConnectError::Cancelled) })
    }

    fn start_forward<'a>(
        &'a self,
        forward: &'a Forward,
    ) -> BoxFuture<'a, Result<ForwardHandle, TunnelError>> {
        Box::pin(async move {
            if self.closed.load(Ordering::Relaxed) {
                return Err(TunnelError::Closed);
            }
            let fault = self
                .fault_once
                .lock()
                .unwrap()
                .take()
                .or(*self.fault.lock().unwrap());
            match fault {
                Some(Fault::Permission) => {
                    return Err(TunnelError::BindPermission {
                        address: "127.0.0.1".into(),
                    });
                }
                Some(Fault::Denied) => return Err(TunnelError::Denied("localhost:9000".into())),
                None => {}
            }
            // A listener of this connection that is still held keeps what it
            // binds: another listener collides when the addresses overlap.
            let wanted = forward.bind();
            let held_here = self
                .listening
                .lock()
                .unwrap()
                .iter()
                .any(|(remote, bind, stop)| {
                    // A server's listener and one on this machine never collide.
                    *remote == (forward.kind() == tauminus_domain::ForwardKind::Remote)
                        && bind.overlaps(wanted)
                        && stop.has_changed().is_ok()
                });
            let first = wanted.address.local_addresses()[0];
            if held_here || self.busy.lock().unwrap().contains(&wanted.port) {
                return Err(TunnelError::PortInUse {
                    address: std::net::SocketAddr::new(first, wanted.port).to_string(),
                    port: wanted.port,
                });
            }
            let port = match forward.bind().port {
                0 => {
                    40_000 + u16::try_from(self.next_port.fetch_add(1, Ordering::Relaxed)).unwrap()
                }
                port => port,
            };
            let held = self.live_forwards();
            self.starts.lock().unwrap().push((port, held));
            let (status_tx, status) = watch::channel(ForwardStatus::default());
            let status_tx = Arc::new(status_tx);
            self.forwards.lock().unwrap().push(Arc::clone(&status_tx));
            let (stop, stopped) = watch::channel(());
            self.listening.lock().unwrap().push((
                forward.kind() == tauminus_domain::ForwardKind::Remote,
                Bind {
                    port,
                    ..forward.bind()
                },
                stopped.clone(),
            ));
            let rule_stop = stopped.clone();
            self.stops.lock().unwrap().push(stopped);
            let (_, finished) = watch::channel(());
            let service = Arc::clone(&self.service);
            let probe = ServiceProbe::new(move || {
                service.asked.fetch_add(1, Ordering::Relaxed);
                let answer = service.answer.lock().unwrap().clone();
                let delay = *service.delay.lock().unwrap();
                Box::pin(async move {
                    tokio::time::sleep(delay).await;
                    answer
                })
            });
            let handle = ForwardHandle::new(port, status, stop, finished).with_probe(probe);
            if forward.kind() != tauminus_domain::ForwardKind::Local {
                return Ok(handle);
            }
            let starter = self.preview_starter(rule_stop);
            Ok(handle.with_preview(starter))
        })
    }

    fn open_control<'a>(
        &'a self,
        _command: &'a str,
    ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>> {
        Box::pin(async { Err(ConnectError::Cancelled) })
    }

    fn open_sftp(&self) -> BoxFuture<'_, Result<Arc<dyn crate::ports::SftpPort>, ConnectError>> {
        self.sftp_opens.fetch_add(1, Ordering::SeqCst);
        let sftp = Arc::clone(&self.sftp) as Arc<dyn crate::ports::SftpPort>;
        Box::pin(async move { Ok(sftp) })
    }

    fn is_open(&self) -> bool {
        !self.closed.load(Ordering::Relaxed)
    }

    fn closed(&self) -> BoxFuture<'_, ()> {
        Box::pin(std::future::pending())
    }
}

pub(crate) struct NoPrompts;

impl Prompter for NoPrompts {
    fn ask(&self, _prompt: Prompt) -> BoxFuture<'_, Answer> {
        Box::pin(async { Answer::Cancel })
    }
}

pub(crate) fn prompter() -> Arc<dyn Prompter> {
    Arc::new(NoPrompts)
}

/// A login for host `id` to `address`.
pub(crate) fn login(id: &str, address: &str) -> Login {
    let destination = Endpoint::new(
        UserName::parse("ops").unwrap(),
        HostName::parse(address).unwrap(),
        22,
    )
    .unwrap();
    Login::new(
        HostId::parse(id).unwrap(),
        SshTarget::new(destination, vec![], Route::Direct, AuthOptions::default()).unwrap(),
        None,
        Arc::default(),
    )
}

/// A host list in memory, at a version that each save moves on. A save
/// against any other version conflicts, as the file store's does.
#[derive(Default)]
pub(crate) struct FakeHostStore {
    saved: Mutex<(u64, Option<tauminus_domain::Inventory>)>,
    ids: AtomicUsize,
}

impl FakeHostStore {
    pub(crate) fn saved(&self) -> Option<tauminus_domain::Inventory> {
        self.saved.lock().unwrap().1.clone()
    }
}

impl crate::ports::HostStore for FakeHostStore {
    fn load(
        &self,
    ) -> BoxFuture<
        '_,
        Result<(tauminus_domain::Inventory, crate::ports::StoreVersion), crate::ports::StoreError>,
    > {
        let (version, saved) = self.saved.lock().unwrap().clone();
        Box::pin(async move {
            Ok((
                saved.unwrap_or_default(),
                crate::ports::StoreVersion(Some(version)),
            ))
        })
    }

    fn save<'a>(
        &'a self,
        inventory: &'a tauminus_domain::Inventory,
        read: crate::ports::StoreVersion,
    ) -> BoxFuture<'a, Result<crate::ports::StoreVersion, crate::ports::StoreError>> {
        Box::pin(async move {
            let mut saved = self.saved.lock().unwrap();
            if read != crate::ports::StoreVersion(Some(saved.0)) {
                return Err(crate::ports::StoreError::Conflict);
            }
            *saved = (saved.0 + 1, Some(inventory.clone()));
            Ok(crate::ports::StoreVersion(Some(saved.0)))
        })
    }

    fn new_id(&self) -> String {
        format!("host{}", self.ids.fetch_add(1, Ordering::SeqCst))
    }
}

/// A snippet library in memory. `fail_next` makes the next save fail.
#[derive(Default)]
pub(crate) struct FakeSnippetStore {
    saved: Mutex<Option<tauminus_domain::Library>>,
    fail: AtomicBool,
    ids: AtomicUsize,
}

impl FakeSnippetStore {
    pub(crate) fn saved(&self) -> Option<tauminus_domain::Library> {
        self.saved.lock().unwrap().clone()
    }

    pub(crate) fn fail_next(&self) {
        self.fail.store(true, Ordering::SeqCst);
    }
}

impl crate::ports::SnippetStore for FakeSnippetStore {
    fn load(&self) -> BoxFuture<'_, Result<tauminus_domain::Library, crate::ports::StoreError>> {
        let saved = self.saved().unwrap_or_default();
        Box::pin(async move { Ok(saved) })
    }

    fn save<'a>(
        &'a self,
        library: &'a tauminus_domain::Library,
    ) -> BoxFuture<'a, Result<(), crate::ports::StoreError>> {
        Box::pin(async move {
            if self.fail.swap(false, Ordering::SeqCst) {
                return Err(crate::ports::StoreError::Io(std::io::Error::other(
                    "disk full",
                )));
            }
            *self.saved.lock().unwrap() = Some(library.clone());
            Ok(())
        })
    }

    fn new_id(&self) -> String {
        format!("snippet{}", self.ids.fetch_add(1, Ordering::SeqCst))
    }
}

/// A trigger library in memory. `fail_next` makes the next save fail.
#[derive(Default)]
pub(crate) struct FakeTriggerStore {
    saved: Mutex<Option<tauminus_domain::TriggerLibrary>>,
    fail: AtomicBool,
    ids: AtomicUsize,
}

impl FakeTriggerStore {
    pub(crate) fn saved(&self) -> Option<tauminus_domain::TriggerLibrary> {
        self.saved.lock().unwrap().clone()
    }

    pub(crate) fn fail_next(&self) {
        self.fail.store(true, Ordering::SeqCst);
    }
}

impl crate::ports::TriggerStore for FakeTriggerStore {
    fn load(
        &self,
    ) -> BoxFuture<'_, Result<tauminus_domain::TriggerLibrary, crate::ports::StoreError>> {
        let saved = self.saved().unwrap_or_default();
        Box::pin(async move { Ok(saved) })
    }

    fn save<'a>(
        &'a self,
        library: &'a tauminus_domain::TriggerLibrary,
    ) -> BoxFuture<'a, Result<(), crate::ports::StoreError>> {
        Box::pin(async move {
            if self.fail.swap(false, Ordering::SeqCst) {
                return Err(crate::ports::StoreError::Io(std::io::Error::other(
                    "disk full",
                )));
            }
            *self.saved.lock().unwrap() = Some(library.clone());
            Ok(())
        })
    }

    fn new_id(&self) -> String {
        format!("set{}", self.ids.fetch_add(1, Ordering::SeqCst))
    }
}

/// The sync review notes in memory. `fail_next` makes the next save fail.
/// The version is a count of saves.
#[derive(Default)]
pub(crate) struct FakeTrustStore {
    saved: Mutex<(crate::trust::Approvals, u64)>,
    fail: AtomicBool,
}

impl FakeTrustStore {
    pub(crate) fn saved(&self) -> crate::trust::Approvals {
        self.saved.lock().unwrap().0.clone()
    }

    pub(crate) fn fail_next(&self) {
        self.fail.store(true, Ordering::SeqCst);
    }
}

impl crate::ports::TrustStore for FakeTrustStore {
    fn load(
        &self,
    ) -> BoxFuture<
        '_,
        Result<
            (Arc<crate::trust::Approvals>, crate::ports::StoreVersion),
            crate::ports::StoreError,
        >,
    > {
        let (saved, version) = self.saved.lock().unwrap().clone();
        Box::pin(async move { Ok((Arc::new(saved), crate::ports::StoreVersion(Some(version)))) })
    }

    fn save<'a>(
        &'a self,
        approvals: &'a crate::trust::Approvals,
        read: crate::ports::StoreVersion,
    ) -> BoxFuture<'a, Result<(), crate::ports::StoreError>> {
        Box::pin(async move {
            if self.fail.swap(false, Ordering::SeqCst) {
                return Err(crate::ports::StoreError::Io(std::io::Error::other(
                    "disk full",
                )));
            }
            let mut saved = self.saved.lock().unwrap();
            if read != crate::ports::StoreVersion(Some(saved.1)) {
                return Err(crate::ports::StoreError::Conflict);
            }
            *saved = (approvals.clone(), saved.1 + 1);
            Ok(())
        })
    }
}

/// Every key's public half is `ssh-ed25519 <key>`; a key starting `bad`
/// is no key.
pub(crate) struct Derive;

impl crate::ports::KeyDeriver for Derive {
    fn public_key(&self, private_key: &str, _: Option<&str>) -> Result<String, String> {
        if private_key.starts_with("bad") {
            return Err("not a key".into());
        }
        Ok(format!("ssh-ed25519 {private_key}"))
    }
}

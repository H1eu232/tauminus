// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! `tauminus-guard broker`: the threads around [`core::Core`].
//!
//! - stdin reader: frames from the desktop, at most 1 MiB each.
//! - stdout writer: one queue of at most 64 frames and 4 MiB.
//! - acceptor: checks each peer's uid, refuses past 32 open connections.
//! - one thread per connection: reads the request within 2 s, waits for the
//!   verdict, and notices when the check goes away.
//! - one worker: runs `Policy::check`, one evaluation at a time.
//! - spool: drains and acknowledges, so its lock wait never stalls a call.
//! - main: owns the core, the lock and the socket, and wakes at the core's
//!   next deadline.
//!
//! Memory is bounded: 32 connections of at most 512 KiB, one inbound frame
//! of 1 MiB, an outbound queue of 4 MiB, one snapshot and one evaluation.

pub(crate) mod core;

use std::collections::HashMap;
use std::collections::VecDeque;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use tauminus_domain::{CheckFailure, Policy, Verdict};

use self::core::{ConnId, Core, Exit, Output};
use crate::check::Deadline;
use crate::reason::Reason;
use crate::spool::{Batch, Spool};
use crate::sys;
use crate::wire::{
    self, Choice, DESKTOP_FRAME, FrameError, FromDesktop, HelperId, Key, Outcome, PROTOCOL, Reply,
    Request, SOCKET_FRAME, ToDesktop,
};

/// Open check connections, held ones included.
pub(crate) const MAX_CONNECTIONS: usize = 32;
/// Frames waiting for the desktop.
pub(crate) const QUEUE_FRAMES: usize = 64;
/// Bytes waiting for the desktop.
pub(crate) const QUEUE_BYTES: usize = 4 << 20;
/// From accept to the full request read.
pub(crate) const REQUEST_READ: Duration = Duration::from_secs(2);
/// From `hello` sent to the lock taken.
pub(crate) const LOCK_WAIT: Duration = Duration::from_secs(16);
/// The spool lock in a drain.
const SPOOL_LOCK: Duration = Duration::from_secs(1);
/// How often a waiting connection looks for its check going away.
const POLL: Duration = Duration::from_millis(100);
/// The longest socket path `sun_path` holds, without its final zero.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) const MAX_SOCKET_PATH: usize = 107;
#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub(crate) const MAX_SOCKET_PATH: usize = 103;
/// Largest helper binary the broker hashes at start.
const MAX_HELPER: u64 = 64 << 20;

/// The broker's input from every thread.
enum Event {
    Desktop(Result<FromDesktop, FrameError>),
    Request {
        conn: ConnId,
        read_at: Instant,
        request: Request,
        reply: SyncSender<Reply>,
    },
    Closed(ConnId),
    Evaluated {
        id: u64,
        revision: u64,
        result: Result<Verdict, CheckFailure>,
    },
    Drained(Option<Batch>),
    Acknowledged(Option<bool>),
    /// The helper binary is still the one the broker started from.
    HelperChecked,
    /// The helper binary is no longer the one the broker started from.
    HelperChanged,
    WriteFailed,
}

struct Job {
    id: u64,
    policy: Arc<Policy>,
    command: Arc<str>,
}

enum SpoolJob {
    Drain,
    Acknowledge(Key, u64),
}

/// Where a broker lives, from its `--socket` argument.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Paths {
    pub(crate) socket: PathBuf,
    pub(crate) lock: PathBuf,
    /// The spool's data file, `None` without an absolute `HOME`.
    pub(crate) spool: Option<PathBuf>,
}

/// Names the broker's files: the socket `<base>/tauminus/guard/<stem>.sock`
/// with a stem of lower-case hex digits and `-`, the lock beside it, and
/// the spool `~/.local/state/tauminus/guard-spool/<stem>.jsonl`. `Err`
/// carries the `error` code.
pub(crate) fn paths(socket: &Path, home: Option<&Path>) -> Result<Paths, &'static str> {
    let text = socket.to_str().ok_or("folder-unsafe")?;
    if !socket.is_absolute() {
        return Err("folder-unsafe");
    }
    if text.len() > MAX_SOCKET_PATH {
        return Err("socket-path-too-long");
    }
    let stem = socket
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_suffix(".sock"))
        .filter(|stem| {
            !stem.is_empty()
                && stem
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b) || b == b'-')
        })
        .ok_or("folder-unsafe")?;
    let folder = socket.parent().ok_or("folder-unsafe")?;
    let spool = home.filter(|home| home.is_absolute()).map(|home| {
        home.join(".local/state/tauminus/guard-spool")
            .join(format!("{stem}.jsonl"))
    });
    Ok(Paths {
        socket: socket.to_path_buf(),
        lock: folder.join(format!("{stem}.lock")),
        spool,
    })
}

/// The helper's own binary: inode, modification time and SHA-256.
fn helper_id(exe: &Path) -> io::Result<HelperId> {
    let meta = fs::metadata(exe)?;
    let mut bytes = Vec::new();
    fs::File::open(exe)?
        .take(MAX_HELPER)
        .read_to_end(&mut bytes)?;
    Ok(HelperId {
        inode: meta.ino().to_string(),
        mtime: stamp(&meta),
        sha256: sys::hex(&Sha256::digest(&bytes)),
    })
}

fn stamp(meta: &fs::Metadata) -> String {
    format!("{}.{:09}", meta.mtime(), meta.mtime_nsec())
}

/// Runs the broker until its channel ends. Returns the process exit code.
pub(crate) fn run(socket: &Path) -> i32 {
    let started = Instant::now();
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let paths = paths(socket, home.as_deref());
    let spool = paths
        .as_ref()
        .ok()
        .and_then(|paths| paths.spool.as_deref())
        .and_then(Spool::new);
    if let Some(spool) = &spool {
        let _ = sys::create_private_dir(spool.folder());
    }
    let exe = std::env::current_exe().ok();
    let helper = exe.as_deref().and_then(|exe| helper_id(exe).ok());
    let mut startup = match (&paths, &spool, &helper) {
        (Err(code), _, _) => Some(*code),
        (Ok(_), None, _) => Some("folder-unsafe"),
        (Ok(_), Some(_), None) => Some("helper-changed"),
        (Ok(_), Some(_), Some(_)) => None,
    };
    let hello = ToDesktop::Hello {
        protocol: PROTOCOL,
        version: env!("CARGO_PKG_VERSION"),
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        spool: spool
            .as_ref()
            .and_then(|spool| spool.data().to_str())
            .unwrap_or_default()
            .to_owned(),
        helper: helper.clone().unwrap_or(HelperId {
            inode: String::new(),
            mtime: String::new(),
            sha256: String::new(),
        }),
    };
    if let (Ok(paths), None) = (&paths, startup) {
        startup = prepare_folder(&paths.socket).err();
    }

    let (events, inbox) = mpsc::sync_channel::<Event>(256);
    let outbox = Arc::new(Outbox::default());
    spawn_stdin(events.clone());
    spawn_stdout(Arc::clone(&outbox), events.clone());
    let jobs = spawn_worker(events.clone());
    let helper_checks = exe
        .zip(helper.clone())
        .map(|(exe, helper)| spawn_helper_watch(exe, helper, events.clone()));
    let spool_jobs = spool
        .clone()
        .map(|spool| spawn_spool(spool, events.clone()));

    let mut runtime = Runtime {
        core: Core::new(started, hello),
        outbox,
        replies: HashMap::new(),
        jobs,
        spool_jobs,
        paths: paths.ok(),
        startup,
        locking: None,
        lock: None,
        bound: false,
        events,
        helper_checks,
        link_lost: false,
        spool,
        lost: None,
    };
    runtime.run(&inbox)
}

/// The verdict a client gets. Once a frame to the desktop was lost, an allow
/// becomes `check-failed`: the core queues a call's record before its
/// verdict, so an allow is given only when its record was queued.
fn after_loss(reply: Reply, link_lost: bool) -> Reply {
    match reply {
        Reply::Verdict {
            decision: Choice::Allow,
            ..
        } if link_lost => Reply::deny(Reason::CheckFailed),
        reply @ Reply::Verdict { .. } => reply,
    }
}

/// Creates the socket's folder and the one above with mode 0700 when
/// missing, then applies the folder rule to the socket's folder.
fn prepare_folder(socket: &Path) -> Result<(), &'static str> {
    let folder = socket.parent().ok_or("folder-unsafe")?;
    let _ = sys::create_private_dir(folder);
    sys::check_folder(folder, sys::euid()).map_err(|_| "folder-unsafe")
}

struct Runtime {
    core: Core,
    outbox: Arc<Outbox>,
    replies: HashMap<ConnId, SyncSender<Reply>>,
    jobs: SyncSender<Job>,
    spool_jobs: Option<SyncSender<SpoolJob>>,
    paths: Option<Paths>,
    startup: Option<&'static str>,
    /// The lock wait's deadline, while it runs.
    locking: Option<Instant>,
    lock: Option<sys::Lock>,
    bound: bool,
    events: SyncSender<Event>,
    /// Asks the helper watch for a check. `None` when the binary was not
    /// identified at start.
    helper_checks: Option<SyncSender<()>>,
    /// A frame to the desktop could not be queued, so the broker is ending
    /// and no `call` record of a later verdict would reach the desktop.
    link_lost: bool,
    /// Where denials go whose `call` record could not be queued.
    spool: Option<Spool>,
    /// The thread that writes them, started at the first.
    lost: Option<LostSpool>,
}

impl LostSpool {
    /// Waits for the writer to finish, until the deadline at the latest.
    /// A write stuck on a slow folder is left behind when the process
    /// exits.
    fn finish(self) {
        let Self {
            jobs,
            done,
            deadline,
        } = self;
        drop(jobs);
        let _ = done.recv_timeout(deadline.saturating_duration_since(Instant::now()));
    }
}

/// A denial whose `call` record did not fit the queue to the desktop.
struct Lost {
    agent: Key,
    reason: Reason,
    command: String,
}

/// The writer of [`Lost`] records. It runs off the main thread, so a slow
/// home folder delays neither a verdict nor the removal of the socket.
struct LostSpool {
    jobs: SyncSender<Lost>,
    /// Gets one message when the writer has written every record.
    done: Receiver<()>,
    /// When shutdown stops waiting for the writer.
    deadline: Instant,
}

impl Runtime {
    fn run(&mut self, inbox: &Receiver<Event>) -> i32 {
        loop {
            let now = Instant::now();
            let mut wake = self.core.next_deadline();
            if self.locking.is_some() {
                wake = wake.min(now + Duration::from_millis(20));
            }
            match inbox.recv_timeout(wake.saturating_duration_since(now)) {
                Ok(event) => self.event(event),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => self.core.exit(Exit::EndOfInput),
            }
            self.try_lock();
            self.core.tick(Instant::now());
            if let Some(code) = self.outputs() {
                return code;
            }
        }
    }

    fn event(&mut self, event: Event) {
        let now = Instant::now();
        match event {
            Event::Desktop(Ok(frame)) => self.core.desktop(now, frame),
            Event::Desktop(Err(FrameError::Closed)) | Event::WriteFailed => {
                self.core.exit(Exit::EndOfInput);
            }
            Event::Desktop(Err(_)) => self.core.exit(Exit::Error("protocol-error")),
            Event::Request {
                conn,
                read_at,
                request,
                reply,
            } => {
                self.replies.insert(conn, reply);
                self.core.request(now, read_at, conn, request);
            }
            Event::Closed(conn) => {
                self.replies.remove(&conn);
                self.core.closed(now, conn);
            }
            Event::Evaluated {
                id,
                revision,
                result,
            } => self
                .core
                .evaluated(now, id, revision, result.as_ref().map_err(|f| *f)),
            Event::Drained(batch) => self.core.drained(batch),
            Event::Acknowledged(remaining) => self.core.acknowledged(remaining),
            Event::HelperChecked => self.core.helper_checked(now),
            Event::HelperChanged => self.core.exit(Exit::Error("helper-changed")),
        }
    }

    /// One attempt at the lock while the wait runs; binds on success.
    fn try_lock(&mut self) {
        let (Some(deadline), Some(paths)) = (self.locking, self.paths.clone()) else {
            return;
        };
        if self.core.exited() {
            return;
        }
        let Ok(file) = sys::open_private(&paths.lock, false) else {
            self.locking = None;
            self.core.exit(Exit::Error("folder-unsafe"));
            return;
        };
        match sys::lock_until(file, Instant::now()) {
            Ok(lock) => {
                self.locking = None;
                self.lock = Some(lock);
                match bind(&paths.socket) {
                    Ok(listener) => {
                        self.bound = true;
                        spawn_acceptor(listener, self.events.clone());
                        let socket = paths.socket.to_string_lossy().into_owned();
                        self.core.bound(socket);
                    }
                    Err(_) => self.core.exit(Exit::Error("folder-unsafe")),
                }
            }
            Err(_) if Instant::now() >= deadline => {
                self.locking = None;
                self.core.exit(Exit::Error("broker-busy"));
            }
            Err(_) => {}
        }
    }

    /// Carries out the core's outputs. `Some` with the exit code when the
    /// broker must end.
    fn outputs(&mut self) -> Option<i32> {
        loop {
            let outputs = self.core.take();
            if outputs.is_empty() {
                return None;
            }
            for output in outputs {
                match output {
                    Output::Desktop(frame) => {
                        let pushed = !self.link_lost
                            && wire::encode(&frame, DESKTOP_FRAME)
                                .is_some_and(|bytes| self.outbox.push(bytes));
                        if !pushed {
                            self.link_lost = true;
                            self.core.exit(Exit::Error("queue-full"));
                            self.spool_lost(&frame);
                        }
                    }
                    Output::Reply(conn, reply) => {
                        if let Some(sender) = self.replies.remove(&conn) {
                            let _ = sender.try_send(after_loss(reply, self.link_lost));
                        }
                    }
                    Output::Evaluate {
                        id,
                        policy,
                        command,
                    } => {
                        // The worker takes one job at a time and the core
                        // sends the next only after the last result.
                        if self
                            .jobs
                            .try_send(Job {
                                id,
                                policy,
                                command,
                            })
                            .is_err()
                        {
                            self.core.exit(Exit::Error("protocol-error"));
                        }
                    }
                    Output::StartLock => match self.startup {
                        Some(code) => self.core.exit(Exit::Error(code)),
                        None => self.locking = Some(Instant::now() + LOCK_WAIT),
                    },
                    Output::Drain => self.spool_job(SpoolJob::Drain),
                    Output::Acknowledge { epoch, upto } => {
                        self.spool_job(SpoolJob::Acknowledge(epoch, upto));
                    }
                    Output::CheckHelper => {
                        // A full queue means a check is already pending.
                        let watched = self.helper_checks.as_ref().is_some_and(|checks| {
                            !matches!(
                                checks.try_send(()),
                                Err(mpsc::TrySendError::Disconnected(()))
                            )
                        });
                        if !watched {
                            self.core.exit(Exit::Error("helper-changed"));
                        }
                    }
                    Output::Exit(exit) => return Some(self.shutdown(exit)),
                }
            }
        }
    }

    /// Hands the denial of a `call` record that could not be queued to the
    /// lost-record writer, which puts it in the spool for the desktop's next
    /// connection. An allowed call goes in as `check-failed`, the verdict
    /// its client gets once the link is lost. The hand-over never waits.
    fn spool_lost(&mut self, frame: &ToDesktop) {
        let ToDesktop::Call {
            call,
            outcome,
            reason,
        } = frame
        else {
            return;
        };
        let Some(spool) = self.spool.clone() else {
            return;
        };
        let reason = match outcome {
            Outcome::Allowed => Reason::CheckFailed,
            Outcome::Denied => Reason::from_id(reason).unwrap_or(Reason::CheckFailed),
        };
        let lost = self.lost.get_or_insert_with(|| spawn_lost_spool(spool));
        // A full queue loses the record; the verdict stands either way.
        let _ = lost.jobs.try_send(Lost {
            agent: call.agent.clone(),
            reason,
            command: call.command.clone(),
        });
    }

    fn spool_job(&mut self, job: SpoolJob) {
        let sent = self
            .spool_jobs
            .as_ref()
            .is_some_and(|jobs| jobs.try_send(job).is_ok());
        if !sent {
            self.core.drained(None);
        }
    }

    fn shutdown(&mut self, exit: Exit) -> i32 {
        if self.bound
            && let Some(paths) = &self.paths
        {
            let _ = fs::remove_file(&paths.socket);
        }
        let code = match exit {
            Exit::EndOfInput => 0,
            Exit::Error(code) => {
                if let Some(frame) = wire::encode(&ToDesktop::Error { code }, DESKTOP_FRAME) {
                    self.outbox.force(frame);
                }
                1
            }
        };
        self.outbox.drain(Instant::now() + Duration::from_secs(1));
        // The lost records are written beside the drain. A write stuck on a
        // slow folder is left behind when the process exits.
        if let Some(lost) = self.lost.take() {
            lost.finish();
        }
        code
    }
}

/// Binds the socket with mode 0600 from creation. Called with the lock
/// held, so no other broker uses the name. The path must be absent or hold
/// a leftover socket of this user with mode 0600, read without following a
/// link; anything else stays where it is and the bind fails.
fn bind(socket: &Path) -> io::Result<UnixListener> {
    match sys::check_socket(socket, sys::euid()) {
        Ok(()) => fs::remove_file(socket)?,
        Err(sys::Unsafe::Missing) => {}
        Err(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "the socket path holds something other than our socket",
            ));
        }
    }
    sys::with_umask(0o177, || UnixListener::bind(socket))
}

fn spawn_stdin(events: SyncSender<Event>) {
    thread::spawn(move || {
        let mut stdin = io::stdin().lock();
        loop {
            let frame = wire::read_frame(&mut stdin, DESKTOP_FRAME)
                .and_then(|body| wire::parse::<FromDesktop>(&body));
            let end = frame.is_err();
            if events.send(Event::Desktop(frame)).is_err() || end {
                return;
            }
        }
    });
}

fn spawn_stdout(outbox: Arc<Outbox>, events: SyncSender<Event>) {
    thread::spawn(move || {
        let mut stdout = io::stdout().lock();
        while let Some(frame) = outbox.pop() {
            let written = stdout.write_all(&frame).and_then(|()| stdout.flush());
            outbox.done(frame.len());
            if written.is_err() {
                let _ = events.send(Event::WriteFailed);
                return;
            }
        }
    });
}

fn spawn_worker(events: SyncSender<Event>) -> SyncSender<Job> {
    let (jobs, receive) = mpsc::sync_channel::<Job>(1);
    thread::spawn(move || {
        while let Ok(job) = receive.recv() {
            let result = catch_unwind(AssertUnwindSafe(|| job.policy.check(&job.command)))
                .map_err(|_| CheckFailure::Failed);
            let event = Event::Evaluated {
                id: job.id,
                revision: job.policy.revision.get(),
                result,
            };
            if events.send(event).is_err() {
                return;
            }
        }
    });
    jobs
}

/// Starts the writer of lost records. All its writes share one deadline of
/// `SPOOL_LOCK` from now, which also caps how long shutdown waits for it.
fn spawn_lost_spool(spool: Spool) -> LostSpool {
    let deadline = Instant::now() + SPOOL_LOCK;
    lost_writer(deadline, move |lost| {
        // A failed write loses the record; the verdict stands either way.
        let _ = spool.append(
            Some(&lost.agent),
            lost.reason,
            Some(&lost.command),
            deadline,
        );
    })
}

/// A thread that runs `write` for each [`Lost`] sent to it.
fn lost_writer(deadline: Instant, mut write: impl FnMut(Lost) + Send + 'static) -> LostSpool {
    let (jobs, receive) = mpsc::sync_channel::<Lost>(64);
    let (finished, done) = mpsc::sync_channel::<()>(1);
    thread::spawn(move || {
        while let Ok(lost) = receive.recv() {
            write(lost);
        }
        let _ = finished.send(());
    });
    LostSpool {
        jobs,
        done,
        deadline,
    }
}

/// Starts the thread that compares the helper binary with the one the broker
/// started from, each time it is asked, and reports each comparison. The
/// `stat` runs here, so a slow folder cannot stop the broker's loop; the core
/// ends the broker when a comparison does not report in `HELPER_CHECK`. Inode
/// and modification time are those of ADR 0045, case (b).
fn spawn_helper_watch(exe: PathBuf, helper: HelperId, events: SyncSender<Event>) -> SyncSender<()> {
    let (checks, receive) = mpsc::sync_channel::<()>(1);
    thread::spawn(move || {
        while receive.recv().is_ok() {
            let same = fs::metadata(&exe).is_ok_and(|meta| {
                meta.ino().to_string() == helper.inode && stamp(&meta) == helper.mtime
            });
            if !same {
                let _ = events.send(Event::HelperChanged);
                return;
            }
            // The loop waits for this: a comparison that never reports ends
            // the broker.
            if events.send(Event::HelperChecked).is_err() {
                return;
            }
        }
    });
    checks
}

fn spawn_spool(spool: Spool, events: SyncSender<Event>) -> SyncSender<SpoolJob> {
    let (jobs, receive) = mpsc::sync_channel::<SpoolJob>(1);
    thread::spawn(move || {
        while let Ok(job) = receive.recv() {
            let deadline = Instant::now() + SPOOL_LOCK;
            let event = match job {
                SpoolJob::Drain => Event::Drained(spool.drain(deadline)),
                SpoolJob::Acknowledge(epoch, upto) => {
                    Event::Acknowledged(spool.acknowledge(&epoch, upto, deadline))
                }
            };
            if events.send(event).is_err() {
                return;
            }
        }
    });
    jobs
}

fn spawn_acceptor(listener: UnixListener, events: SyncSender<Event>) {
    let open = Arc::new(AtomicUsize::new(0));
    let uid = sys::euid();
    thread::spawn(move || {
        let mut next: ConnId = 1;
        for stream in listener.incoming() {
            let Ok(stream) = stream else {
                // Out of descriptors: wait for some to close rather than
                // spin on the same error.
                #[expect(clippy::disallowed_methods, reason = "no async runtime in the helper")]
                thread::sleep(Duration::from_millis(50));
                continue;
            };
            // A peer of another user is closed unread.
            if sys::peer_uid(&stream).ok() != Some(uid) {
                continue;
            }
            if open.load(Ordering::Acquire) >= MAX_CONNECTIONS {
                refuse(&stream);
                continue;
            }
            open.fetch_add(1, Ordering::AcqRel);
            let conn = next;
            next += 1;
            let open = Arc::clone(&open);
            let events = events.clone();
            thread::spawn(move || {
                serve(&stream, conn, &events);
                open.fetch_sub(1, Ordering::AcqRel);
            });
        }
    });
}

/// `broker-full`, written without reading the request.
fn refuse(stream: &UnixStream) {
    let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
    let _ = wire::write_frame(
        &mut &*stream,
        &Reply::deny(Reason::BrokerFull),
        SOCKET_FRAME,
    );
}

/// One connection: one request, one verdict.
fn serve(stream: &UnixStream, conn: ConnId, events: &SyncSender<Event>) {
    let accepted = Instant::now();
    let request = wire::read_frame(
        &mut Deadline::new(stream, accepted + REQUEST_READ),
        SOCKET_FRAME,
    )
    .and_then(|body| wire::parse::<Request>(&body));
    let Ok(request) = request else {
        let _ = wire::write_frame(
            &mut Deadline::new(stream, Instant::now() + REQUEST_READ),
            &Reply::deny(Reason::BadRequest),
            SOCKET_FRAME,
        );
        return;
    };
    let (reply, verdict) = mpsc::sync_channel(1);
    let event = Event::Request {
        conn,
        read_at: Instant::now(),
        request,
        reply,
    };
    if events.send(event).is_err() {
        return;
    }
    let mut gone = false;
    loop {
        match verdict.recv_timeout(POLL) {
            Ok(reply) => {
                let _ = wire::write_frame(
                    &mut Deadline::new(stream, Instant::now() + REQUEST_READ),
                    &reply,
                    SOCKET_FRAME,
                );
                return;
            }
            Err(RecvTimeoutError::Disconnected) => return,
            Err(RecvTimeoutError::Timeout) => {
                if !gone && peer_gone(stream) {
                    gone = true;
                    if events.send(Event::Closed(conn)).is_err() {
                        return;
                    }
                }
            }
        }
    }
}

/// Whether the check closed its end, or sent bytes after its one request,
/// which the protocol does not allow. Peeks without blocking.
fn peer_gone(stream: &UnixStream) -> bool {
    use std::os::fd::AsRawFd;

    use nix::errno::Errno;
    use nix::sys::socket::{MsgFlags, recv};

    let mut byte = [0_u8; 1];
    match recv(
        stream.as_raw_fd(),
        &mut byte,
        MsgFlags::MSG_PEEK | MsgFlags::MSG_DONTWAIT,
    ) {
        Err(Errno::EAGAIN | Errno::EINTR) => false,
        Ok(_) | Err(_) => true,
    }
}

/// The queue of frames to the desktop: at most 64 frames and 4 MiB.
#[derive(Default)]
struct Outbox {
    state: Mutex<Queue>,
    ready: Condvar,
}

#[derive(Default)]
struct Queue {
    frames: VecDeque<Vec<u8>>,
    /// Bytes queued or being written.
    bytes: usize,
    writing: bool,
}

impl Outbox {
    /// Queues `frame`; `false` when it does not fit.
    fn push(&self, frame: Vec<u8>) -> bool {
        let mut queue = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if queue.frames.len() + usize::from(queue.writing) >= QUEUE_FRAMES
            || queue.bytes + frame.len() > QUEUE_BYTES
        {
            return false;
        }
        queue.bytes += frame.len();
        queue.frames.push_back(frame);
        self.ready.notify_all();
        true
    }

    /// Queues the final `error` frame past the limits.
    fn force(&self, frame: Vec<u8>) {
        let mut queue = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        queue.bytes += frame.len();
        queue.frames.push_back(frame);
        self.ready.notify_all();
    }

    fn pop(&self) -> Option<Vec<u8>> {
        let mut queue = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if let Some(frame) = queue.frames.pop_front() {
                queue.writing = true;
                return Some(frame);
            }
            queue = self
                .ready
                .wait(queue)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    fn done(&self, length: usize) {
        let mut queue = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        queue.writing = false;
        queue.bytes -= length;
        self.ready.notify_all();
    }

    /// Waits until every frame is written or `deadline` passes.
    fn drain(&self, deadline: Instant) {
        let mut queue = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while !queue.frames.is_empty() || queue.writing {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            queue = self
                .ready
                .wait_timeout(queue, left)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdir::TestDir;

    #[test]
    fn bind_leaves_a_file_or_a_link_at_the_socket_path_alone() {
        let dir = TestDir::new();
        let socket = dir.path().join("g.sock");
        fs::write(&socket, b"keep").unwrap();
        assert!(bind(&socket).is_err());
        assert_eq!(fs::read(&socket).unwrap(), b"keep");
        fs::remove_file(&socket).unwrap();

        let target = dir.path().join("target");
        fs::write(&target, b"keep").unwrap();
        std::os::unix::fs::symlink(&target, &socket).unwrap();
        assert!(bind(&socket).is_err());
        assert!(fs::symlink_metadata(&socket).unwrap().is_symlink());
        assert_eq!(fs::read(&target).unwrap(), b"keep");
    }

    #[test]
    fn bind_replaces_a_leftover_socket_of_this_user() {
        let dir = TestDir::new();
        let socket = dir.path().join("g.sock");
        drop(bind(&socket).unwrap());
        assert!(sys::check_socket(&socket, sys::euid()).is_ok());
        drop(bind(&socket).unwrap());
    }

    fn lost(n: u8) -> Lost {
        Lost {
            agent: Key::new(&format!("{n:02x}").repeat(16)).unwrap(),
            reason: Reason::CheckFailed,
            command: "echo".to_owned(),
        }
    }

    #[test]
    fn a_stuck_lost_record_write_neither_blocks_the_sender_nor_shutdown() {
        let (_hold, stuck) = mpsc::channel::<()>();
        let stuck = Mutex::new(stuck);
        let started = Instant::now();
        let writer = lost_writer(started + Duration::from_millis(300), move |_| {
            // Blocks until the test ends: nothing is ever sent.
            let _ = stuck.lock().unwrap().recv();
        });
        for n in 0..3 {
            assert!(writer.jobs.try_send(lost(n)).is_ok());
        }
        assert!(started.elapsed() < Duration::from_millis(100));
        writer.finish();
        let waited = started.elapsed();
        assert!(waited >= Duration::from_millis(250), "{waited:?}");
        assert!(waited < Duration::from_secs(1), "{waited:?}");
    }

    #[test]
    fn finish_returns_as_soon_as_every_record_is_written() {
        let (written, seen) = mpsc::channel::<()>();
        let started = Instant::now();
        let writer = lost_writer(started + Duration::from_secs(5), move |_| {
            let _ = written.send(());
        });
        assert!(writer.jobs.try_send(lost(1)).is_ok());
        writer.finish();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(seen.try_iter().count(), 1);
    }

    /// A helper binary of the broker's, with the id it would have taken.
    fn watched(dir: &TestDir) -> (PathBuf, HelperId) {
        let exe = dir.path().join("helper");
        fs::write(&exe, b"binary").unwrap();
        let meta = fs::metadata(&exe).unwrap();
        let id = HelperId {
            inode: meta.ino().to_string(),
            mtime: stamp(&meta),
            sha256: "0".repeat(64),
        };
        (exe, id)
    }

    #[test]
    fn the_helper_watch_reports_each_comparison_of_an_unchanged_binary() {
        let dir = TestDir::new();
        let (exe, id) = watched(&dir);
        let (events, inbox) = mpsc::sync_channel::<Event>(4);
        let checks = spawn_helper_watch(exe, id, events);
        for _ in 0..3 {
            checks.send(()).unwrap();
            let event = inbox.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(matches!(event, Event::HelperChecked));
        }
        assert!(inbox.recv_timeout(Duration::from_millis(200)).is_err());
    }

    #[test]
    fn the_helper_watch_reports_a_binary_that_changed_or_went_away() {
        let dir = TestDir::new();
        let (exe, id) = watched(&dir);
        let file = fs::File::options().write(true).open(&exe).unwrap();
        file.set_modified(std::time::SystemTime::now() + Duration::from_secs(3600))
            .unwrap();
        let (events, inbox) = mpsc::sync_channel::<Event>(4);
        let checks = spawn_helper_watch(exe, id, events);
        checks.send(()).unwrap();
        let event = inbox.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(event, Event::HelperChanged));

        let other = TestDir::new();
        let (exe, id) = watched(&other);
        let (events, inbox) = mpsc::sync_channel::<Event>(4);
        let checks = spawn_helper_watch(exe.clone(), id, events);
        fs::remove_file(&exe).unwrap();
        checks.send(()).unwrap();
        let event = inbox.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(event, Event::HelperChanged));
    }

    #[test]
    fn after_a_lost_frame_an_allow_becomes_a_deny() {
        assert_eq!(after_loss(Reply::allow(), false), Reply::allow());
        assert_eq!(
            after_loss(Reply::allow(), true),
            Reply::deny(Reason::CheckFailed)
        );
        let deny = Reply::deny(Reason::DeniedByUser);
        assert_eq!(after_loss(deny.clone(), true), deny);
    }

    #[test]
    fn paths_name_the_lock_and_spool_from_the_socket() {
        let home = Path::new("/home/u");
        let paths = paths(
            Path::new("/run/user/1/tauminus/guard/0123456789abcdef-fedcba9876543210.sock"),
            Some(home),
        )
        .unwrap();
        assert_eq!(
            paths.lock,
            Path::new("/run/user/1/tauminus/guard/0123456789abcdef-fedcba9876543210.lock")
        );
        assert_eq!(
            paths.spool.unwrap(),
            Path::new(
                "/home/u/.local/state/tauminus/guard-spool/0123456789abcdef-fedcba9876543210.jsonl"
            )
        );
    }

    #[test]
    fn paths_refuse_relative_long_and_odd_names() {
        let home = Some(Path::new("/h"));
        assert_eq!(paths(Path::new("g/a.sock"), home), Err("folder-unsafe"));
        assert_eq!(paths(Path::new("/g/A.sock"), home), Err("folder-unsafe"));
        assert_eq!(paths(Path::new("/g/../a.sock"), home).map(|_| ()), Ok(()));
        assert_eq!(paths(Path::new("/g/a.socket"), home), Err("folder-unsafe"));
        assert_eq!(paths(Path::new("/g/.sock"), home), Err("folder-unsafe"));
        let long = format!("/{}/a.sock", "x".repeat(MAX_SOCKET_PATH));
        assert_eq!(paths(Path::new(&long), home), Err("socket-path-too-long"));
        let exact = format!("/{}/a.sock", "x".repeat(MAX_SOCKET_PATH - 8));
        assert_eq!(exact.len(), MAX_SOCKET_PATH);
        assert!(paths(Path::new(&exact), home).is_ok());
    }

    #[test]
    fn outbox_holds_64_frames_and_4_mib() {
        let outbox = Outbox::default();
        for _ in 0..QUEUE_FRAMES {
            assert!(outbox.push(vec![0; 4]));
        }
        assert!(!outbox.push(vec![0; 4]));
        let outbox = Outbox::default();
        assert!(outbox.push(vec![0; QUEUE_BYTES - 1]));
        assert!(!outbox.push(vec![0; 2]));
        assert!(outbox.push(vec![0; 1]));
    }
}

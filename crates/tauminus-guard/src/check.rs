// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! `tauminus-guard check`: what an agent's pre-tool hook runs, once per tool
//! call (ADR 0045, "The check"). It sends one request to the broker and
//! allows only on a verdict that says so. Every other path denies: no
//! socket, a socket or folder of another user, a broker of another user, a
//! deadline, a reply that does not parse.
//!
//! The command never reaches a shell, an argument list, a log or the
//! spool: it travels as a JSON string to the broker and nowhere else. The
//! spool keeps its SHA-256.

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::reason::Reason;
use crate::spool::Spool;
use crate::sys::{self, Unsafe};
use crate::wire::{
    self, Choice, Key, MAX_COMMAND, MAX_CWD, Num, PROTOCOL, Reply, Request, SOCKET_FRAME, Text,
};

/// Most bytes of hook input read from stdin.
pub(crate) const MAX_INPUT: usize = 1 << 20;
/// From the hook input read to the request written.
pub(crate) const CONNECT: Duration = Duration::from_secs(2);
/// From start to the verdict read.
pub(crate) const TOTAL: Duration = Duration::from_secs(310);
/// From the deny decision to the spool record written.
pub(crate) const SPOOL_WRITE: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Args {
    pub(crate) socket: PathBuf,
    pub(crate) spool: PathBuf,
    pub(crate) probe: bool,
}

/// What the check read from its environment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Env {
    /// `TAUMINUS_AGENT`, `None` when unset or not UTF-8.
    pub(crate) agent: Option<String>,
    pub(crate) session: Session,
}

/// `TAUMINUS_SESSION`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) enum Session {
    #[default]
    Unset,
    Set(String),
    /// Set to bytes that are not UTF-8.
    NotText,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    Allow,
    Deny(Reason),
}

/// The fields a `PreToolUse` input carries for a shell tool. Other fields
/// are ignored; a repeated one is an error.
#[derive(Deserialize)]
struct HookInput {
    cwd: String,
    tool_input: ToolInput,
}

#[derive(Deserialize)]
struct ToolInput {
    command: String,
}

/// Runs the check. A deny the broker never recorded goes to the spool.
pub(crate) fn run(args: &Args, stdin: impl Read + Send + 'static, env: &Env) -> Outcome {
    run_with(args, stdin, env, lookup, |spool, record| {
        // A failed write loses the record; the denial stands either way.
        let _ = spool.append(
            record.agent.as_ref(),
            record.reason,
            record.command.as_deref(),
            record.deadline,
        );
    })
}

/// A denial for the spool.
pub(crate) struct Record {
    pub(crate) agent: Option<Key>,
    pub(crate) reason: Reason,
    pub(crate) command: Option<String>,
    /// When the write gives up its lock wait, and the check stops waiting
    /// for it.
    pub(crate) deadline: Instant,
}

/// How the check finds the socket: the folder and the socket in it. A test
/// passes a slow one.
type Lookup = fn(&Path, u32) -> Result<(), Reason>;

/// [`run`] with the socket lookup and the spool write passed in, so a test
/// can stall them. The write runs in a thread and the check waits for it
/// until `SPOOL_WRITE` after the deny decision: a hung home folder can stall
/// `fsync` or a rename for as long as it likes, and the denial must still be
/// printed in time. A denial made before the verdict was awaited also stops
/// waiting at the one `CONNECT` deadline that started when the input was
/// read, so a slow lookup leaves the spool only what is left of the 2 s. A
/// write left behind dies with the process.
fn run_with(
    args: &Args,
    stdin: impl Read + Send + 'static,
    env: &Env,
    find: Lookup,
    write: impl FnOnce(Spool, Record) + Send + 'static,
) -> Outcome {
    let start = Instant::now();
    let agent = env.agent.as_deref().and_then(Key::new);
    let mut budget = None;
    let (outcome, command) = decide(args, stdin, env, start, &mut budget, find);
    if let Outcome::Deny(reason) = outcome
        && !args.probe
        && spooled(reason)
        && let Some(spool) = Spool::new(&args.spool)
    {
        let deadline = budget.map_or_else(
            || Instant::now() + SPOOL_WRITE,
            |budget| (Instant::now() + SPOOL_WRITE).min(budget),
        );
        let (finished, done) = mpsc::sync_channel::<()>(1);
        let record = Record {
            agent,
            reason,
            command,
            deadline,
        };
        thread::spawn(move || {
            write(spool, record);
            let _ = finished.send(());
        });
        let _ = done.recv_timeout(deadline.saturating_duration_since(Instant::now()));
    }
    outcome
}

/// Denials no `call` record holds: every one the check makes, and the two a
/// broker gives before it knows the call.
fn spooled(reason: Reason) -> bool {
    !reason.broker_sends() || matches!(reason, Reason::BrokerFull | Reason::BadRequest)
}

/// Decides the outcome. `budget` is set to the end of the `CONNECT` window
/// once the input is read, and cleared again when the outcome comes from a
/// verdict wait, which has its own `TOTAL`.
fn decide(
    args: &Args,
    stdin: impl Read + Send + 'static,
    env: &Env,
    start: Instant,
    budget: &mut Option<Instant>,
    find: Lookup,
) -> (Outcome, Option<String>) {
    let total = start + TOTAL;
    let Some(input) = read_input(stdin, total) else {
        return (Outcome::Deny(Reason::BadInput), None);
    };
    let connect = Instant::now() + CONNECT;
    *budget = Some(connect);
    let call = if args.probe {
        None
    } else {
        match serde_json::from_slice::<HookInput>(&input) {
            Ok(hook) => Some((hook.cwd, hook.tool_input.command)),
            Err(_) => return (Outcome::Deny(Reason::BadInput), None),
        }
    };
    let command = call.as_ref().map(|(_, command)| command.clone());
    let deny = |reason| (Outcome::Deny(reason), command.clone());
    let fields = match call {
        Some((cwd, command)) => {
            if command.len() > MAX_COMMAND || cwd.len() > MAX_CWD {
                return deny(Reason::TooLong);
            }
            match (Text::new(cwd), Text::new(command)) {
                (Some(cwd), Some(command)) => Some((cwd, command)),
                _ => return deny(Reason::TooLong),
            }
        }
        None => None,
    };
    let Some(agent) = env.agent.as_deref().and_then(Key::new) else {
        return deny(Reason::NoAgent);
    };
    let session = match &env.session {
        Session::Unset => None,
        Session::Set(text) => match Key::new(text) {
            Some(key) => Some(key),
            None => return deny(Reason::BadSession),
        },
        Session::NotText => return deny(Reason::BadSession),
    };
    let request = match fields {
        Some((cwd, command)) => Request::Check {
            protocol: Num(PROTOCOL),
            agent,
            session,
            cwd,
            command,
        },
        None => Request::Probe {
            protocol: Num(PROTOCOL),
            agent,
            session,
        },
    };
    let outcome = match ask(&args.socket, &request, connect, total, find) {
        Ok(outcome) => outcome,
        Err(reason) => Outcome::Deny(reason),
    };
    // A denial that came after the verdict wait is not bound by the window.
    if !matches!(outcome, Outcome::Deny(reason) if reason != Reason::NoVerdict) {
        *budget = None;
    }
    (outcome, command)
}

/// Reads stdin in a thread, so a CLI that never closes it costs at most the
/// check's total deadline. `None` past `MAX_INPUT`, on a read error or at
/// the deadline.
fn read_input(stdin: impl Read + Send + 'static, deadline: Instant) -> Option<Vec<u8>> {
    let (send, receive) = mpsc::sync_channel(1);
    thread::spawn(move || {
        let mut input = Vec::new();
        let result = stdin
            .take(MAX_INPUT as u64 + 1)
            .read_to_end(&mut input)
            .ok()
            .filter(|_| input.len() <= MAX_INPUT)
            .map(|_| input);
        let _ = send.send(result);
    });
    receive
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .ok()
        .flatten()
}

/// The folder and socket rules of the check, on `uid`'s behalf.
fn lookup(socket: &Path, uid: u32) -> Result<(), Reason> {
    let folder = socket
        .parent()
        .filter(|_| socket.is_absolute())
        .ok_or(Reason::FolderUnsafe)?;
    // No folder means no broker ever ran here for this user.
    sys::check_folder(folder, uid).map_err(|error| match error {
        Unsafe::Missing => Reason::NoBroker,
        Unsafe::WrongType | Unsafe::WrongOwner | Unsafe::WrongMode => Reason::FolderUnsafe,
    })?;
    sys::check_socket(socket, uid).map_err(|error| match error {
        Unsafe::Missing => Reason::NoBroker,
        Unsafe::WrongType | Unsafe::WrongOwner | Unsafe::WrongMode => Reason::WrongSocketOwner,
    })
}

/// Sends `request` and reads the verdict. The lookup, the connect and the
/// write share the `connect` deadline; the verdict read ends at `total`.
fn ask(
    socket: &Path,
    request: &Request,
    connect: Instant,
    total: Instant,
    find: Lookup,
) -> Result<Outcome, Reason> {
    let uid = sys::euid();
    let stream = connect_by(socket, uid, connect, find)?;
    // Who listens, as opposed to who owns the path: nothing is written to a
    // peer of another user.
    match sys::peer_uid(&stream) {
        Ok(peer) if peer == uid => {}
        _ => return Err(Reason::WrongBroker),
    }
    let frame = wire::encode(request, SOCKET_FRAME).ok_or(Reason::TooLong)?;
    let written = Deadline::new(&stream, connect).write_all(&frame);
    if let Err(error) = written
        && matches!(
            error.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
        )
    {
        return Err(Reason::ConnectTimeout);
    }
    // A broker that refuses a call unread (`broker-full`) closes before the
    // write ends; its verdict is still in this end's buffer.
    let body = wire::read_frame(&mut Deadline::new(&stream, total), SOCKET_FRAME)
        .map_err(|_| Reason::NoVerdict)?;
    match wire::parse::<Reply>(&body).map_err(|_| Reason::NoVerdict)? {
        Reply::Verdict {
            decision: Choice::Allow,
            reason,
        } if reason.as_str().is_empty() => Ok(Outcome::Allow),
        Reply::Verdict {
            decision: Choice::Deny,
            reason,
        } => match Reason::from_id(reason.as_str()) {
            Some(reason) if reason.broker_sends() => Ok(Outcome::Deny(reason)),
            _ => Err(Reason::NoVerdict),
        },
        Reply::Verdict { .. } => Err(Reason::NoVerdict),
    }
}

/// Looks the socket up and connects in a thread. A blocking `connect` to a
/// full backlog has no timeout of its own, and a lookup on a slow folder has
/// none either, so one deadline covers both.
fn connect_by(
    socket: &Path,
    uid: u32,
    deadline: Instant,
    find: Lookup,
) -> Result<UnixStream, Reason> {
    let (send, receive) = mpsc::sync_channel(1);
    let path = socket.to_path_buf();
    thread::spawn(move || {
        let found = find(&path, uid).and_then(|()| {
            UnixStream::connect(&path).map_err(|error| {
                if error.kind() == io::ErrorKind::NotFound {
                    Reason::NoBroker
                } else {
                    Reason::BrokerGone
                }
            })
        });
        let _ = send.send(found);
    });
    receive
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .unwrap_or(Err(Reason::ConnectTimeout))
}

/// Reads and writes on a stream that give up at one deadline for the whole
/// transfer, not per call, so a peer that trickles bytes cannot stretch it.
pub(crate) struct Deadline<'a> {
    stream: &'a UnixStream,
    deadline: Instant,
}

impl<'a> Deadline<'a> {
    pub(crate) fn new(stream: &'a UnixStream, deadline: Instant) -> Self {
        Self { stream, deadline }
    }

    fn remaining(&self) -> io::Result<Duration> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            Err(io::Error::from(io::ErrorKind::TimedOut))
        } else {
            Ok(left)
        }
    }
}

impl Read for Deadline<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.stream.set_read_timeout(Some(self.remaining()?))?;
        (&mut &*self.stream).read(buffer)
    }
}

impl Write for Deadline<'_> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.stream.set_write_timeout(Some(self.remaining()?))?;
        (&mut &*self.stream).write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests;

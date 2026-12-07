// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Ports between the use cases and the outside world.
//!
//! A terminal stream is two bounded channels plus a terminator, not an async
//! trait object. Writing to a PTY or an SSH channel can block, so each adapter
//! owns its I/O on its own thread or task, and the use case talks to it by
//! message. Bounded channels carry backpressure in both directions.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use tauminus_domain::agent_status::Evidence;
use tauminus_domain::{
    BindAddress, Destination, Forward, HostRef, LocalShell, ProcessName, SessionOptions, SshTarget,
    TerminalSize,
};
use thiserror::Error;
use tokio::sync::{mpsc, watch};
use zeroize::Zeroizing;

use crate::preview::PreviewStarter;

pub use crate::vault::Credentials;

/// Messages from the use case to a terminal stream, applied in order.
#[derive(Clone, PartialEq, Eq)]
pub enum TerminalInput {
    /// Text the user typed or pasted. A stream whose shell speaks another
    /// character set converts it; the rest send it as UTF-8.
    Text(String),
    /// Bytes as they are, such as legacy mouse reports.
    Data(Vec<u8>),
    /// A password from the vault, typed as text is; wiped once sent.
    Secret(Secret),
    /// Already encoded sensitive bytes, including any transport framing.
    SecretBytes(Zeroizing<Vec<u8>>),
    /// One line of tmux's control protocol, wiped once sent. A conditional
    /// one is handed off whole or not at all: tmux acts on a line only once
    /// its end arrives, so a prefix sent on one decision would run on a
    /// later prompt.
    ControlLine(Secret),
    Resize(TerminalSize),
    /// Kept through every adapter queue until the transport starts this write.
    Pending(Box<TerminalInput>, InputDelivery),
}

/// Shows a secret as `Secret(..)`, so no log or panic prints it.
impl fmt::Debug for TerminalInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text(text) => f.debug_tuple("Text").field(text).finish(),
            Self::Data(bytes) => f.debug_tuple("Data").field(bytes).finish(),
            Self::Secret(_) | Self::SecretBytes(_) => f.write_str("Secret(..)"),
            Self::ControlLine(_) => f.write_str("ControlLine(..)"),
            Self::Resize(size) => f.debug_tuple("Resize").field(size).finish(),
            Self::Pending(_, _) => f.write_str("Pending(..)"),
        }
    }
}

/// Counts a managed write until its last byte leaves the native writer. A
/// conditional write additionally makes a single prompt decision at handoff,
/// and reports whether its first write reached the transport. It never
/// waits for the transport: either the first write is taken at once, or the
/// write is refused as busy and the caller, which knows its target, decides
/// again before it retries.
#[derive(Clone)]
pub struct InputDelivery(Arc<DeliveryState>, Option<usize>);

/// The check runs once under the agent record lock. The first write
/// returns Pending when busy, or Ready with whether it sent anything.
/// The check answers refusals and returns true for an admitted delivery.
pub(crate) type BeginWrite =
    Box<dyn FnOnce(&mut dyn FnMut() -> std::task::Poll<bool>) -> bool + Send>;

/// Receives whether the first write of an allowed delivery reached the
/// transport. Called at most once; a delivery dropped undecided reports false.
pub(crate) type ReportWrite = Box<dyn FnOnce(bool) + Send>;

pub(crate) struct WriteDecision {
    check: std::sync::Mutex<Option<BeginWrite>>,
    report: std::sync::Mutex<Option<ReportWrite>>,
    allowed: std::sync::OnceLock<bool>,
}

impl WriteDecision {
    pub(crate) fn refused(&self) -> bool {
        self.allowed.get() == Some(&false)
    }

    fn report(&self, sent: bool) {
        // The gate already reported the reason for a refused handoff.
        if self.refused() {
            return;
        }
        let report = self
            .report
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(report) = report {
            report(sent);
        }
    }
}

impl Drop for WriteDecision {
    fn drop(&mut self) {
        // Never handed off: nothing reached the transport.
        self.report(false);
    }
}

struct DeliveryState {
    pending: Arc<std::sync::atomic::AtomicUsize>,
    /// An interrupt: also skipped behind a reply a shared writer awaits.
    nonblocking: bool,
    decision: Option<Arc<WriteDecision>>,
}

impl Drop for DeliveryState {
    fn drop(&mut self) {
        self.pending
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
        // A writer that started the write and saw no failure.
        if let Some(decision) = &self.decision
            && decision.allowed.get() == Some(&true)
        {
            decision.report(true);
        }
    }
}

impl fmt::Debug for InputDelivery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InputDelivery")
            .field("conditional", &self.is_conditional())
            .field("nonblocking", &self.0.nonblocking)
            .finish_non_exhaustive()
    }
}

impl PartialEq for InputDelivery {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for InputDelivery {}

impl InputDelivery {
    pub(crate) fn reserve(
        pending: &Arc<std::sync::atomic::AtomicUsize>,
        nonblocking: bool,
        check: Option<(BeginWrite, ReportWrite)>,
    ) -> Option<Self> {
        use std::sync::atomic::Ordering;
        // A conditional write never queues behind another write of its
        // session: it is refused as busy instead.
        if check.is_some() {
            pending
                .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
                .ok()?;
        } else {
            pending.fetch_add(1, Ordering::AcqRel);
        }
        Some(Self(
            Arc::new(DeliveryState {
                pending: Arc::clone(pending),
                nonblocking,
                decision: check.map(|(check, report)| {
                    Arc::new(WriteDecision {
                        check: std::sync::Mutex::new(Some(check)),
                        report: std::sync::Mutex::new(Some(report)),
                        allowed: std::sync::OnceLock::new(),
                    })
                }),
            }),
            None,
        ))
    }

    /// A framed viewer admits the first complete protocol frame in its prompt decision.
    /// A header alone cannot deliver input to the remote terminal.
    #[must_use]
    pub fn with_first_frame(mut self, len: usize) -> Self {
        self.1 = Some(len);
        self
    }

    /// Size of the first complete frame required at handoff, if the input is framed.
    pub fn first_frame(&self) -> Option<usize> {
        self.1
    }

    /// Whether the first transport handoff needs a fresh prompt decision.
    pub fn is_conditional(&self) -> bool {
        self.0.decision.is_some()
    }

    /// An interrupt: a writer shared by several targets skips it behind any
    /// line still waiting for its answer.
    pub fn is_nonblocking(&self) -> bool {
        self.0.nonblocking && self.is_conditional()
    }

    pub(crate) fn decision(&self) -> Option<Arc<WriteDecision>> {
        self.0.decision.clone()
    }

    /// Try the real writer once. A pending first write is a busy refusal.
    /// After the first handoff, all chunks share its decision. `sent` says
    /// whether a ready first write delivered anything: an error or a
    /// zero-byte write is reported as a failed target.
    ///
    /// # Panics
    /// If the check calls `start` twice. The check is taken when the
    /// decision is set, under the same lock, so it is there while undecided.
    pub fn poll_start<T>(
        &self,
        write: impl FnOnce() -> std::task::Poll<T>,
        sent: impl FnOnce(&T) -> bool,
    ) -> std::task::Poll<Option<T>> {
        use std::task::Poll;
        let Some(decision) = &self.0.decision else {
            return write().map(Some);
        };
        let mut check = decision
            .check
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(allowed) = decision.allowed.get() {
            return if *allowed {
                write().map(Some)
            } else {
                Poll::Ready(None)
            };
        }
        let mut attempt = Some((write, sent));
        let mut result = Poll::Pending;
        let allowed = check.take().expect("pending write check")(&mut || {
            let (write, sent) = attempt.take().expect("one writer poll");
            write().map(|first| {
                let delivered = sent(&first);
                result = Poll::Ready(Some(first));
                delivered
            })
        });
        let _ = decision.allowed.set(allowed);
        drop(check);
        if !allowed {
            // Preserve a ready error or zero-byte result for the adapter.
            // A refused delivery cannot start another chunk.
            return if result.is_ready() {
                result
            } else {
                Poll::Ready(None)
            };
        }
        decision.report(true);
        result
    }

    /// A blocking writer has reached its first write call. The outcome is
    /// reported when the delivery is dropped, unless [`Self::failed`] said
    /// otherwise first.
    ///
    /// # Panics
    /// Never: the check is taken only when the decision is set, under the
    /// same lock, so it is there while undecided.
    pub fn begin(&self) -> bool {
        self.begin_if(true)
    }

    /// As [`Self::begin`], for a writer that knows before it writes whether
    /// its transport takes the first write now. `ready` false is a busy
    /// refusal for a conditional write. Returns whether to write.
    ///
    /// # Panics
    /// Never, as for [`Self::begin`].
    pub fn begin_if(&self, ready: bool) -> bool {
        let Some(decision) = &self.0.decision else {
            return true;
        };
        if let Some(allowed) = decision.allowed.get() {
            return *allowed;
        }
        let mut check = decision
            .check
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(allowed) = decision.allowed.get() {
            return *allowed;
        }
        let allowed = check.take().expect("pending write check")(&mut || {
            if ready {
                std::task::Poll::Ready(true)
            } else {
                std::task::Poll::Pending
            }
        });
        let _ = decision.allowed.set(allowed);
        allowed
    }

    /// The first write of this delivery failed: the target is reported as
    /// not sent.
    pub fn failed(&self) {
        if let Some(decision) = &self.0.decision {
            decision.report(false);
        }
    }

    /// Refuse a write that would have to wait for a queue or a transport.
    /// Checks the prompt first, so the reason is the current one.
    pub fn skip_busy(&self) {
        debug_assert!(self.is_conditional());
        let _ = self.poll_start(|| std::task::Poll::<()>::Pending, |()| false);
    }
}

/// What a test delivery's check and report saw, for adapter tests.
#[cfg(feature = "testing")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestOutcome {
    /// The first write reached the transport.
    Sent,
    /// The first write failed or wrote nothing.
    Failed,
    /// The check refused at handoff.
    Refused,
    /// The transport could not take the first write at once.
    Busy,
}

#[cfg(feature = "testing")]
impl InputDelivery {
    /// A conditional delivery whose prompt check is `allow`, as the agent gate
    /// builds one, for adapter tests.
    ///
    /// # Panics
    /// Never: the counter is new, so the reservation succeeds.
    pub fn for_test(
        nonblocking: bool,
        allow: impl Fn() -> bool + Send + 'static,
    ) -> (Self, std::sync::mpsc::Receiver<TestOutcome>) {
        let (tell, outcome) = std::sync::mpsc::channel();
        let refused = tell.clone();
        let check: BeginWrite = Box::new(move |start| {
            if !allow() {
                let _ = refused.send(TestOutcome::Refused);
                return false;
            }
            let outcome = match start() {
                std::task::Poll::Ready(true) => return true,
                std::task::Poll::Ready(false) => TestOutcome::Failed,
                std::task::Poll::Pending => TestOutcome::Busy,
            };
            let _ = refused.send(outcome);
            false
        });
        let report: ReportWrite = Box::new(move |sent| {
            let _ = tell.send(if sent {
                TestOutcome::Sent
            } else {
                TestOutcome::Failed
            });
        });
        let pending = Arc::default();
        let delivery = Self::reserve(&pending, nonblocking, Some((check, report)))
            .expect("a fresh counter is idle");
        (delivery, outcome)
    }
}

impl TerminalInput {
    /// Forward through another queue without making the writer's decision.
    pub fn split_delivery(self) -> (Self, Option<InputDelivery>) {
        match self {
            Self::Pending(input, delivery) => (*input, Some(delivery)),
            input => (input, None),
        }
    }

    pub(crate) fn with_delivery(self, delivery: Option<InputDelivery>) -> Self {
        match delivery {
            Some(delivery) => Self::Pending(Box::new(self), delivery),
            None => self,
        }
    }

    /// Keep the returned lease until the native write completes, and call
    /// [`InputDelivery::failed`] on it if that write fails.
    pub fn at_writer(self) -> Option<(Self, Option<InputDelivery>)> {
        let (input, delivery) = self.split_delivery();
        if delivery.as_ref().is_some_and(|d| !d.begin()) {
            return None;
        }
        Some((input, delivery))
    }
}

/// Messages from a terminal stream to the use case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalEvent {
    Output(Vec<u8>),
    /// The screen the session starts from is complete in the output before
    /// this; what follows is new output. A stream that draws a screen when it
    /// attaches (a tmux pane) sends it once, right after that screen, so the
    /// view can tell its first screen from what a program prints next.
    Drawn,
    /// The remote side reported that the program ended. `code` is `None` when the platform
    /// reports no exit status, for example after a signal. A stream that carries a remote
    /// exit report (an SSH channel) sends this only for a report the server made.
    Exited {
        code: Option<u32>,
    },
    /// The stream ended with no exit report from the remote side: this side closed the
    /// channel, or the server closed it without an exit status or signal. The program may
    /// still be running there, so this never confirms that anything stopped.
    Closed,
    /// The connection was lost before the remote side ended: the shell
    /// may still be running there, and a new connection can reach it.
    Lost,
}

/// Ends a terminal stream from outside its input queue.
///
/// Termination cannot wait behind queued input: when the remote process stops
/// reading, the writer blocks and the queue stops moving. Implementations act
/// on the process or channel directly, and both methods must be idempotent and
/// safe to call after the stream has ended.
pub trait Terminator: Send + Sync + 'static {
    /// Asks the remote side to end, as closing a terminal window does.
    fn terminate(&self);

    /// Ends the remote side forcibly, for when `terminate` was ignored.
    fn kill(&self) {
        self.terminate();
    }
}

/// One interactive byte stream: a local shell on a PTY, or a shell channel on
/// an SSH connection.
pub struct TerminalStream {
    pub input: mpsc::Sender<TerminalInput>,
    pub events: mpsc::Receiver<TerminalEvent>,
    pub terminator: Box<dyn Terminator>,
}

impl fmt::Debug for TerminalStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TerminalStream")
            .field("input", &self.input)
            .field("events", &self.events)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Error)]
pub enum LaunchError {
    #[error("could not open shell folder {}: {source}", path.display())]
    FolderUnavailable {
        path: std::path::PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to start {program}: {source}")]
    Spawn {
        program: String,
        #[source]
        source: std::io::Error,
    },
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// Starts local shells.
pub trait PtyLauncher: Send + Sync + 'static {
    fn launch(&self, shell: &LocalShell, size: TerminalSize)
    -> Result<TerminalStream, LaunchError>;
}

/// A shell This computer offers a new terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundShell {
    /// Where it is, absolute.
    pub path: String,
    /// The name a user knows it by, such as `zsh` or `pwsh`.
    pub name: String,
    /// The shell a terminal starts when none is picked.
    pub default: bool,
    /// What it is started with, to start as the default shell does (a
    /// login shell on Unix).
    pub args: Vec<String>,
}

/// Finds the shells This computer has. Nothing is run to find them.
pub trait ShellFinder: Send + Sync + 'static {
    /// The default shell first, then the others, each once.
    fn shells(&self) -> Vec<FoundShell>;
}

/// The view closed its end of the output stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("output sink closed")]
pub struct SinkClosed;

/// Where a session's output goes, usually an IPC channel to the terminal view.
pub trait OutputSink: Send + Sync + 'static {
    fn send_output(&self, batch: Vec<u8>) -> Result<(), SinkClosed>;
    fn send_exit(&self, code: Option<u32>);
    /// The connection was lost; the view may connect again.
    fn send_lost(&self) {
        self.send_exit(None);
    }
    /// The session's first screen is complete in the output sent before
    /// this. A view that does not tell screens apart ignores it.
    fn send_drawn(&self) {}
}

/// A future the adapter returns from an object-safe trait. SSH connects and
/// prompts happen once per session, so the box costs nothing that matters.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A string that is wiped from memory when dropped: passwords, passphrases,
/// one-time codes.
pub type Secret = Zeroizing<String>;

/// One field of a keyboard-interactive challenge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChallengeField {
    pub text: String,
    /// False for secrets such as passwords and one-time codes.
    pub echo: bool,
}

/// Something only the user can decide or supply during a connect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Prompt {
    /// Nothing about the server's key is on record. `certificate_expected`
    /// warns that a `@cert-authority` covers the host but it presented no
    /// certificate that checks out, as an interceptor would.
    UnknownHostKey {
        host: String,
        port: u16,
        algorithm: String,
        fingerprint: String,
        certificate_expected: bool,
    },
    Password {
        endpoint: String,
    },
    Passphrase {
        key_path: String,
    },
    /// The PIN of the FIDO2 security key the key file names.
    SecurityKeyPin {
        key_path: String,
    },
    /// Touch the FIDO2 security key: the key, not the user, ends this one,
    /// so it is withdrawn once the key answers; the user can only cancel.
    SecurityKeyTouch {
        key_path: String,
    },
    KeyboardInteractive {
        endpoint: String,
        name: String,
        instructions: String,
        fields: Vec<ChallengeField>,
    },
}

#[derive(Debug)]
pub enum Answer {
    /// Trust the host key; `remember` records it in Tauminus's `known_hosts`.
    TrustHostKey {
        remember: bool,
    },
    Secret(Secret),
    Responses(Vec<Secret>),
    /// The user declined, closed the dialog, or did not answer in time.
    Cancel,
}

/// Asks the user. Implementations must answer `Cancel` rather than wait
/// forever. Dropping the future withdraws the question: the user no
/// longer sees it.
pub trait Prompter: Send + Sync + 'static {
    fn ask(&self, prompt: Prompt) -> BoxFuture<'_, Answer>;

    /// Whether an operation that requires a user action, such as a
    /// security-key touch, can start alongside its prompt.
    fn allows_interaction(&self) -> bool {
        true
    }
}

/// The methods an `AuthFailed` tried, or that none could be.
fn tried_text(tried: &[String]) -> String {
    if tried.is_empty() {
        "with nothing to offer: no key, agent key or password the server takes".to_owned()
    } else {
        format!("after trying {}", tried.join(", "))
    }
}

/// Why an SSH session could not start. Each variant says enough for the UI
/// to explain the cause and suggest a fix.
#[derive(Debug, Error)]
pub enum ConnectError {
    #[error("could not resolve {host}")]
    Resolve { host: String },
    #[error("{host}:{port} refused the connection")]
    Refused { host: String, port: u16 },
    #[error("{host}:{port} did not answer within {seconds} s")]
    Timeout {
        host: String,
        port: u16,
        seconds: u64,
    },
    #[error("proxy failed: {0}")]
    Proxy(String),
    #[error("the saved host is disabled")]
    HostDisabled,
    #[error("the saved login changed during sign-in")]
    LoginChanged,
    #[error(
        "the host key for {host}:{port} has changed: the server presented {fingerprint}, \
         which does not match {recorded}; this can mean someone is intercepting the connection"
    )]
    HostKeyChanged {
        host: String,
        port: u16,
        /// The presented key's SHA256 fingerprint.
        fingerprint: String,
        /// The saved line it does not match, as `file:line`.
        recorded: String,
        /// What the user compares before deciding.
        detail: Box<ChangedKey>,
    },
    #[error("the host key for {host}:{port} is revoked ({recorded})")]
    HostKeyRevoked {
        host: String,
        port: u16,
        recorded: String,
    },
    #[error("the host key for {host}:{port} was not trusted")]
    HostKeyRejected { host: String, port: u16 },
    #[error("authentication to {endpoint} failed {}", tried_text(tried))]
    AuthFailed {
        endpoint: String,
        tried: Vec<String>,
    },
    #[error("cancelled")]
    Cancelled,
    #[error("The saved working directory {0}.")]
    FolderUnavailable(&'static str),
    #[error("SSH protocol error: {0}")]
    Protocol(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// A password manager held a secret this sign-in needed, and did
    /// not give it.
    #[error(transparent)]
    Secret(#[from] crate::vault::SecretError),
}

/// How a script run with [`SshConnector::run_script`] ended.
#[derive(Clone, PartialEq, Eq)]
pub struct ScriptOutcome {
    /// `None` when the server sent no exit status.
    pub status: Option<u32>,
    /// Standard output and error, at most 64 KiB.
    pub output: String,
    /// The address the host was reached at, when straight over TCP.
    pub peer: Option<std::net::IpAddr>,
}

impl fmt::Debug for ScriptOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The output may hold a secret, as Mosh's session key.
        f.debug_struct("ScriptOutcome")
            .field("status", &self.status)
            .field("output_bytes", &self.output.len())
            .field("peer", &self.peer)
            .finish()
    }
}

/// How a running forward is doing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ForwardStatus {
    /// Connections it carries now.
    pub open: usize,
    /// Connections it has carried since it started.
    pub total: u64,
    /// Of those, how many were reset because their client fell too far
    /// behind or stopped reading.
    pub resets: u64,
    /// Why it stopped on its own, such as the connection dropping. `None`
    /// while it runs.
    pub ended: Option<String>,
}

/// One attempt to reach the service behind a local rule, over the rule's
/// own connection: it opens a channel to the destination and closes it,
/// sending no byte. The use case bounds it with a time limit.
#[derive(Clone)]
pub struct ServiceProbe(Arc<dyn Fn() -> BoxFuture<'static, Result<(), String>> + Send + Sync>);

impl ServiceProbe {
    pub fn new(
        probe: impl Fn() -> BoxFuture<'static, Result<(), String>> + Send + Sync + 'static,
    ) -> Self {
        Self(Arc::new(probe))
    }

    /// Runs one attempt. `Err` carries why the service did not answer.
    pub fn run(&self) -> BoxFuture<'static, Result<(), String>> {
        (self.0)()
    }
}

impl fmt::Debug for ServiceProbe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ServiceProbe")
    }
}

/// A running forward. Dropping it stops the listener and closes every
/// connection it carries.
#[derive(Debug)]
pub struct ForwardHandle {
    port: u16,
    status: watch::Receiver<ForwardStatus>,
    stop: watch::Sender<()>,
    finished: watch::Receiver<()>,
    probe: Option<ServiceProbe>,
    preview: Option<PreviewStarter>,
}

impl ForwardHandle {
    /// `stop` is dropped with the handle, which the adapter's tasks watch.
    /// The senders of `finished` live in the tasks that hold the listener
    /// (or, for a remote rule, until the server cancelled it), so it closes
    /// once the port is free again.
    pub fn new(
        port: u16,
        status: watch::Receiver<ForwardStatus>,
        stop: watch::Sender<()>,
        finished: watch::Receiver<()>,
    ) -> Self {
        Self {
            port,
            status,
            stop,
            finished,
            probe: None,
            preview: None,
        }
    }

    /// Adds the way to ask whether the rule's destination answers, for a
    /// local rule. Other kinds have none from the connection: a remote
    /// rule is probed from this machine, a dynamic one has no destination.
    #[must_use]
    pub fn with_probe(mut self, probe: ServiceProbe) -> Self {
        self.probe = Some(probe);
        self
    }

    pub fn probe(&self) -> Option<ServiceProbe> {
        self.probe.clone()
    }

    /// Adds the way to open a preview listener for the rule's destination
    /// over its connection, for a local rule (ADR 0046).
    #[must_use]
    pub fn with_preview(mut self, preview: PreviewStarter) -> Self {
        self.preview = Some(preview);
        self
    }

    pub fn preview(&self) -> Option<PreviewStarter> {
        self.preview.clone()
    }

    /// Stops the forward and waits, at most `limit`, until its port is
    /// free, so the same rule can listen there again at once.
    pub async fn stop(self, limit: std::time::Duration) {
        let Self {
            stop, mut finished, ..
        } = self;
        drop(stop);
        let _ =
            tokio::time::timeout(limit, async { while finished.changed().await.is_ok() {} }).await;
    }

    /// The port listening: the rule's, or the one the OS or the server
    /// picked when the rule asked for 0.
    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn status(&self) -> ForwardStatus {
        self.status.borrow().clone()
    }

    /// A receiver that sees every change, for the view.
    pub fn watch(&self) -> watch::Receiver<ForwardStatus> {
        self.status.clone()
    }
}

#[derive(Debug, Error)]
pub enum TunnelError {
    #[error("could not listen on {address}: {source}")]
    Bind {
        address: String,
        #[source]
        source: std::io::Error,
    },
    /// Another listener holds the port, still after the adapter's retries.
    #[error("port {port} on {address} is in use")]
    PortInUse { address: String, port: u16 },
    /// This account may not listen there, as on a port below 1024.
    #[error("no permission to listen on {address}")]
    BindPermission { address: String },
    /// The server's refusal of a remote rule.
    #[error("the server refused to listen on {0}")]
    Denied(String),
    #[error("the connection is closed")]
    Closed,
}

/// What this machine's network stack and process table can tell about the
/// ports a rule listens on, and the one connect a remote rule's probe makes.
pub trait LocalPorts: Send + Sync {
    /// The process that listens on `address` and `port` here, once per
    /// conflict. A listener on another address of the same port is not an
    /// owner, but a wildcard listener of the address's family is. `None`
    /// when the OS does not say, as for a process of another user. The
    /// adapter bounds the lookup at 2 s and cleans the name.
    fn owner(&self, address: std::net::IpAddr, port: u16) -> BoxFuture<'_, Option<ProcessName>>;

    /// Whether `port` can be bound on `address` now: a bind that is closed
    /// at once. Not a reservation.
    fn is_free(&self, address: BindAddress, port: u16) -> bool;

    /// One TCP connect to `to` from this machine, closed at once with no
    /// byte sent. The use case bounds it with a time limit.
    fn connect<'a>(&'a self, to: &'a Destination) -> BoxFuture<'a, Result<(), String>>;
}

/// Wall-clock time, so a test controls what a state says it happened at.
pub trait Clock: Send + Sync {
    /// Unix milliseconds.
    fn unix_ms(&self) -> u64;
}

/// The system clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn unix_ms(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
    }
}

/// The raw output and exit of a non-interactive command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecEvent {
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
    Exited { code: Option<u32> },
    Lost,
    Rejected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecCloseState {
    Open,
    CloseRequested,
    PeerClosed,
    /// The channel closed after complete atomic stdin may have been admitted.
    PeerClosedAfterInput,
    Unresolved,
}

impl ExecCloseState {
    #[must_use]
    pub const fn is_peer_closed(self) -> bool {
        matches!(self, Self::PeerClosed | Self::PeerClosedAfterInput)
    }
}

pub struct ExecChannelStream {
    pub events: mpsc::Receiver<ExecEvent>,
    pub closed: watch::Receiver<ExecCloseState>,
    pub terminator: Box<dyn Terminator>,
}

impl fmt::Debug for ExecChannelStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExecChannelStream")
            .field("events", &self.events)
            .finish_non_exhaustive()
    }
}

impl ExecChannelStream {
    #[must_use]
    pub fn from_terminal(stream: TerminalStream, stdin: Option<Vec<u8>>) -> Self {
        struct Closing {
            inner: Box<dyn Terminator>,
            state: watch::Sender<ExecCloseState>,
        }
        impl Terminator for Closing {
            fn terminate(&self) {
                self.request_close();
                self.inner.terminate();
            }

            fn kill(&self) {
                self.request_close();
                self.inner.kill();
            }
        }
        impl Closing {
            fn request_close(&self) {
                self.state.send_if_modified(|state| {
                    if *state != ExecCloseState::Open {
                        return false;
                    }
                    *state = ExecCloseState::CloseRequested;
                    true
                });
            }
        }
        let TerminalStream {
            input,
            mut events,
            terminator,
        } = stream;
        let (tx, rx) = mpsc::channel(4);
        let (closed_tx, closed) = watch::channel(ExecCloseState::Open);
        let terminator = Box::new(Closing {
            inner: terminator,
            state: closed_tx.clone(),
        });
        tokio::spawn(async move {
            if let Some(bytes) = stdin
                && input.send(TerminalInput::Data(bytes)).await.is_err()
            {
                closed_tx.send_replace(ExecCloseState::Unresolved);
                let _ = tx.send(ExecEvent::Lost).await;
            }
            drop(input);
            let mut ended = false;
            while let Some(event) = events.recv().await {
                let event = match event {
                    TerminalEvent::Output(bytes) => ExecEvent::Stdout(bytes),
                    TerminalEvent::Exited { code } => ExecEvent::Exited { code },
                    TerminalEvent::Closed => break,
                    TerminalEvent::Lost => ExecEvent::Lost,
                    TerminalEvent::Drawn => continue,
                };
                ended |= matches!(event, ExecEvent::Exited { .. } | ExecEvent::Lost);
                let _ = tx.send(event).await;
            }
            closed_tx.send_replace(if ended {
                ExecCloseState::PeerClosed
            } else {
                ExecCloseState::Unresolved
            });
        });
        Self {
            events: rx,
            terminator,
            closed,
        }
    }
}

/// A session channel the server confirmed, with no command sent yet.
pub trait ControlChannel: Send + 'static {
    /// Queues `command` on the channel. This can wait (the connection's send
    /// queue may be full), and dropping the future before it finishes sends
    /// nothing; the channel stays the caller's to [`close`](Self::close).
    fn exec(&self, command: String) -> BoxFuture<'_, Result<(), ConnectError>>;

    /// After `exec` succeeded: the stream of the command's output.
    fn stream(self: Box<Self>) -> TerminalStream;

    /// Adapters with native exec channels override this to preserve raw
    /// bytes, separate stderr, and send an explicit EOF after stdin.
    fn exec_stream(
        self: Box<Self>,
        stdin: Option<Vec<u8>>,
        _atomic_stdin: bool,
    ) -> ExecChannelStream {
        ExecChannelStream::from_terminal(self.stream(), stdin)
    }

    /// Ends the channel.
    fn close(self: Box<Self>) -> BoxFuture<'static, ()>;
}

/// Transport controls used by the saved-host link. Closing this transport
/// invalidates every lease of it without affecting separate shell logins.
pub trait SshLink: Send + Sync {
    fn idle_for(&self) -> std::time::Duration;
    fn ping(&self) -> BoxFuture<'_, bool>;
    fn disconnect(&self);
}

/// Converts only terminal payloads. An output decoder retains incomplete
/// characters between chunks and flushes them when `last` is true.
pub trait TerminalCodec: Send + 'static {
    fn decode(&mut self, bytes: &[u8], last: bool) -> Vec<u8>;
    fn encode(&self, text: &str) -> Vec<u8>;
}

/// One login to a host, shared by the shell, SFTP, and forwards that use
/// it. It closes when the last of them drops it.
pub trait SshConnection: Send + Sync + 'static {
    /// An independent codec for one direction of a framed terminal.
    fn terminal_codec(
        &self,
        _encoding: tauminus_domain::Encoding,
    ) -> Result<Box<dyn TerminalCodec>, ConnectError> {
        Err(ConnectError::Protocol(
            "framed terminal conversion unavailable".into(),
        ))
    }

    fn link(&self) -> Option<&dyn SshLink> {
        None
    }

    /// Opens a shell with a PTY. Agent forwarding is decided when the
    /// connection is made, not here.
    fn open_shell<'a>(
        &'a self,
        size: TerminalSize,
        options: &'a SessionOptions,
    ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>>;

    /// Opens a PTY and admits its agent exec under the current host policy.
    /// No agent forwarding or saved shell environment is requested.
    fn open_agent_pty<'a>(
        &'a self,
        _size: TerminalSize,
        _command: &'a str,
        _fence: &'a AdmissionFence,
    ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>> {
        Box::pin(async { Err(ConnectError::Protocol("agent PTYs are unavailable".into())) })
    }

    fn start_forward<'a>(
        &'a self,
        forward: &'a Forward,
    ) -> BoxFuture<'a, Result<ForwardHandle, TunnelError>>;

    /// Runs `command` on a channel with no PTY, its bytes passed as they
    /// are: a tmux control client (`tauminus_domain::TmuxCommand`).
    fn open_control<'a>(
        &'a self,
        command: &'a str,
    ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>>;

    /// Opens a machine-readable command channel. Drains SSH extended data without
    /// mixing server diagnostics into stdout.
    fn open_stdout_control<'a>(
        &'a self,
        _command: &'a str,
    ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>> {
        Box::pin(async {
            Err(ConnectError::Protocol(
                "stdout-only SSH channels unavailable".into(),
            ))
        })
    }

    /// Opens a session channel and runs nothing on it. The caller then
    /// queues a command with [`ControlChannel::exec`] or ends the channel with [`ControlChannel::close`]: the
    /// split lets a caller that gave up while the server was confirming the
    /// channel end it without a command ever starting. A connection that
    /// cannot split the two answers [`ConnectError::Cancelled`].
    fn open_session(&self) -> BoxFuture<'_, Result<Box<dyn ControlChannel>, ConnectError>> {
        Box::pin(async { Err(ConnectError::Cancelled) })
    }

    /// Like `open_session`, but a detached worker may retry only while the caller waits.
    fn open_session_while<'a>(
        &'a self,
        _waiting: &'a (dyn Fn() -> bool + Sync),
    ) -> BoxFuture<'a, Result<Box<dyn ControlChannel>, ConnectError>> {
        self.open_session()
    }

    /// Opens a byte stream to an existing Unix socket on the SSH server.
    fn open_streamlocal<'a>(
        &'a self,
        _path: &'a str,
    ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>> {
        Box::pin(async {
            Err(ConnectError::Protocol(
                "SSH Unix socket forwarding is unavailable".into(),
            ))
        })
    }

    /// Starts the SFTP subsystem on a channel of its own.
    fn open_sftp(&self) -> BoxFuture<'_, Result<Arc<dyn SftpPort>, ConnectError>>;

    /// Like `open_sftp`, with the original caller's interest in another attempt.
    fn open_sftp_while<'a>(
        &'a self,
        _waiting: &'a (dyn Fn() -> bool + Sync),
    ) -> BoxFuture<'a, Result<Arc<dyn SftpPort>, ConnectError>> {
        self.open_sftp()
    }

    /// Starts an SFTP session for project file browsing and editing (ADR 0010, ADR 0041).
    fn open_project_fs(&self) -> BoxFuture<'_, Result<Arc<dyn ProjectFs>, ConnectError>> {
        Box::pin(async {
            Err(ConnectError::Protocol(
                "project files are not supported on this connection".into(),
            ))
        })
    }

    /// False once the session has ended.
    fn is_open(&self) -> bool;

    /// Resolves when the session ends, at once if it already has.
    fn closed(&self) -> BoxFuture<'_, ()>;
}

/// Opens SSH shell sessions.
pub trait SshConnector: Send + Sync + 'static {
    /// Signs in on every hop and returns the connection, with agent
    /// forwarding served on it when `forward_agent` is set.
    fn connection<'a>(
        &'a self,
        target: &'a SshTarget,
        prompter: Arc<dyn Prompter>,
        credentials: Arc<Credentials>,
        forward_agent: bool,
    ) -> BoxFuture<'a, Result<Arc<dyn SshConnection>, ConnectError>>;

    /// Connects with `credentials` from a vault identity, used on the last
    /// hop before any key file or prompt, and opens a shell on a connection
    /// of its own.
    fn connect_with<'a>(
        &'a self,
        target: &'a SshTarget,
        size: TerminalSize,
        prompter: Arc<dyn Prompter>,
        credentials: Arc<Credentials>,
    ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>> {
        Box::pin(async move {
            let connection = self
                .connection(target, prompter, credentials, target.session.forward_agent)
                .await?;
            connection.open_shell(size, &target.session).await
        })
    }

    /// Runs `script` with `sh -s` on the target, without a PTY or agent
    /// forwarding, signing in as a connect would.
    fn run_script<'a>(
        &'a self,
        target: &'a SshTarget,
        prompter: Arc<dyn Prompter>,
        credentials: Arc<Credentials>,
        script: &'a str,
    ) -> BoxFuture<'a, Result<ScriptOutcome, ConnectError>>;

    /// Signs in once and closes the connection, for a host the user is
    /// adding (spec 4.1-R5). A changed host key fails as in any connect,
    /// unless `replace` names that host and the exact key presented: then
    /// the saved key is replaced, when it is
    /// [`replaceable`](ConnectError::HostKeyChanged), and the sign-in goes on.
    /// A connector that cannot replace keys refuses a `replace`.
    fn probe<'a>(
        &'a self,
        target: &'a SshTarget,
        prompter: Arc<dyn Prompter>,
        credentials: Arc<Credentials>,
        replace: Option<&'a KeyReplacement>,
    ) -> BoxFuture<'a, Result<(), ConnectError>> {
        Box::pin(async move {
            if replace.is_some() {
                return Err(ConnectError::Cancelled);
            }
            self.connection(target, prompter, credentials, false)
                .await
                .map(drop)
        })
    }

    /// Connects with no identity.
    fn connect<'a>(
        &'a self,
        target: &'a SshTarget,
        size: TerminalSize,
        prompter: Arc<dyn Prompter>,
    ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>> {
        self.connect_with(target, size, prompter, Arc::default())
    }
}

/// The two keys of a changed host key, for the user to compare (spec
/// 4.2-R5).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChangedKey {
    /// The presented key's type.
    pub algorithm: String,
    /// The saved key's type and SHA256 fingerprint.
    pub saved_algorithm: String,
    pub saved_fingerprint: String,
    /// Every saved line for the host is one Tauminus wrote for it alone, so
    /// [`SshConnector::probe`] may replace them. A line in `~/.ssh`, or one
    /// shared with other hosts, is never edited (ADR 0004).
    pub replaceable: bool,
    /// A line for the host in the file that holds the saved key also names
    /// other hosts, or is a pattern: removing the host's lines there, as
    /// `ssh-keygen -R` does, would unpin those hosts too.
    pub shared: bool,
}

/// The user's choice, after comparing the saved and the presented host key,
/// to replace the saved one: it holds only for this key on this host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyReplacement {
    pub host: String,
    pub port: u16,
    /// The SHA256 fingerprint the user was shown, as `SHA256:…`.
    pub fingerprint: String,
}

/// Why a saved file (hosts, snippets, settings) could not be read or written.
#[derive(Debug, Error)]
pub enum StoreError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// The file exists but is not one this version understands; the text
    /// names the file.
    #[error("the saved file is unreadable: {0}")]
    Corrupt(String),
    /// Someone else, such as another Tauminus window, changed the file since
    /// it was read. Nothing was written.
    #[error("the saved data changed in another window and was reloaded; try again")]
    Conflict,
}

/// The system's serial ports: what is attached, and a session on one.
pub trait SerialPorts: Send + Sync + 'static {
    /// Ports the system lists now. Blocking; at most a few hundred.
    fn list(&self) -> Vec<tauminus_domain::SerialPortInfo>;
    /// Opens a port with its line settings. Blocking.
    fn open(
        &self,
        settings: &tauminus_domain::SerialSettings,
    ) -> Result<TerminalStream, LaunchError>;
}

/// Opens Telnet sessions: a TCP connection and the Telnet protocol over
/// it, converting the host's character set.
pub trait TelnetConnector: Send + Sync + 'static {
    fn connect<'a>(
        &'a self,
        target: &'a tauminus_domain::TelnetTarget,
        size: TerminalSize,
    ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>>;
}

/// Hears a session's output as the view gets it, and its size changes; for
/// recording. Called on the session's pump: it must never wait.
pub trait OutputTap: Send + Sync + 'static {
    fn output(&self, bytes: &[u8]);
    fn resize(&self, size: TerminalSize);
    /// The session ended, or the tap was taken off.
    fn end(&self);
    /// The agent CLI the pane runs (its id) became known, or changed, while
    /// the tap is on: a screen model reads the pane with that agent's rules
    /// from now on and keeps what it has seen. Never waits. Taps that do not
    /// read an agent ignore it.
    fn set_agent(&self, _agent: &str) {}
}

/// Keeps a headless screen per agent pane and turns what the pane shows
/// into evidence (ADR 0037): screen rules, and OSC 7501, OSC 9, OSC 777 and
/// BEL from the same bytes.
pub trait ScreenModel: Send + Sync + 'static {
    /// Starts watching one pane of `agent` on `host`, `size` large. The tap
    /// goes on the pane's session as [`crate::TapKind::Agent`]. Signals
    /// arrive on `signals` until the tap ends, the last handle to the tap
    /// is dropped, or the receiver is dropped.
    /// The tap never waits: when the model falls behind it drops output and
    /// sends [`PaneSignal::Gap`].
    fn watch(
        &self,
        host: &HostRef,
        agent: &str,
        size: TerminalSize,
        signals: mpsc::Sender<PaneSignal>,
    ) -> Arc<dyn OutputTap>;
}

/// What the screen model of one pane reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaneSignal {
    /// `rule` names the screen rule behind [`Evidence::Screen`], for
    /// Explain status; it is `None` for the other evidence.
    Evidence {
        evidence: Evidence,
        rule: Option<RuleRef>,
    },
    /// Output was dropped before the model read it. Screen evidence stops
    /// until the program redraws its whole screen; the state should be
    /// marked with a gap in the screen source.
    Gap,
}

/// The screen rule that matched, and the set it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleRef {
    pub agent: String,
    pub version: u32,
    pub rule: String,
    /// The set is the host's override, not the built-in or updated one.
    pub overridden: bool,
}

/// Starts the local `mosh-client` toward a server the bootstrap started
/// on `host`, on a PTY of its own.
pub trait MoshClient: Send + Sync + 'static {
    /// Fails when no client can run here, before any sign-in.
    fn ready(&self) -> Result<(), LaunchError> {
        Ok(())
    }

    /// `address` is where SSH reached the host, which `mosh-server -s`
    /// listens on; a second lookup of the name could answer otherwise.
    fn launch<'a>(
        &'a self,
        address: std::net::IpAddr,
        connect: &'a tauminus_domain::MoshConnect,
        size: TerminalSize,
    ) -> BoxFuture<'a, Result<TerminalStream, LaunchError>>;
}

/// Only this timeout guarantees that the import cannot publish.
#[derive(Debug, thiserror::Error)]
#[error("the import deadline expired before publication")]
pub struct ImportExpired;

impl ImportExpired {
    pub fn error() -> std::io::Error {
        std::io::Error::new(std::io::ErrorKind::TimedOut, Self)
    }

    pub fn matches(error: &std::io::Error) -> bool {
        error
            .get_ref()
            .is_some_and(<dyn std::error::Error + Send + Sync>::is::<Self>)
    }
}

/// A failure at the host-file rename or its durability flush. Reading the
/// saved list is necessary to determine whether the requested change landed.
#[derive(Debug, thiserror::Error)]
#[error("{cause}")]
pub struct ImportPublicationUncertain {
    #[source]
    cause: std::io::Error,
    published: Option<StoreVersion>,
}

impl ImportPublicationUncertain {
    pub fn error(cause: std::io::Error) -> std::io::Error {
        std::io::Error::new(
            cause.kind(),
            Self {
                cause,
                published: None,
            },
        )
    }

    /// The rename completed before syncing the parent directory failed.
    pub fn after_rename(cause: std::io::Error, version: StoreVersion) -> std::io::Error {
        std::io::Error::new(
            cause.kind(),
            Self {
                cause,
                published: Some(version),
            },
        )
    }

    pub fn published_version(error: &std::io::Error) -> Option<StoreVersion> {
        error
            .get_ref()
            .and_then(|cause| cause.downcast_ref::<Self>())
            .and_then(|failure| failure.published)
    }

    pub fn matches(error: &std::io::Error) -> bool {
        error
            .get_ref()
            .is_some_and(<dyn std::error::Error + Send + Sync>::is::<Self>)
    }
}

/// The last time a host import may start its file rename. An admitted
/// rename still running at that instant signals its caller to stop waiting.
#[derive(Clone, Debug)]
pub struct ImportDeadline {
    pub at: tokio::time::Instant,
    pub finalizing: Arc<tokio::sync::Notify>,
}

impl From<tokio::time::Instant> for ImportDeadline {
    fn from(at: tokio::time::Instant) -> Self {
        Self {
            at,
            finalizing: Arc::default(),
        }
    }
}

/// Keeps the saved hosts. `save` replaces everything at once, so a crash
/// leaves either the old list or the new one, never a mix.
///
/// The caller keeps the version a load or save gives with the list it
/// holds, and saves against it: the store keeps no baseline of its own, so
/// a load the caller read but did not take in cannot let its next save
/// replace what that load found.
pub trait HostStore: Send + Sync + 'static {
    /// An empty inventory when nothing was saved yet, and the version read.
    fn load(&self)
    -> BoxFuture<'_, Result<(tauminus_domain::Inventory, StoreVersion), StoreError>>;
    /// Saves `inventory` if the store still holds version `read`, and
    /// returns the version written; [`StoreError::Conflict`] when another
    /// window saved since. A failed save leaves `read` current for the
    /// caller.
    fn save<'a>(
        &'a self,
        inventory: &'a tauminus_domain::Inventory,
        read: StoreVersion,
    ) -> BoxFuture<'a, Result<StoreVersion, StoreError>>;
    /// A timed save may expire only before publication. Stores whose writes
    /// outlive the future must fence their commit and await any admitted rename.
    fn save_by<'a>(
        &'a self,
        inventory: &'a tauminus_domain::Inventory,
        read: StoreVersion,
        deadline: ImportDeadline,
    ) -> BoxFuture<'a, Result<StoreVersion, StoreError>> {
        Box::pin(async move {
            tokio::time::timeout_at(deadline.at, self.save(inventory, read))
                .await
                .map_err(|_| ImportExpired::error())?
        })
    }
    /// A fresh, unguessable id for a new host or group.
    fn new_id(&self) -> String;
}

/// The lists a sync merges. Local projects are included for list validation
/// and never leave this device.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncData {
    pub hosts: tauminus_domain::Inventory,
    pub projects: tauminus_domain::ProjectList,
    /// An unreadable project store leaves this part of the base untouched.
    pub projects_unavailable: bool,
    pub snippets: tauminus_domain::Library,
    pub identities: Vec<SyncedIdentity>,
}

/// A vault identity as sync carries it: all but its public key, which
/// each device derives from the private key it got. Wiped when dropped;
/// `Debug` shows no secret.
#[derive(Clone, PartialEq, Eq)]
pub struct SyncedIdentity {
    pub id: String,
    pub name: String,
    pub user: Option<String>,
    pub password: Option<Secret>,
    pub private_key: Option<Secret>,
    pub passphrase: Option<Secret>,
}

impl fmt::Debug for SyncedIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SyncedIdentity")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("user", &self.user)
            .finish_non_exhaustive()
    }
}

/// Derives an OpenSSH private key's public half, `authorized_keys` form.
pub trait KeyDeriver: Send + Sync + 'static {
    /// # Errors
    /// Not a key, or the passphrase does not open it.
    fn public_key(&self, private_key: &str, passphrase: Option<&str>) -> Result<String, String>;
}

/// A field this device and another both changed, to different values:
/// the value kept and the one that lost, as text. A record deleted on one
/// device and edited on the other clashes on field `(deleted)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncClash {
    /// The record's name: a host's label, a group's or a snippet's name.
    pub record: String,
    pub field: String,
    pub kept: String,
    pub lost: String,
}

/// What a merge with the other devices gave.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Merged {
    pub data: SyncData,
    /// What was moved to make the merged lists valid.
    pub repairs: Vec<tauminus_domain::Repair>,
    pub clashes: Vec<SyncClash>,
    /// What the target did that the user should know: an object that was
    /// not read, a device whose objects went back or away.
    pub notices: Vec<String>,
}

/// Why a sync did not happen.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SyncError {
    /// The target could not be read or written.
    #[error("the sync target: {0}")]
    Target(String),
    /// An object, or the key file, is not this sync key's.
    #[error("{0}")]
    Sealed(String),
    /// A device wrote with a newer Tauminus; syncing stops until this one
    /// is updated, so nothing it cannot read is lost.
    #[error("another device syncs with a newer Tauminus ({0}); update this one to sync")]
    Newer(String),
    /// The merged lists are not valid, and cannot be made so.
    #[error("the merged lists are not valid: {0}")]
    Invalid(String),
}

/// Where sync reads and writes: a folder another tool shares, a git
/// remote, or an S3-compatible bucket. A remote's address may hold a
/// token, and a bucket's key is a secret, so `Debug` hides them.
#[derive(Clone, PartialEq, Eq)]
pub enum SyncTarget {
    Folder(String),
    Git(Secret),
    S3(S3Target),
}

/// A bucket, or a folder in one, and the key that may write it.
#[derive(Clone, PartialEq, Eq)]
pub struct S3Target {
    /// `https://host[:port]`.
    pub endpoint: String,
    pub region: String,
    pub bucket: String,
    /// Folders inside the bucket, `a/b`; empty for its top.
    pub prefix: String,
    pub key_id: String,
    pub secret: Secret,
}

impl fmt::Debug for S3Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("S3Target")
            .field("endpoint", &self.endpoint)
            .field("bucket", &self.bucket)
            .field("prefix", &self.prefix)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for SyncTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Folder(path) => f.debug_tuple("Folder").field(path).finish(),
            Self::Git(_) => f.write_str("Git(..)"),
            Self::S3(s3) => f.debug_tuple("S3").field(s3).finish(),
        }
    }
}

/// A sync key, as the vault keeps it. Wiped when dropped.
pub type SyncKeyBytes = Zeroizing<[u8; 32]>;

/// Reaches sync targets and runs their slow setup. Keeps the target last
/// opened, so what it learns, such as a git tip it refused, lasts from one
/// sync to the next; `close` drops it, with any token its address holds.
pub trait SyncConnector: Send + Sync + 'static {
    /// Starts sync on an empty `target`: a new key, wrapped there under
    /// `passphrase`. Runs Argon2id.
    fn create<'a>(
        &'a self,
        target: &'a SyncTarget,
        passphrase: &'a Secret,
    ) -> BoxFuture<'a, Result<SyncKeyBytes, SyncError>>;
    /// The key `target` holds, unwrapped with `passphrase`. Runs Argon2id.
    fn join<'a>(
        &'a self,
        target: &'a SyncTarget,
        passphrase: &'a Secret,
    ) -> BoxFuture<'a, Result<SyncKeyBytes, SyncError>>;
    /// The other devices, through `target`, sealed with `key`.
    fn open(
        &self,
        target: &SyncTarget,
        key: &SyncKeyBytes,
    ) -> Result<Arc<dyn SyncRemote>, SyncError>;
    fn close(&self);
    /// Removes what this device kept about the last target: the next sync
    /// starts as a first one.
    fn wipe(&self) -> BoxFuture<'_, Result<(), SyncError>>;
}

/// Keeps the hosts a sync changed and what this device approved for each
/// ([`crate::trust`]). Written durably: a note lost in a crash lets a
/// change through unseen.
pub trait TrustStore: Send + Sync + 'static {
    /// None noted when nothing was saved yet, and the version read. Read
    /// at every use of a saved host: an adapter may keep what it parsed
    /// while the file holds the same bytes.
    fn load(
        &self,
    ) -> BoxFuture<'_, Result<(Arc<crate::trust::Approvals>, StoreVersion), StoreError>>;
    /// Saves `approvals` if the store still holds version `read`;
    /// [`StoreError::Conflict`] when another window saved since.
    fn save<'a>(
        &'a self,
        approvals: &'a crate::trust::Approvals,
        read: StoreVersion,
    ) -> BoxFuture<'a, Result<(), StoreError>>;
}

/// Which saved contents a load read, for a save to compare against: a hash
/// of the bytes, or `None` when nothing was saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoreVersion(pub Option<u64>);

/// One of the lists a sync saves on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncPart {
    Hosts,
    Projects,
    Snippets,
    Identities,
}

/// The other devices' state, through a sync target. `merge` reads and
/// merges; `adopt` records that a part of what it gave was saved here,
/// so the next sync compares against it; `publish` writes this device's
/// state for the others. They block on files and the network.
pub trait SyncRemote: Send + Sync + 'static {
    fn merge(&self, local: SyncData) -> BoxFuture<'_, Result<Merged, SyncError>>;
    /// Called once `part` of the last merge is saved here.
    fn adopt(&self, part: SyncPart) -> BoxFuture<'_, Result<(), SyncError>>;
    /// Before the identities are adopted: these, by id, were not taken
    /// here, so the base keeps what it held for them, and the next sync
    /// does not send this device's own copy as an edit. Theirs comes
    /// again with their next object.
    fn decline(&self, identities: Vec<String>) -> BoxFuture<'_, Result<(), SyncError>> {
        let _ = identities;
        Box::pin(async { Ok(()) })
    }
    /// Writes the state adopted, if the target lacks it.
    fn publish(&self) -> BoxFuture<'_, Result<(), SyncError>>;
}

/// Keeps the saved snippets, replacing everything at once as
/// [`HostStore`] does.
pub trait SnippetStore: Send + Sync + 'static {
    /// An empty library when nothing was saved yet.
    fn load(&self) -> BoxFuture<'_, Result<tauminus_domain::Library, StoreError>>;
    fn save<'a>(
        &'a self,
        library: &'a tauminus_domain::Library,
    ) -> BoxFuture<'a, Result<(), StoreError>>;
    /// A fresh, unguessable id for a new snippet.
    fn new_id(&self) -> String;
}

/// Keeps the highlight and trigger sets, replacing everything at once as
/// [`SnippetStore`] does.
pub trait TriggerStore: Send + Sync + 'static {
    /// An empty library when nothing was saved yet.
    fn load(&self) -> BoxFuture<'_, Result<tauminus_domain::TriggerLibrary, StoreError>>;
    fn save<'a>(
        &'a self,
        library: &'a tauminus_domain::TriggerLibrary,
    ) -> BoxFuture<'a, Result<(), StoreError>>;
    /// A fresh, unguessable id for a new set.
    fn new_id(&self) -> String;
}

/// A host as `~/.ssh/config` describes it, before validation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfigHost {
    /// The `Host` alias, which becomes the label.
    pub alias: String,
    /// `HostName`, or the alias when none is set.
    pub hostname: String,
    pub user: Option<String>,
    pub port: Option<u16>,
    /// `ProxyJump`, as written.
    pub proxy_jump: Option<String>,
    pub proxy_command: Option<String>,
    pub identity_files: Vec<std::path::PathBuf>,
    pub identities_only: bool,
    /// `ForwardAgent`; a socket path counts as yes.
    pub forward_agent: Option<bool>,
    /// `IdentityAgent` as written: `none`, `SSH_AUTH_SOCK`, a path, or a
    /// `$NAME` read when connecting, as ssh reads it, so a path that moves
    /// each login is never saved stale.
    pub identity_agent: Option<String>,
    /// `SetEnv`, as `NAME=value` pairs in order.
    pub set_env: Vec<(String, String)>,
    /// Why this alias could not be read, for example OpenSSH rejecting the
    /// config. Such an entry is reported, not imported.
    pub problem: Option<String>,
    /// The folder the other client kept it in, outermost first: it becomes
    /// groups inside the import's group.
    pub folder: Vec<String>,
    /// What the config resolved, for showing. [`Self::user`] and
    /// [`Self::identity_files`] leave out what equals a default, so the
    /// saved host inherits it; this keeps it.
    pub resolved: Resolved,
}

/// The `User` and `IdentityFile` list a config resolved for a host, defaults
/// included: the local user when it names none, and the keys OpenSSH tries
/// when it names none.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Resolved {
    pub user: Option<String>,
    pub identity_files: Vec<std::path::PathBuf>,
}

/// A source's hosts, with how many it names in all: a source that lists
/// only the first ones counts the rest here.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfigListing {
    pub hosts: Vec<ConfigHost>,
    pub total: usize,
}

/// Reads the hosts another client keeps: an OpenSSH config, or a file
/// another SSH client wrote.
pub trait SshConfigSource: Send + Sync + 'static {
    fn hosts(&self) -> BoxFuture<'_, Result<Vec<ConfigHost>, std::io::Error>>;

    /// The hosts, read by `deadline`, and how many the source names in all.
    /// A source that reads only files it was given ignores the deadline and
    /// lists every host.
    fn listing(
        &self,
        deadline: std::time::Instant,
    ) -> BoxFuture<'_, Result<ConfigListing, std::io::Error>> {
        let _ = deadline;
        Box::pin(async move {
            let hosts = self.hosts().await?;
            Ok(ConfigListing {
                total: hosts.len(),
                hosts,
            })
        })
    }

    /// The group its hosts go into.
    #[expect(
        clippy::unnecessary_literal_bound,
        reason = "a source may name itself from what it read"
    )]
    fn group(&self) -> &str {
        "SSH config"
    }

    /// What it reads, as an error names it.
    #[expect(
        clippy::unnecessary_literal_bound,
        reason = "a source may name itself from what it read"
    )]
    fn what(&self) -> &str {
        "~/.ssh/config"
    }
}

/// What a directory entry on a host is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Dir,
    Link,
    Other,
    /// The entry exists in a listing but its metadata could not be read due
    /// to missing permissions (ADR 0041, spec 11-R2).
    NoAccess,
}

/// One entry of a directory, as the host describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteEntry {
    /// As the host sent it: check it with `tauminus_domain::local_name`
    /// before it names anything on this machine, and sanitize before display.
    pub name: String,
    pub kind: EntryKind,
    pub size: u64,
    /// Seconds since the epoch.
    pub modified: Option<u64>,
    /// Permission bits, as `chmod` takes them.
    pub mode: Option<u32>,
    /// Numeric owner user id when the host provides it (ADR 0041).
    pub uid: Option<u32>,
    /// Numeric owner group id when the host provides it (ADR 0041).
    pub gid: Option<u32>,
    /// Owner user name when the host's listing provides it.
    pub owner: Option<String>,
    /// Owner group name when the host's listing provides it.
    pub group: Option<String>,
}

/// File attributes as reported by SFTP, including absent fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemoteMetadata {
    pub kind: EntryKind,
    pub mode: Option<u32>,
    pub owner: Option<u32>,
    pub len: Option<u64>,
    /// Seconds since the epoch: when the file's content last changed. SFTP
    /// v3 carries no inode, so this and the size are what tell a file that was
    /// replaced from the one that was looked at.
    pub mtime: Option<u64>,
}

#[derive(Debug, Error)]
pub enum SftpError {
    /// The server refused, with its own words.
    #[error("the server said: {0}")]
    Server(String),
    #[error("the directory has more than {0} entries")]
    TooMany(usize),
    #[error("{0}")]
    Local(#[from] std::io::Error),
    /// The source changed size while it was copied.
    #[error("the file changed while it was copied")]
    Changed,
    #[error("{0} already exists")]
    Exists(String),
    #[error("{0} is larger than allowed here")]
    TooLarge(String),
    #[error("cancelled")]
    Cancelled,
    #[error("the connection is closed")]
    Closed,
}

/// How far a transfer has come.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TransferProgress {
    /// Bytes in place at the destination, counting a resumed start.
    pub done: u64,
    pub total: u64,
    /// Where it resumed, or 0 when it started from the beginning.
    pub resumed_from: u64,
}

/// A file to copy from the server. `local` is the final path; a partial
/// copy waits beside it until it is complete.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Download {
    pub remote: String,
    pub local: std::path::PathBuf,
    /// The saved host, recorded with a partial copy so it only resumes
    /// against the same file.
    pub host: String,
    pub overwrite: bool,
    /// Continue a partial copy of the same file; off, it always starts over.
    pub resume: bool,
    /// Refuse a file larger than this.
    pub max: Option<u64>,
    /// Who owns the partial copy. A run records it beside the part file, and
    /// a discard leaves a part file that another owner took over since.
    /// 0 means no owner: it discards whatever the record names.
    pub owner: u64,
}

/// A file to copy to the server. It is written beside `remote` under a
/// temporary name and renamed over it once complete; `state` is a local
/// directory that keeps what a resume needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upload {
    pub local: std::path::PathBuf,
    pub remote: String,
    pub host: String,
    pub overwrite: bool,
    pub state: std::path::PathBuf,
    /// Continue a partial upload of the same file; off, it starts over.
    pub resume: bool,
    /// Who owns the partial upload; see [`Download::owner`].
    pub owner: u64,
}

/// Low bits of an owner token that hold the queue item id; the bits above
/// them name the run of the program that made it. A part file recorded for
/// an owner of an earlier run belongs to no live item.
pub const OWNER_ID_BITS: u32 = 24;

/// A file to copy from one server to another through this machine. The
/// copy is written beside `to` under a temporary name on the destination
/// and renamed over it once complete; `state` is a local directory that
/// keeps what a resume needs (a small record, never file data).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostCopy {
    pub from: String,
    pub from_host: String,
    pub to: String,
    pub to_host: String,
    /// What each side's login resolves to (endpoint, jump hosts, proxy,
    /// authentication, identity): a saved host repointed elsewhere is
    /// another source, whatever its id. The record of a partial copy keeps
    /// them, and a copy only continues one made with the same.
    pub from_login: String,
    pub to_login: String,
    pub overwrite: bool,
    pub state: std::path::PathBuf,
    /// Continue a partial copy of the same file; off, it starts over.
    pub resume: bool,
    /// The queue item that owns the part file; see [`Download::owner`].
    pub owner: u64,
}

/// A transfer as the queue keeps it, to plan, run or discard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferJob {
    Download(Download),
    Upload(Upload),
    Copy(HostCopy),
}

/// An open file on a server, read at any offset. Several reads may be in
/// flight at once.
pub trait RemoteRead: Send + Sync + 'static {
    /// The file as the server described it when it was opened.
    fn entry(&self) -> &RemoteEntry;
    /// The most bytes one read should ask for.
    fn chunk(&self) -> u32;
    /// Exactly `len` bytes at `offset`. A file that ends sooner changed
    /// while it was copied: [`SftpError::Changed`].
    fn read(&self, offset: u64, len: u32) -> BoxFuture<'_, Result<Vec<u8>, SftpError>>;
    /// The open file as the server describes it now.
    fn fstat(&self) -> BoxFuture<'_, Result<RemoteEntry, SftpError>>;

    /// Attributes of this open file, from the handle rather than its path.
    fn snapshot_metadata(&self) -> BoxFuture<'_, Result<RemoteMetadata, SftpError>> {
        Box::pin(async {
            Err(SftpError::Server(
                "open file attributes are unavailable".into(),
            ))
        })
    }

    fn close(&self) -> BoxFuture<'_, ()>;
}

/// What a finished copy gives the file it made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CopyMeta {
    /// The source's permission bits, when it has them. The file never gets
    /// more than these, nor more than the file it replaces had.
    pub mode: Option<u32>,
    /// The source's modification time, in seconds since the epoch.
    pub modified: Option<u64>,
}

/// The partial copy on the destination of a [`HostCopy`], written at any
/// offset. Several writes may be in flight at once.
pub trait RemoteWrite: Send + Sync + 'static {
    /// Where writing starts: 0, or the end of the partial copy it continues.
    fn offset(&self) -> u64;
    /// The most bytes one write should carry.
    fn chunk(&self) -> u32;
    /// `[from, to)` of the partial copy, or `None` when it cannot be read.
    fn tail(&self, from: u64, to: u64) -> BoxFuture<'_, Option<Vec<u8>>>;
    /// Drops the partial copy and starts over at offset 0.
    fn restart(&self) -> BoxFuture<'_, Result<(), SftpError>>;
    /// Shows the writer the bytes the next [`RemoteWrite::write`] at `at`
    /// carries. Called in order of offset, before the write is sent, so a
    /// writer sees the file's bytes in sequence (a digest of them, say)
    /// although the writes land in any order.
    fn feed(&self, at: u64, data: &[u8]);
    fn write(&self, offset: u64, data: Vec<u8>) -> BoxFuture<'_, Result<(), SftpError>>;
    /// Every byte before `upto` is written, in order.
    fn acked(&self, upto: u64);
    /// Saves the acknowledged prefix, so a crash loses little. Called every
    /// 32 MiB.
    fn checkpoint(&self) -> BoxFuture<'_, ()>;
    /// Sets mode and time, closes the file and puts it in place. It ends the
    /// copy: a later [`RemoteWrite::abort`] does nothing.
    fn finish(&self, meta: CopyMeta) -> BoxFuture<'_, Result<(), SftpError>>;
    /// Closes the file. `keep` leaves the partial copy and its record for a
    /// resume; otherwise both go.
    fn abort(&self, keep: bool) -> BoxFuture<'_, ()>;
}

/// Files on one server, over the SFTP subsystem of a connection.
pub trait SftpPort: Send + Sync + 'static {
    /// At most 100 000 entries, without `.` and `..`.
    fn list<'a>(&'a self, dir: &'a str) -> BoxFuture<'a, Result<Vec<RemoteEntry>, SftpError>>;
    /// As [`Self::list`], but a folder with more entries than the cap gives
    /// the entries read up to it and `false`, in place of
    /// [`SftpError::TooMany`].
    fn list_partial<'a>(
        &'a self,
        dir: &'a str,
    ) -> BoxFuture<'a, Result<(Vec<RemoteEntry>, bool), SftpError>> {
        Box::pin(async move {
            match self.list(dir).await {
                Ok(entries) => Ok((entries, true)),
                Err(SftpError::TooMany(_)) => Ok((Vec::new(), false)),
                Err(e) => Err(e),
            }
        })
    }
    /// Opens `dir` for listing and closes it, reading no entry: the
    /// server refuses a folder its account cannot read. The default lists
    /// the folder; an adapter overrides it with one open and one close.
    fn open_dir<'a>(&'a self, dir: &'a str) -> BoxFuture<'a, Result<(), SftpError>> {
        Box::pin(async move { self.list_partial(dir).await.map(drop) })
    }
    /// Follows links; `name` is the last component.
    fn stat<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<RemoteEntry, SftpError>>;

    /// Attributes without following the final path component. Only a
    /// server's explicit missing-file status returns `None`.
    fn snapshot_metadata<'a>(
        &'a self,
        _path: &'a str,
    ) -> BoxFuture<'a, Result<Option<RemoteMetadata>, SftpError>> {
        Box::pin(async { Err(SftpError::Server("path attributes are unavailable".into())) })
    }

    /// The absolute form of `path`; `.` is the login directory.
    fn canonicalize<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<String, SftpError>>;
    fn mkdir<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<(), SftpError>>;
    fn remove_file<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<(), SftpError>>;
    fn remove_dir<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<(), SftpError>>;
    /// Fails when `to` exists: renaming never replaces a file.
    fn rename<'a>(&'a self, from: &'a str, to: &'a str) -> BoxFuture<'a, Result<(), SftpError>>;
    fn chmod<'a>(&'a self, path: &'a str, mode: u32) -> BoxFuture<'a, Result<(), SftpError>>;
    /// Copies a file here, resuming a partial copy of the same file.
    /// Returns the bytes moved this time.
    fn download<'a>(
        &'a self,
        job: &'a Download,
        progress: watch::Sender<TransferProgress>,
        cancel: watch::Receiver<()>,
    ) -> BoxFuture<'a, Result<u64, SftpError>>;
    /// Copies a file there, resuming a partial upload of the same file.
    fn upload<'a>(
        &'a self,
        job: &'a Upload,
        progress: watch::Sender<TransferProgress>,
        cancel: watch::Receiver<()>,
    ) -> BoxFuture<'a, Result<u64, SftpError>>;
    /// What running `job` now would do, without moving a byte: continue
    /// the partial copy it left (`Resume`) or start over (`Fresh`). The
    /// check of the last bytes before the resume point runs when the
    /// transfer starts, and may still turn a `Resume` into a fresh start.
    fn resume_plan<'a>(
        &'a self,
        job: &'a TransferJob,
    ) -> BoxFuture<'a, Result<tauminus_domain::Start, SftpError>>;
    /// Opens a regular file for reading, for a copy to another server.
    fn open_read<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<Arc<dyn RemoteRead>, SftpError>>;
    /// Opens the destination of `job`: continues the partial copy its
    /// record names when it may, else starts a new one. `source` is the
    /// file as the source server described it.
    fn open_write<'a>(
        &'a self,
        job: &'a HostCopy,
        source: &'a RemoteEntry,
    ) -> BoxFuture<'a, Result<Arc<dyn RemoteWrite>, SftpError>>;
    /// Removes the partial copy of `job` and its record, for a cancel.
    /// Never touches a finished file. Nothing to remove is not an error.
    fn discard<'a>(&'a self, job: &'a TransferJob) -> BoxFuture<'a, Result<(), SftpError>>;
}

/// Where a session's file transfers ask the user and keep files (ADRs
/// 0025, 0026).
pub trait TransferHost: Send + Sync + fmt::Debug + 'static {
    /// The host behind session `id` offers a transfer, its offer number
    /// `offer`: to send files (`sz`) or to take them (`rz`). The answer
    /// comes back through `SessionManager::answer_transfer` with that
    /// number; until then the session shows nothing more and takes no
    /// keys.
    fn offered(
        &self,
        id: tauminus_domain::SessionId,
        offer: u64,
        wants: tauminus_domain::Wants,
        kind: TransferKind,
    );
    fn event(&self, id: tauminus_domain::SessionId, event: TransferEvent);
}

/// The protocol an offer came in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferKind {
    Zmodem,
    /// trzsz (ADR 0031).
    Trzsz,
}

/// A folder the user chose to receive into. Only names a host sent,
/// checked, are joined to it.
pub trait ReceiveFolder: Send + fmt::Debug + 'static {
    /// A new file for `name`, never over one there: a taken name gets a
    /// number. The name it is saved as, and the file, written beside it
    /// under a temporary name until [`PartFile::finish`].
    fn create(&mut self, name: &str) -> std::io::Result<(String, Box<dyn PartFile>)>;
    /// The folder, as the user knows it.
    fn shown(&self) -> String;
}

/// A file being received.
pub trait PartFile: Send + 'static {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<()>;
    /// Moves it to its name, never over a file there.
    fn finish(self: Box<Self>) -> std::io::Result<()>;
    /// Removes what was written.
    fn discard(self: Box<Self>);
}

/// A local file the user chose to send, opened: what it is was checked
/// on the open handle, and it is read through that handle only.
pub trait OutgoingFile: Send + fmt::Debug + 'static {
    /// One path component, as the host is to see it.
    fn name(&self) -> &str;
    fn size(&self) -> u64;
    /// Up to `buf.len()` bytes from `offset`; 0 only past the end.
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize>;
}

/// The user's answer to an offer.
#[derive(Debug)]
pub enum TransferAnswer {
    /// To `sz`: receive into this folder.
    Receive(Box<dyn ReceiveFolder>),
    /// To `rz`: send these files.
    Send(Vec<Box<dyn OutgoingFile>>),
    Decline,
}

/// What a transfer tells the view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferEvent {
    /// Files come into `folder`, or, with none, go to the host.
    Started {
        folder: Option<String>,
    },
    File {
        name: String,
        size: Option<u64>,
    },
    Progress {
        bytes: u64,
        size: Option<u64>,
    },
    /// The first 100 names of what came (or went) and what was skipped,
    /// and how many more.
    Finished {
        folder: Option<String>,
        files: Vec<String>,
        more_files: u64,
        skipped: Vec<String>,
        more_skipped: u64,
    },
    Failed {
        reason: String,
    },
    /// The offer was declined, or came too soon after one was.
    Declined,
}

/// Keeps the projects, replacing everything at once as [`HostStore`] does.
/// A file with a newer version, or one that does not parse, is
/// [`StoreError::Corrupt`] and is never overwritten.
pub trait ProjectStore: Send + Sync + 'static {
    /// An empty list when nothing was saved yet.
    fn load(&self) -> BoxFuture<'_, Result<tauminus_domain::ProjectList, StoreError>>;
    fn save<'a>(
        &'a self,
        projects: &'a tauminus_domain::ProjectList,
    ) -> BoxFuture<'a, Result<(), StoreError>>;
    /// A fresh, unguessable id for a new project.
    fn new_id(&self) -> String;
}

/// Output cap of a [`HostExec`] call unless the caller sets one.
pub const EXEC_OUTPUT: usize = 1024 * 1024;
/// Deadline of a [`HostExec`] call unless the caller sets one.
pub const EXEC_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OutputLimit {
    #[default]
    Stop,
    Drain,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirIdentity {
    pub device: u64,
    pub inode: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathPin {
    Dir {
        path: String,
        id: DirIdentity,
    },
    Absent {
        path: String,
    },
    FileSnapshot {
        path: String,
        id: DirIdentity,
        sha256: String,
    },
}

/// Identity and contents obtained from a bounded regular-file read.
#[derive(Debug)]
pub struct PinnedFile {
    pub id: DirIdentity,
    pub bytes: Vec<u8>,
}

pub const MAX_PINNED_FILE_BYTES: usize = 64 * 1024;
pub const MAX_GIT_INDEX_SNAPSHOT_BYTES: u64 = 128 * 1024 * 1024;

#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    use std::fmt::Write as _;
    let mut hex = String::with_capacity(64);
    for byte in sha2::Sha256::digest(bytes) {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// Git policy files to copy into a private directory before a read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitReadSnapshot {
    pub git_dir: String,
    pub common_dir: String,
    pub config: PathPin,
    pub worktree_config: PathPin,
    pub info_attributes: PathPin,
    pub excludes_file: Option<PathPin>,
    pub attributes_file: Option<PathPin>,
    /// Compare one HEAD blob against the worktree using a private index.
    pub blob_comparison: Option<GitBlobComparison>,
    /// Seed a private index with intent-to-add entries for a bounded numstat comparison.
    pub untracked_comparison: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitBlobComparison {
    pub head_object: String,
    pub head_executable: bool,
    pub worktree_file: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitIndexTransaction {
    pub git_dir: String,
    pub common_dir: String,
    pub symbolic_ref: Option<String>,
}

impl GitReadSnapshot {
    #[must_use]
    pub fn untracked_setup(argv: &[String]) -> Option<(usize, usize)> {
        let command = argv.iter().position(|arg| arg == "-C")? + 2;
        let separator = argv[command..].iter().position(|arg| arg == "--")? + command;
        if argv.get(command)? != "diff"
            || !argv[command..separator].iter().any(|a| a == "--numstat")
            || separator + 1 == argv.len()
        {
            return None;
        }
        Some((command, separator))
    }

    /// The argument to replace when the private Git directory is ready.
    #[must_use]
    pub fn git_dir_argument(&self, argv: &[String]) -> Option<usize> {
        argv.windows(2)
            .position(|pair| pair[0] == "--git-dir" && pair[1] == self.git_dir)
            .map(|option| option + 1)
    }

    #[must_use]
    pub fn excludes_file_argument(&self, argv: &[String]) -> Option<usize> {
        self.excludes_file.as_ref()?;
        argv.windows(2)
            .position(|pair| pair[0] == "-c" && pair[1] == "core.excludesFile=")
            .map(|option| option + 1)
    }

    #[must_use]
    pub fn attributes_file_argument(&self, argv: &[String]) -> Option<usize> {
        self.attributes_file.as_ref()?;
        argv.windows(2)
            .position(|pair| pair[0] == "-c" && pair[1] == "core.attributesFile=")
            .map(|option| option + 1)
    }
}

impl GitBlobComparison {
    /// Git subcommand and the single record to seed the comparison index.
    /// The adapter appends a NUL when feeding this record to Git.
    #[must_use]
    pub fn index_info(&self, argv: &[String]) -> Option<(usize, String)> {
        let command = argv.iter().position(|arg| arg == "-C")? + 2;
        let [.., separator, operand] = argv else {
            return None;
        };
        if argv.get(command)? != "diff"
            || separator != "--"
            || operand.is_empty()
            || operand.contains('\0')
            || !matches!(self.head_object.len(), 40 | 64)
            || !self
                .head_object
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit())
        {
            return None;
        }
        let mode = if self.head_executable {
            "100755"
        } else {
            "100644"
        };
        Some((command, format!("{mode} {}\t{operand}", self.head_object)))
    }
}

/// A command to run on a host: an argv, never a shell line, so nothing in an
/// argument is interpreted. The adapter quotes per the host's OS family.
#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "atomic input, live connection, trusted launch and PATH forwarding are independent request options"
)]
pub struct ExecRequest {
    pub argv: Vec<String>,
    /// Filesystem conditions that must hold immediately before dispatch.
    pub pins: Vec<PathPin>,
    /// Dispatch conditions that the command itself may change.
    pub dispatch_pins: Vec<PathPin>,
    /// Bytes of output kept; more is dropped and reported as truncated.
    pub max_output: usize,
    pub stdout_limit: OutputLimit,
    /// Bytes of stderr kept. Excess is drained without stopping the command.
    pub max_stderr: usize,
    /// Optional raw bytes to write before sending EOF.
    pub stdin: Option<Vec<u8>>,
    /// A cancelled or truncated transfer must not deliver a shorter stdin.
    pub atomic_stdin: bool,
    /// Verified Git policy for a read-only command.
    pub git_snapshot: Option<GitReadSnapshot>,
    /// Run an index-only Git update against a temporary sibling of this index.
    /// The adapter owns the live index lock while checking the dispatch pins
    /// and publishes the temporary index only if the pins still hold.
    pub git_index_transaction: Option<GitIndexTransaction>,
    /// The call is stopped and reported [`ExecError::TimedOut`] after this.
    pub timeout: std::time::Duration,
    /// Variables set for the command.
    pub env: Vec<(String, String)>,
    /// Inherited variables the command must not see: a name, or a prefix
    /// ending in `*`. A host adapter that cannot remove variables (an SSH
    /// exec channel) must refuse a request that needs it or say so.
    pub env_remove: Vec<String>,
    /// Run only over a connection that is already open: a saved host is
    /// never logged in to for this request, and fails `Unreachable` instead.
    /// For lookups nobody asked for, such as a tree row's avatar, so nothing
    /// happens on a host by itself.
    pub live_only: bool,
    /// The install path's launchers: a remote command goes through the absolute `/bin/sh` and
    /// `/usr/bin/env`, not the names an account's `PATH` resolves. Every other request keeps the
    /// wrapper it always had, so a host that finds them through `PATH` is served as before.
    pub trusted_launch: bool,
    /// The account's own `PATH` is handed to the command as the plain data word
    /// [`FORWARD_PATH_WORD`] stands for, never as the command's `PATH`.
    pub forward_path: bool,
}

/// The argv word of a request with `forward_path`: the adapter replaces it with
/// `TAUMINUS_OLDPATH=<the account's PATH>`, one word, quoted so that spaces and glob characters
/// survive.
pub const FORWARD_PATH_WORD: &str = "TAUMINUS_OLDPATH=<the account's PATH>";

/// The word [`FORWARD_PATH_WORD`] stands for, with `path` as the account's `PATH`.
#[must_use]
pub fn forwarded_path_word(path: &std::ffi::OsStr) -> String {
    format!("TAUMINUS_OLDPATH={}", path.to_string_lossy())
}

impl ExecRequest {
    /// With the default cap ([`EXEC_OUTPUT`]) and deadline ([`EXEC_TIMEOUT`]).
    #[must_use]
    pub fn new(argv: Vec<String>) -> Self {
        Self {
            argv,
            pins: Vec::new(),
            dispatch_pins: Vec::new(),
            max_output: EXEC_OUTPUT,
            stdout_limit: OutputLimit::Stop,
            max_stderr: 0,
            stdin: None,
            atomic_stdin: false,
            git_snapshot: None,
            git_index_transaction: None,
            timeout: EXEC_TIMEOUT,
            env: Vec::new(),
            env_remove: Vec::new(),
            live_only: false,
            trusted_launch: false,
            forward_path: false,
        }
    }

    /// For a mixed unstage, split the exact removals from the restorations.
    /// The producer writes all removal records first, across all path batches.
    #[must_use]
    pub fn mixed_index_removal_bytes(&self) -> Option<usize> {
        let input = self.stdin.as_deref()?;
        let removed: usize = input
            .split_inclusive(|b| *b == 0)
            .take_while(|record| record.starts_with(b"0 "))
            .map(<[u8]>::len)
            .sum();
        (removed > 0 && removed < input.len()).then_some(removed)
    }

    #[must_use]
    pub fn limited(mut self, max_output: usize, timeout: std::time::Duration) -> Self {
        self.max_output = max_output;
        self.timeout = timeout;
        self
    }
    #[must_use]
    pub fn drain_stdout(mut self) -> Self {
        self.stdout_limit = OutputLimit::Drain;
        self
    }

    #[must_use]
    pub fn with_stderr(mut self, max_stderr: usize) -> Self {
        self.max_stderr = max_stderr;
        self
    }

    #[must_use]
    pub fn with_stdin(mut self, stdin: Vec<u8>) -> Self {
        self.stdin = Some(stdin);
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecOutput {
    /// `None` when the command ended without a status, such as by a signal.
    pub code: Option<i32>,
    /// Repository pin verification after the command finished.
    pub post_pin_error: Option<ExecError>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// Output past the cap was dropped.
    pub truncated: bool,
    /// The adapter interrupted the running command to enforce the cap.
    pub stopped_at_cap: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ExecError {
    #[error("{0}")]
    ScopeChanged(String),
    #[error("{0}")]
    Unresolved(String),
    #[error("the host could not be reached: {0}")]
    Unreachable(String),
    /// The program is not installed, or could not start.
    #[error("could not start the command: {0}")]
    Spawn(String),
    #[error("the command did not finish in time")]
    TimedOut,
    #[error("the command was cancelled")]
    Cancelled,
}

/// An execution lease pinned to the same machine or SSH connection.
pub trait BoundHostExec: Send + Sync + 'static {
    /// Host environment fallback for Git versions without the global config path query.
    fn default_git_ignore(&self) -> BoxFuture<'_, Result<Option<String>, ExecError>> {
        Box::pin(async { Ok(None) })
    }

    /// A receiver that becomes true after the peer closes an unresolved exec
    /// channel or its connection ends.
    fn pending_resolution(&self) -> Option<watch::Receiver<bool>> {
        None
    }

    fn dir_identity<'a>(
        &'a self,
        _path: &'a str,
    ) -> BoxFuture<'a, Result<Option<DirIdentity>, ExecError>> {
        Box::pin(async { Ok(None) })
    }

    fn inspect_file<'a>(
        &'a self,
        _path: &'a str,
    ) -> BoxFuture<'a, Result<Option<PinnedFile>, ExecError>> {
        Box::pin(async { Ok(None) })
    }

    fn path_absent<'a>(&'a self, _path: &'a str) -> BoxFuture<'a, Result<bool, ExecError>> {
        Box::pin(async { Ok(false) })
    }

    fn run_cancellable(
        &self,
        request: ExecRequest,
        cancel: Option<watch::Receiver<bool>>,
    ) -> BoxFuture<'_, Result<ExecOutput, ExecError>>;

    fn run(&self, request: ExecRequest) -> BoxFuture<'_, Result<ExecOutput, ExecError>> {
        self.run_cancellable(request, None)
    }
}

/// Resolves on a cancellation signal or when its owner disappears.
pub async fn exec_cancelled(cancel: Option<watch::Receiver<bool>>) {
    if let Some(mut cancel) = cancel {
        let _ = cancel.wait_for(|value| *value).await;
    } else {
        std::future::pending::<()>().await;
    }
}

/// Runs an argv on a host with bounded output: a local process for This
/// computer, an SSH exec channel for a saved host (ADR 0043). This is the
/// narrow form the Projects use case needs; later users extend it.
/// Where a streaming call hands its output.
pub type ExecSink<'a> = &'a (dyn Fn(&[u8]) + Send + Sync);

/// Asks a running call to stop: the value turns `true` once. A dropped sender never stops it.
pub type StopSignal = watch::Receiver<bool>;

/// The caller's last word before a command is sent. The adapter awaits it once the program can
/// start (an SSH channel is open, a local permit is held) and sends the command in the very next
/// statement, with nothing awaited in between. `false` means send nothing and release the
/// channel or permit: the call ends as [`Run::NotSent`]. Whatever the caller decided on is read
/// inside this future, so a stop or a policy change that came while the adapter waited for a
/// channel or a permit is seen here.
pub type Dispatch = Arc<dyn Fn() -> BoxFuture<'static, bool> + Send + Sync>;

/// A [`Dispatch`] that always allows the send, for a caller that has nothing to re-check.
#[must_use]
pub fn dispatch_always() -> Dispatch {
    Arc::new(|| Box::pin(async { true }))
}

/// How a stoppable call ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Run {
    Finished(ExecOutput),
    /// The [`Dispatch`] check said no at the last moment. Nothing was sent or started.
    NotSent,
    /// The call was stopped on request. `confirmed` is true only when the adapter knows the
    /// program and everything it started are gone. A caller that needs certainty checks again.
    Stopped {
        confirmed: bool,
    },
}

pub trait HostExec: Send + Sync + 'static {
    fn run<'a>(
        &'a self,
        host: &'a HostRef,
        request: ExecRequest,
    ) -> BoxFuture<'a, Result<ExecOutput, ExecError>>;

    fn bind<'a>(
        &'a self,
        _host: &'a HostRef,
        _live_only: bool,
    ) -> BoxFuture<'a, Result<Arc<dyn BoundHostExec>, ExecError>> {
        Box::pin(async { Err(ExecError::Spawn("host execution cannot be pinned".into())) })
    }

    fn is_live<'a>(&'a self, _host: &'a HostRef) -> BoxFuture<'a, Result<bool, ExecError>> {
        Box::pin(async { Ok(true) })
    }

    /// As [`HostExec::run_streaming`], and it ends early when `stop` turns `true`. The adapter
    /// then asks the program to end gracefully (the signal a terminal sends, so a `sudo` in front
    /// forwards it), waits a bound for it, and escalates to a kill only when `escalate` is set,
    /// which a caller never sets for a program started through `sudo`. An adapter that cannot
    /// do that drops the call and reports the stop unconfirmed. `dispatch` is awaited at the
    /// last moment before the command is sent (see [`Dispatch`]).
    fn run_stoppable<'a>(
        &'a self,
        host: &'a HostRef,
        request: ExecRequest,
        sink: ExecSink<'a>,
        stop: StopSignal,
        escalate: bool,
        dispatch: Dispatch,
    ) -> BoxFuture<'a, Result<Run, ExecError>> {
        let _ = escalate;
        Box::pin(async move {
            // This default cannot split the open from the send, so it checks once before the call.
            if !dispatch().await {
                return Ok(Run::NotSent);
            }
            let mut stop = stop;
            let stopped = async {
                if stop.wait_for(|asked| *asked).await.is_err() {
                    std::future::pending::<()>().await;
                }
            };
            tokio::select! {
                biased;
                () = stopped => Ok(Run::Stopped { confirmed: false }),
                done = self.run_streaming(host, request, sink) => done.map(Run::Finished),
            }
        })
    }

    /// As [`HostExec::run`], handing the output to `sink` as it arrives. The sink gets every
    /// byte and the result keeps none (`stdout` is empty): `max_output` does not apply, so
    /// the sink bounds what it holds, and the deadline still ends the call. An adapter that
    /// cannot stream runs the call whole, with the cap it has, and gives the sink its output
    /// once at the end.
    fn run_streaming<'a>(
        &'a self,
        host: &'a HostRef,
        request: ExecRequest,
        sink: ExecSink<'a>,
    ) -> BoxFuture<'a, Result<ExecOutput, ExecError>> {
        Box::pin(async move {
            let mut output = self.run(host, request).await?;
            sink(&output.stdout);
            output.stdout.clear();
            Ok(output)
        })
    }
}

/// Why a folder cannot be used as a project, with the cause the view shows.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum FolderProblem {
    #[error("the folder does not exist")]
    Missing,
    #[error("the path is not a folder")]
    NotADirectory,
    #[error("the folder cannot be read: {0}")]
    Unreadable(String),
    #[error("the host could not be asked: {0}")]
    Unreachable(String),
    /// The host, or a slow file system, did not answer in time. Asking
    /// again may work; the host may well be connected.
    #[error("the host did not answer in time")]
    TimedOut,
}

/// Looks at folders on a host. Read-only: nothing is created or changed.
pub trait HostFolders: Send + Sync + 'static {
    /// Discovers the family without authenticating or dialing a saved host.
    /// Adapters without a live-lease implementation refuse saved hosts.
    fn family_live<'a>(
        &'a self,
        host: &'a HostRef,
    ) -> BoxFuture<'a, Result<tauminus_domain::OsFamily, FolderProblem>> {
        match host {
            HostRef::Local => self.family(host),
            HostRef::Saved(_) => {
                Box::pin(async { Err(FolderProblem::Unreachable("not connected".to_owned())) })
            }
        }
    }

    /// How the host writes paths.
    fn family<'a>(
        &'a self,
        host: &'a HostRef,
    ) -> BoxFuture<'a, Result<tauminus_domain::OsFamily, FolderProblem>>;
    /// `Ok` when `path` is a folder the account can list.
    fn probe<'a>(
        &'a self,
        host: &'a HostRef,
        path: &'a tauminus_domain::HostPath,
    ) -> BoxFuture<'a, Result<(), FolderProblem>>;
    /// The account's home folder, where browsing starts.
    fn home<'a>(
        &'a self,
        host: &'a HostRef,
    ) -> BoxFuture<'a, Result<tauminus_domain::HostPath, FolderProblem>>;
    /// The folders directly inside `path`, one call per opened folder. At
    /// most [`MAX_SCAN`] entries are read; files are left out.
    fn list<'a>(
        &'a self,
        host: &'a HostRef,
        path: &'a tauminus_domain::HostPath,
    ) -> BoxFuture<'a, Result<FolderScan, FolderProblem>>;
}

/// Entries one [`HostFolders::list`] call reads at most, files included. A
/// folder with more is reported incomplete. Bounds memory and host time (E5).
pub const MAX_SCAN: usize = 100_000;

/// The folders found inside one folder, unsorted, as the host named them.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FolderScan {
    pub folders: Vec<SubFolder>,
    /// `false` when the host held more than [`MAX_SCAN`] entries, so
    /// folders may be missing.
    pub complete: bool,
    /// Symbolic links left unfollowed past the adapter's cap: some of them
    /// may lead to folders that are not listed.
    pub links_skipped: usize,
}

/// One folder inside a listed folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubFolder {
    /// The name as text. Host-written: hostile input (X7).
    pub name: String,
    /// `false` when the host's bytes were not valid text and `name` holds a
    /// replacement character, so joining it would name a different folder.
    pub exact_name: bool,
    /// A symbolic link that resolves to a folder.
    pub link: bool,
    /// Why the account cannot open it, when the host's own answer says so up
    /// front (the operating system on This computer). Such a folder is shown
    /// locked and is not picked or opened.
    pub denied: Option<String>,
    /// Why it probably cannot be opened, from the mode bits alone. A hint:
    /// an ACL or a group the account has that was not read can grant what the
    /// bits do not, so the row stays usable and the live check decides.
    pub likely_denied: Option<String>,
}

impl SubFolder {
    #[must_use]
    pub fn named(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            exact_name: true,
            link: false,
            denied: None,
            likely_denied: None,
        }
    }
}

/// An agent CLI preflight found on a host (4.5-R3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundAgent {
    /// The executable as the host names it, such as `/usr/local/bin/claude`.
    pub executable: String,
    pub version: Option<String>,
}

/// Why the host's agent CLIs could not be read.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("the agent CLIs of this host could not be checked: {0}")]
pub struct InventoryError(pub String);

/// The agent CLIs found on each host, from preflight (4.5-R3, 9.1-R2).
/// `None` means checked and not installed.
pub trait AgentInventory: Send + Sync + 'static {
    /// What the last check found. O(1), no host round trip.
    fn find<'a>(
        &'a self,
        host: &'a HostRef,
        cli: tauminus_domain::agent_launch::AgentCli,
    ) -> BoxFuture<'a, Result<Option<FoundAgent>, InventoryError>>;
    /// Checks this one agent on the host again and stores the result.
    fn refresh<'a>(
        &'a self,
        host: &'a HostRef,
        cli: tauminus_domain::agent_launch::AgentCli,
    ) -> BoxFuture<'a, Result<Option<FoundAgent>, InventoryError>>;
}

/// Metadata for a single path, returned by [`ProjectFs::stat`] and [`ProjectFs::lstat`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsStat {
    pub entry: RemoteEntry,
    /// File length when the filesystem actually reported it.
    pub known_size: Option<u64>,
    /// Hard-link count when reported by the OS (Unix local FS); a target with
    /// more than one hard link returns [`FsError::CannotReplace`] on replace.
    pub hard_links: Option<u64>,
}

/// Distinct errors returned by [`ProjectFs`] and [`HostFs`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum FsError {
    #[error("path escapes the project root")]
    EscapesRoot,
    #[error("not found: {0}")]
    NotFound(String),
    #[error("permission denied: {0}")]
    PermissionDenied(String),
    #[error("already exists: {0}")]
    AlreadyExists(String),
    #[error("not a directory: {0}")]
    NotADirectory(String),
    #[error("not a regular file: {0}")]
    NotAFile(String),
    /// The transport or filesystem cannot replace the destination atomically
    /// without removing it first or changing ownership, access restrictions,
    /// or hard links.
    #[error("cannot replace {path}: {reason}")]
    CannotReplace { path: String, reason: String },
    #[error("the directory has more than {0} entries")]
    TooManyEntries(usize),
    #[error("the host is not connected: {0}")]
    Disconnected(String),
    #[error("cross-device rename required")]
    CrossDevice,
    #[error("{0}")]
    Unsupported(String),
    /// Extra detail for a filesystem error whose variant has no message field.
    #[error("{primary}{detail}")]
    WithContext {
        #[source]
        primary: Box<Self>,
        detail: String,
    },
    #[error("{0}")]
    Io(String),
    /// The save's last check, made by the stage as it was about to rename,
    /// refused: the reason the host no longer allows it. The stage has
    /// removed its file and replaced nothing.
    #[error("{0}")]
    NotAdmitted(String),
}

/// The last check of an automatic save: the stage asks it right before it
/// sends the rename, with nothing awaited between. `Err` carries the reason
/// the host no longer allows the save.
pub type Admission = Box<dyn FnOnce() -> Result<(), String> + Send>;

/// Destination metadata used to select the staged file's permissions.
#[derive(Debug, Clone, Copy)]
pub struct PublishTarget {
    pub kind: EntryKind,
    /// Ordinary Unix permission bits for a regular file, when available.
    pub mode: Option<u32>,
}

/// Unified host filesystem port implemented by the local filesystem adapter
/// (`tauminus-pty`) and the SFTP adapter (`tauminus-ssh`).
///
/// One shared contract test suite runs against both implementations (ADR 0041,
/// ADR 0010). Cleanup is available only through an owned staged file.
pub trait ProjectFs: Send + Sync + 'static {
    /// Whether this filesystem session can still be reused.
    fn is_open(&self) -> bool {
        true
    }
    /// Resolves when a filesystem session can no longer be reused.
    fn closed(&self) -> BoxFuture<'static, ()> {
        Box::pin(std::future::pending())
    }

    /// Opens a project root for one operation. Local adapters hold a directory
    /// handle; remote adapters enforce confinement to the resolved root per call.
    fn bind_root(self: Arc<Self>, root: &str)
    -> BoxFuture<'_, Result<Arc<dyn ProjectFs>, FsError>>;
    /// How this host spells and compares paths.
    fn family(&self) -> tauminus_domain::OsFamily;
    /// Resolves `path` to its canonical absolute path (`canonicalize` locally,
    /// `realpath` on SFTP).
    fn canonicalize<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<String, FsError>>;
    /// Follows symbolic links.
    fn stat<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<FsStat, FsError>>;
    /// Does not follow symbolic links.
    fn lstat<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<FsStat, FsError>>;
    /// Lists a directory without `.` and `..`, capped at 100 000 entries and
    /// 32 MiB of names (ADR 0010). Entries whose metadata cannot be read due
    /// to missing permissions are returned as [`EntryKind::NoAccess`].
    fn list<'a>(&'a self, dir: &'a str) -> BoxFuture<'a, Result<Vec<RemoteEntry>, FsError>>;
    /// Opens a regular file for handle-relative metadata and reads.
    fn open_read<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<Box<dyn ProjectReadHandle>, FsError>>;
    /// Checks write permission on an existing file by opening it for write
    /// without truncation and closing it (ADR 0041 step 2).
    fn probe_writable<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<(), FsError>>;
    /// Exclusively creates a private stage, writes and flushes its contents,
    /// applies the requested permissions, and returns the owned stage.
    fn write_staged<'a>(
        &'a self,
        staged_path: &'a str,
        data: &'a [u8],
        mode: Option<u32>,
    ) -> BoxFuture<'a, Result<Box<dyn ProjectStage>, FsError>>;
    /// Streams the source into an exclusively created private stage and
    /// returns its owned handle after flushing and applying permissions.
    fn copy_to_staged<'a>(
        &'a self,
        from: &'a str,
        staged_to: &'a str,
        mode: Option<u32>,
    ) -> BoxFuture<'a, Result<Box<dyn ProjectStage>, FsError>>;
    /// Renames `from` to `to`, failing with [`FsError::AlreadyExists`] if `to`
    /// already exists.
    fn rename_no_replace<'a>(
        &'a self,
        from: &'a str,
        to: &'a str,
    ) -> BoxFuture<'a, Result<(), FsError>>;
    /// Atomically renames `from` onto `to`, replacing an existing file only
    /// when the transport supports atomic replace without deleting `to` first
    /// (`posix-rename@openssh.com` on SFTP, `rename` locally), owner/group ids
    /// match, and a local regular-file target has at most one hard link.
    /// Otherwise returns [`FsError::CannotReplace`] with `to` untouched.
    fn rename_replace<'a>(
        &'a self,
        from: &'a str,
        to: &'a str,
    ) -> BoxFuture<'a, Result<(), FsError>>;
    /// Creates a single new directory, failing with [`FsError::AlreadyExists`]
    /// if it already exists.
    fn mkdir<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<(), FsError>>;
    /// Creates a single new empty regular file with `O_CREAT | O_EXCL`,
    /// failing with [`FsError::AlreadyExists`] if it already exists.
    fn create_empty_file<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<(), FsError>>;
}

/// An owned stage that verifies its identity before publication or cleanup.
/// Dropping an unpublished stage attempts to clean it up.
pub trait ProjectStage: Send + Sync + 'static {
    fn stat(&self) -> &FsStat;
    /// Replace an existing destination if it still meets the publication policy.
    fn publish_replace(
        self: Box<Self>,
        to: &str,
        expected: PublishTarget,
    ) -> BoxFuture<'static, Result<(), FsError>> {
        self.publish_replace_if(to, expected, None)
    }
    /// [`Self::publish_replace`], asking `admit` after every other check and
    /// right before the rename is sent. A refusal removes the staged file and
    /// fails with [`FsError::NotAdmitted`].
    fn publish_replace_if(
        self: Box<Self>,
        to: &str,
        expected: PublishTarget,
        admit: Option<Admission>,
    ) -> BoxFuture<'static, Result<(), FsError>>;
    /// Publish only if the destination is absent.
    fn publish_no_replace(self: Box<Self>, to: &str) -> BoxFuture<'static, Result<(), FsError>>;
    fn discard(self: Box<Self>) -> BoxFuture<'static, Result<(), FsError>>;
}

/// One open file, used for both policy checks and the resulting content.
pub trait ProjectReadHandle: Send + Sync + 'static {
    fn stat(&self) -> BoxFuture<'_, Result<FsStat, FsError>>;
    fn read_at(&self, offset: u64, len: u64) -> BoxFuture<'_, Result<Vec<u8>, FsError>>;
    fn close(self: Box<Self>) -> BoxFuture<'static, Result<(), FsError>> {
        Box::pin(async move {
            drop(self);
            Ok(())
        })
    }
}

/// Resolves a [`HostRef`] to its [`ProjectFs`] handle (local filesystem for
/// This computer, cached SFTP session on the shared connection for saved hosts).
pub trait HostFs: Send + Sync + 'static {
    fn open<'a>(&'a self, host: &'a HostRef) -> BoxFuture<'a, Result<Arc<dyn ProjectFs>, FsError>>;

    /// A view may reuse an authenticated lease, never create one silently.
    fn open_live<'a>(
        &'a self,
        host: &'a HostRef,
    ) -> BoxFuture<'a, Result<Arc<dyn ProjectFs>, FsError>> {
        match host {
            HostRef::Local => self.open(host),
            HostRef::Saved(_) => Box::pin(async {
                Err(FsError::Disconnected(
                    "Listing needs a connection. Reconnect to continue.".into(),
                ))
            }),
        }
    }
}

/// Decoded editor text returned by [`FileCodec`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedFileText {
    pub text: String,
    pub encoding: tauminus_domain::project_files::FileEncoding,
    pub bom: bool,
}

/// Strict file encoding/decoding port backed by `tauminus-charset` so
/// `encoding_rs` stays confined to that adapter crate (`deny.toml`).
pub trait FileCodec: Send + Sync + 'static {
    fn decode(
        &self,
        bytes: &[u8],
        forced: Option<tauminus_domain::project_files::FileEncoding>,
    ) -> Result<DecodedFileText, String>;

    fn encode(
        &self,
        text: &str,
        encoding: tauminus_domain::project_files::FileEncoding,
        bom: bool,
    ) -> Result<Vec<u8>, String>;
}

/// Why the hook journal of a host could not be read (ADR 0037).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum EventSourceError {
    #[error("the host is not connected")]
    NotConnected,
    /// `journal.lock` stayed held on the host past its wait; a later try
    /// can succeed.
    #[error("the journal on the host is busy")]
    Busy,
    /// A journal file or folder is a link, another user's, or open to
    /// others, or the helper is missing.
    #[error("the journal on the host was refused: {0}")]
    Refused(String),
    #[error("the journal stream failed: {0}")]
    Failed(String),
}

/// The bytes of a host's hook journal as `tauminus-guard journal` prints
/// them: a start line, then the journal from the position asked for.
pub trait JournalStream: Send + 'static {
    /// The next bytes, `Ok(None)` once the stream ended (the link dropped).
    /// The reader asks only when its channel has room, so a slow consumer
    /// holds this stream back and never a hook on the host.
    fn next(&mut self) -> BoxFuture<'_, Result<Option<Vec<u8>>, EventSourceError>>;
}

/// The hook journal of each host (ADR 0037, D47): one stream per host over
/// one exec channel, from the reader's stored position.
pub trait AgentEventSource: Send + Sync + 'static {
    /// `from` is the stored position, `None` to read from the start.
    fn open<'a>(
        &'a self,
        host: &'a HostRef,
        from: Option<tauminus_domain::agent_journal::Position>,
    ) -> BoxFuture<'a, Result<Box<dyn JournalStream>, EventSourceError>>;
}

/// Where the guard helper (`tauminus-guard`) is on a host, when the app
/// knows. The helper writes the hook journal and streams it, so the launch
/// plans a status hook and a journal reader starts only where this answers.
pub trait HelperLocator: Send + Sync + 'static {
    /// The absolute path of the helper on `host`, `None` when none is known to
    /// be installed there.
    fn path<'a>(&'a self, host: &'a HostRef) -> BoxFuture<'a, Option<String>>;
}

/// An agent's pane, as a process check names it: the session and the pane
/// with the pid its process had at launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessTarget {
    pub key: tauminus_domain::SessionKey,
    pub pane: tauminus_domain::LaunchPane,
}

/// What a process check found for one pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessVerdict {
    /// The pane is there and runs the process it had at launch.
    Running,
    /// The process is gone: the pane or its session ended, a new process runs
    /// in the pane (`respawn-pane`), or the host's server restarted. `code`
    /// and `signal` are what the host kept of its end, which is something only
    /// where dead panes are kept (`remain-on-exit`, never set by the app).
    Ended {
        code: Option<i32>,
        signal: Option<i32>,
    },
}

/// Whether the processes of agents still run, one answer per target, from the
/// host itself over a verified link. An error is a host that could not be
/// asked, which is no evidence.
pub trait ProcessCheck: Send + Sync + 'static {
    /// One check of every `targets` of `host`, which are all on that host.
    fn check<'a>(
        &'a self,
        host: &'a HostRef,
        targets: &'a [ProcessTarget],
    ) -> BoxFuture<'a, Result<Vec<(tauminus_domain::SessionKey, ProcessVerdict)>, AgentRuntimeError>>;
}

/// What the journal reader passes on, in journal order, through a channel
/// bounded at [`tauminus_domain::agent_journal::EVIDENCE_CAPACITY`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JournalItem {
    /// A hook event of a watched agent, and the position after its line.
    Evidence {
        agent: tauminus_domain::agent_launch::LaunchToken,
        evidence: Evidence,
        position: tauminus_domain::agent_journal::Position,
        /// How many verified restarts of the journal the reader had passed when
        /// it decoded this line: a row that applied it is past those restarts.
        restart: u64,
    },
    /// Numbers were skipped before this agent's next line: evidence was
    /// lost. The session is stale, with the gap named, until that next line
    /// arrives as the following [`JournalItem::Evidence`].
    Gap {
        agent: tauminus_domain::agent_launch::LaunchToken,
        last: u64,
        next: u64,
    },
    /// The journal is read again from the start: per-agent numbers may
    /// restart, and the host's sessions are stale until their next event. `restart`
    /// is the count of verified restarts this one made, which a row compares with
    /// the restarts its applied lines were decoded after: a row whose lines
    /// followed this restart is already past it.
    Restarted { restart: u64 },
    /// Every line since the stored position is read, and with it each
    /// session's last state (4.6-R11): what follows is new.
    CaughtUp {
        position: tauminus_domain::agent_journal::Position,
    },
}

/// What the journal reader passed for one launch before the launch was watched,
/// kept in order and given to the row when it exists
/// ([`crate::agents::AgentSessions::replay`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Replay {
    /// A line, and how many restarts of the journal had been passed when it was
    /// decoded.
    Evidence(Evidence, u64),
    /// The verified restart of the journal that is number `.0`: the numbers of
    /// what followed are a new baseline.
    Restarted(u64),
    /// Events of this launch were dropped to a cap before this point.
    Gap,
}

/// Why the runtime could not start or reach an agent session.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum AgentRuntimeError {
    /// No runtime can start agent sessions in this build or on this host.
    #[error("agent sessions cannot be started here: {0}")]
    Unavailable(String),
    /// The runtime holds no session with this key any more.
    #[error("the runtime holds no such session")]
    NotFound,
    #[error("the agent session could not be started: {0}")]
    Failed(String),
    /// The request reached the host and what came of it is not known: the
    /// session may exist. Not [`AgentRuntimeError::Unavailable`], which says
    /// nothing was done.
    #[error("the agent session may exist on the host: {0}")]
    MayExist(String),
    /// The host has as many unconfirmed starts as the runtime keeps, so no
    /// start is sent: nothing was done. Not [`AgentRuntimeError::MayExist`],
    /// which is about this start.
    #[error("too many agent starts on this host are unconfirmed: {0}")]
    Full(String),
}

/// A session an unconfirmed start made, found by its own token: what the use
/// case needs to list it as a row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reconciled {
    pub cli: tauminus_domain::agent_launch::AgentCli,
    pub folder: Option<String>,
    /// The project of the start that made the session, as that start gave it.
    pub project: Option<tauminus_domain::ProjectId>,
    pub started: AgentStarted,
}

/// A saved host link for an agent launch. Reconnects keep the channel;
/// removing and restoring the host creates a different one, even for the same ID.
#[derive(Debug, Clone)]
pub struct AgentLink(pub watch::Receiver<()>);

impl AgentLink {
    #[must_use]
    pub fn retired(&self) -> bool {
        self.0.has_changed().is_err()
    }
}

impl PartialEq for AgentLink {
    fn eq(&self, other: &Self) -> bool {
        self.0.same_channel(&other.0)
    }
}

impl Eq for AgentLink {}

/// What to start: one agent CLI in a new runtime session (spec 9.1-R1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentStart {
    pub host: HostRef,
    /// The saved link this request was made on, when managed by the host monitor.
    pub link: Option<AgentLink>,
    pub cli: tauminus_domain::agent_launch::AgentCli,
    /// The user's arguments, as words. The adapter plans the launch and
    /// refuses arguments that turn approvals off (27-R7).
    pub args: Vec<String>,
    /// The folder the agent starts in, in the host's spelling.
    pub folder: Option<String>,
    /// The executable of a custom command; ignored for the others.
    pub executable: Option<String>,
    /// The conversation to resume (1-R15), `None` for a new one.
    pub resume: Option<tauminus_domain::AgentRef>,
    /// The project the start is for. The runtime does not use it to launch or
    /// to match a retry: it keeps it with an unconfirmed start so the row of a
    /// session found later ([`Reconciled`]) is still the project's.
    pub project: Option<tauminus_domain::ProjectId>,
}

/// A started agent session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentStarted {
    /// The new runtime session: the record's identity.
    pub key: tauminus_domain::SessionKey,
    /// The launch's key, as `TAUMINUS_AGENT`: the journal names the launch
    /// by it.
    pub agent: tauminus_domain::agent_launch::LaunchToken,
    /// The agent's conversation reference, when the launch gave the
    /// conversation an id of its own (Claude Code, `--session-id`): what a
    /// resume names. `None` for an agent whose reference cannot be known at
    /// launch.
    pub conversation: Option<tauminus_domain::AgentRef>,
    /// The pane the agent runs in and the pid of its process, `None` when the
    /// host could not say or could not verify the pane. A cancel goes to this
    /// pane and no other, and only while the pane's process is that pid: the
    /// session's active pane may
    /// be another window's.
    pub pane: Option<tauminus_domain::LaunchPane>,
}

/// Starts agent CLIs in runtime sessions and reaches them by key (ADR 0044).
/// It has no way to end a session on purpose: a start that is in doubt is
/// listed or retried, never ended, since the user may have attached the
/// session it may have made.
/// The adapter plans the launch (`tauminus-agents`), makes the session on an
/// exec channel, which never asks for agent forwarding, and puts no vault
/// secret in the environment (27-R8). A session that attaches later does so
/// flagged as an agent's ([`crate::AttachRequest::agent`]).
pub trait AgentRuntime: Send + Sync + 'static {
    fn start<'a>(
        &'a self,
        start: &'a AgentStart,
    ) -> BoxFuture<'a, Result<AgentStarted, AgentRuntimeError>>;

    /// Sends the agent CLI's own cancel key to the session: the user asked
    /// to stop the turn. Not a send the gate checks: the user gave it for
    /// this session. `cli` is the agent the record names, `None` for a
    /// session found without a launch of Tauminus. `launch` is the record's
    /// launch key: the key goes only to a pane that carries it, with the id
    /// and pid `pane` holds, so a record without one sends nothing.
    fn cancel<'a>(
        &'a self,
        key: &'a tauminus_domain::SessionKey,
        cli: Option<tauminus_domain::agent_launch::AgentCli>,
        pane: Option<tauminus_domain::LaunchPane>,
        launch: Option<&'a tauminus_domain::agent_launch::LaunchToken>,
    ) -> BoxFuture<'a, Result<(), AgentRuntimeError>>;

    /// Settles the oldest unconfirmed start of `host` by its own token, for
    /// a start that found the host full ([`AgentRuntimeError::Full`]).
    /// `Ok(Some)` is a session such a start made and nothing lists: the caller
    /// records it as a row. It is never ended, since the user may have found
    /// it through the host's sessions and attached it. A start that made no
    /// session is dropped and the next is tried. `Ok(None)` is none left, and
    /// an error is a host that cannot be asked, with the entry kept.
    fn reconcile_one<'a>(
        &'a self,
        host: &'a HostRef,
    ) -> BoxFuture<'a, Result<Option<Reconciled>, AgentRuntimeError>>;

    /// A link of the host was removed. Forget its pending attempts while
    /// preserving attempts on a live replacement link with the same host ID.
    fn host_removed(&self, host: &HostRef);

    /// The pane the session's agent runs in, asked of the host when a start
    /// could not say: the one pane of the session that carries `launch`, the
    /// launch key the start tagged its pane with, with the pid of the process
    /// in it. `None` when no pane does (the agent's pane ended and a shell is
    /// what is left) or when `launch` is `None`. The binding of a cancel is the
    /// server's identity, the pane's id and the pane's pid; the tag defends
    /// against mistakes only, since the launch key is in the session's
    /// environment. A cancel is never sent to "the active pane" or to "the
    /// only pane".
    fn locate_pane<'a>(
        &'a self,
        key: &'a tauminus_domain::SessionKey,
        launch: Option<&'a tauminus_domain::agent_launch::LaunchToken>,
    ) -> BoxFuture<'a, Result<Option<tauminus_domain::LaunchPane>, AgentRuntimeError>>;
}

/// A key an agent CLI stops its turn on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelKey {
    Escape,
    CtrlC,
}

impl CancelKey {
    /// The name tmux's `send-keys` knows the key by.
    #[must_use]
    pub const fn tmux_name(self) -> &'static str {
        match self {
            Self::Escape => "Escape",
            Self::CtrlC => "C-c",
        }
    }
}

/// One agent launch for tmux on a saved host. The planner already checked
/// the arguments, and the host side checks the shape again before it sends
/// anything: it is the one that puts the words on a command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentTmuxStart {
    /// The name of the new tmux session. Never a way to find it again.
    pub name: tauminus_domain::SessionName,
    /// The folder the session starts in, in the host's spelling.
    pub folder: Option<String>,
    /// `TAUMINUS_SESSION`: the session's own token, also how a lost reply is
    /// found again.
    pub session: tauminus_domain::agent_launch::LaunchToken,
    /// `TAUMINUS_AGENT`: the launch's key in the journal.
    pub agent: tauminus_domain::agent_launch::LaunchToken,
    /// `TAUMINUS_AGENT_CLI`: which agent CLI the session runs, by its closed id,
    /// so a later run of the app that finds the session after a restart knows
    /// it. Never text the user wrote.
    pub cli: tauminus_domain::agent_launch::AgentCli,
    /// The executable first, then its arguments, as words.
    pub argv: Vec<String>,
}

/// A tmux session the host made for an agent: the key and the creation
/// second the host's own server reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentTmuxCreated {
    pub key: tauminus_domain::SessionKey,
    pub witness: u64,
    /// The pane the new session's program runs in, with the pid of its
    /// process, once the host tagged it and read the tag back. `None` when it
    /// could not.
    pub pane: Option<tauminus_domain::LaunchPane>,
}

/// What decides whether an agent may start on a saved host, and for how long
/// that decision holds. The decision is made again for every start, at the
/// start, and a start that has not been sent when it goes stale is not sent.
pub trait AgentAdmission: Send + Sync + 'static {
    /// Decides now. `Ok` carries the fence of the decision. `Err` is the
    /// reason the host takes no agent now, such as a guard that is on; a host
    /// whose state cannot be read is refused too.
    fn admit<'a>(
        &'a self,
        host: &'a tauminus_domain::HostId,
    ) -> BoxFuture<'a, Result<AdmissionFence, AgentRuntimeError>>;
}

/// Why a command was not queued under a fence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Withheld {
    /// The saved hosts changed after the decision was read.
    Stale,
    /// The transport could not take the command at once: its send queue is
    /// full. Nothing was queued.
    Busy,
}

/// The mark of one decision of an [`AgentAdmission`].
///
/// The invariant: a command goes to the host only if no change of the saved
/// hosts came before it was queued, and the check and the queueing are one
/// step relative to every change. The list publishes a change (it becomes the
/// list in force and the revision moves) while holding `order`; a start holds
/// `order` from its check of the revision to the end of the single poll that
/// queues its command, a poll that never waits. So a guard turned on is
/// either published before the check, and the command is not queued, or after
/// the command was queued, which is a start that was admitted. No lock is held
/// across an await, and none across any I/O.
#[derive(Debug, Clone)]
pub struct AdmissionFence {
    revision: watch::Receiver<u64>,
    order: Arc<std::sync::Mutex<()>>,
}

impl AdmissionFence {
    /// A fence over `revision`, read with the decision it marks, and the
    /// `order` lock the list publishes its changes under.
    #[must_use]
    pub const fn new(revision: watch::Receiver<u64>, order: Arc<std::sync::Mutex<()>>) -> Self {
        Self { revision, order }
    }

    /// Resolves when the decision may no longer hold.
    pub async fn stale(mut self) {
        // A sender that is gone leaves nothing to decide against: stale too.
        let _ = self.revision.changed().await;
    }

    /// Queues the command `queue` builds, if the decision still holds: the
    /// check of the revision and one poll of `queue` happen under the order
    /// lock. `queue` must queue its command on that first poll and may not
    /// wait; a future that does not finish in one poll is dropped, which
    /// sends nothing (the exec future's contract), and is [`Withheld::Busy`].
    ///
    /// # Errors
    /// [`Withheld`], with nothing queued.
    pub fn enqueue<T>(&self, queue: impl std::future::Future<Output = T>) -> Result<T, Withheld> {
        let _order = self
            .order
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.revision.has_changed().unwrap_or(true) {
            return Err(Withheld::Stale);
        }
        let mut queue = std::pin::pin!(queue);
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        match queue.as_mut().poll(&mut context) {
            std::task::Poll::Ready(done) => Ok(done),
            std::task::Poll::Pending => Err(Withheld::Busy),
        }
    }
}

/// The tmux of a host, as far as agent sessions need it: start one running
/// an agent, and send a key to one by its verified key. Never attaches and
/// never opens a shell channel, so no agent forwarding is asked for.
pub trait AgentTmux: Send + Sync + 'static {
    /// Makes a detached session that runs `start.argv`.
    fn start<'a>(
        &'a self,
        host: &'a HostRef,
        link: Option<&'a AgentLink>,
        start: &'a AgentTmuxStart,
    ) -> BoxFuture<'a, Result<AgentTmuxCreated, AgentRuntimeError>>;

    /// Sends `key` to `pane` of the session `session` names, after the host's
    /// server confirmed its instance and id and that the pane is still in it.
    /// [`AgentRuntimeError::NotFound`] when the session or the pane is gone or
    /// another server holds that id: nothing is sent. Without a pane nothing is
    /// sent either, since the session's active pane may be another's, and the
    /// server sends only to a pane with that id and pid that carries the
    /// `launch` key the start tagged it with.
    fn send_key<'a>(
        &'a self,
        session: &'a tauminus_domain::SessionKey,
        pane: Option<tauminus_domain::LaunchPane>,
        key: CancelKey,
        launch: &'a tauminus_domain::agent_launch::LaunchToken,
    ) -> BoxFuture<'a, Result<(), AgentRuntimeError>>;

    /// Looks, on the verified path, for the session a start made with
    /// `session` as its `TAUMINUS_SESSION`, whatever its name is now. `Some`
    /// is that session, alive; `None` is a host that listed its sessions and
    /// none carries the token; an error is a host that could not be asked,
    /// which settles nothing. The pane of a session found is the one that
    /// carries `agent`, the start's launch key.
    fn find<'a>(
        &'a self,
        host: &'a HostRef,
        link: Option<&'a AgentLink>,
        session: &'a tauminus_domain::agent_launch::LaunchToken,
        agent: &'a tauminus_domain::agent_launch::LaunchToken,
    ) -> BoxFuture<'a, Result<Option<AgentTmuxCreated>, AgentRuntimeError>>;

    /// The launch pane of the session `session` names, after the host's server
    /// confirmed its instance and id: the one pane that carries `launch`.
    /// `None` when none does.
    fn pane_of<'a>(
        &'a self,
        session: &'a tauminus_domain::SessionKey,
        launch: &'a tauminus_domain::agent_launch::LaunchToken,
    ) -> BoxFuture<'a, Result<Option<tauminus_domain::LaunchPane>, AgentRuntimeError>>;
}

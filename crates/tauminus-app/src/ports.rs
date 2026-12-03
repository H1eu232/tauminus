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
    Resize(TerminalSize),
}

/// Shows a secret as `Secret(..)`, so no log or panic prints it.
impl fmt::Debug for TerminalInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text(text) => f.debug_tuple("Text").field(text).finish(),
            Self::Data(bytes) => f.debug_tuple("Data").field(bytes).finish(),
            Self::Secret(_) => f.write_str("Secret(..)"),
            Self::Resize(size) => f.debug_tuple("Resize").field(size).finish(),
        }
    }
}

/// Messages from a terminal stream to the use case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalEvent {
    Output(Vec<u8>),
    /// The remote side ended. `code` is `None` when the platform reports no
    /// exit status, for example after a signal.
    Exited {
        code: Option<u32>,
    },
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

    /// Checks that the link still answers, as after a wake or a network
    /// change; one that does not ends the stream with
    /// [`TerminalEvent::Lost`]. A stream with no link to check ignores it.
    fn probe(&self) {}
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
    #[error(
        "the host key for {host}:{port} has changed: the server presented {fingerprint}, \
         which does not match {recorded}; this can mean someone is intercepting the connection"
    )]
    HostKeyChanged {
        host: String,
        port: u16,
        fingerprint: String,
        recorded: String,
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

/// A session channel the server confirmed, with no command sent yet.
pub trait ControlChannel: Send + 'static {
    /// Queues `command` on the channel. This can wait (the connection's send
    /// queue may be full), and dropping the future before it finishes sends
    /// nothing; the channel stays the caller's to [`close`](Self::close).
    fn exec(&self, command: String) -> BoxFuture<'_, Result<(), ConnectError>>;

    /// After `exec` succeeded: the stream of the command's output.
    fn stream(self: Box<Self>) -> TerminalStream;

    /// Ends the channel.
    fn close(self: Box<Self>) -> BoxFuture<'static, ()>;
}

/// One login to a host, shared by the shell, SFTP, and forwards that use
/// it. It closes when the last of them drops it.
pub trait SshConnection: Send + Sync + 'static {
    /// Opens a shell with a PTY. Agent forwarding is decided when the
    /// connection is made, not here.
    fn open_shell<'a>(
        &'a self,
        size: TerminalSize,
        options: &'a SessionOptions,
    ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>>;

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

    /// Opens a session channel and runs nothing on it. The caller then
    /// queues a command with [`ControlChannel::exec`] or ends the channel with [`ControlChannel::close`]: the
    /// split lets a caller that gave up while the server was confirming the
    /// channel end it without a command ever starting. A connection that
    /// cannot split the two answers [`ConnectError::Cancelled`].
    fn open_session(&self) -> BoxFuture<'_, Result<Box<dyn ControlChannel>, ConnectError>> {
        Box::pin(async { Err(ConnectError::Cancelled) })
    }

    /// Starts the SFTP subsystem on a channel of its own.
    fn open_sftp(&self) -> BoxFuture<'_, Result<Arc<dyn SftpPort>, ConnectError>>;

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
}

/// Reads the hosts another client keeps: an OpenSSH config, or a file
/// another SSH client wrote.
pub trait SshConfigSource: Send + Sync + 'static {
    fn hosts(&self) -> BoxFuture<'_, Result<Vec<ConfigHost>, std::io::Error>>;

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

/// What a directory entry on the server is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Dir,
    Link,
    Other,
}

/// One entry of a remote directory, as the server describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteEntry {
    /// As the server sent it: check it with `tauminus_domain::local_name`
    /// before it names anything on this machine.
    pub name: String,
    pub kind: EntryKind,
    pub size: u64,
    /// Seconds since the epoch.
    pub modified: Option<u64>,
    /// Permission bits, as `chmod` takes them.
    pub mode: Option<u32>,
    /// The owner's user and group ids, when the server sends them.
    pub owner: Option<u32>,
    pub group: Option<u32>,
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

/// A command to run on a host: an argv, never a shell line, so nothing in an
/// argument is interpreted. The adapter quotes per the host's OS family.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecRequest {
    pub argv: Vec<String>,
    /// Bytes of output kept; more is dropped and reported as truncated.
    pub max_output: usize,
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
}

impl ExecRequest {
    /// With the default cap ([`EXEC_OUTPUT`]) and deadline ([`EXEC_TIMEOUT`]).
    #[must_use]
    pub fn new(argv: Vec<String>) -> Self {
        Self {
            argv,
            max_output: EXEC_OUTPUT,
            timeout: EXEC_TIMEOUT,
            env: Vec::new(),
            env_remove: Vec::new(),
            live_only: false,
        }
    }

    #[must_use]
    pub fn limited(mut self, max_output: usize, timeout: std::time::Duration) -> Self {
        self.max_output = max_output;
        self.timeout = timeout;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecOutput {
    /// `None` when the command ended without a status, such as by a signal.
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    /// Output past the cap was dropped.
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ExecError {
    #[error("the host could not be reached: {0}")]
    Unreachable(String),
    /// The program is not installed, or could not start.
    #[error("could not start the command: {0}")]
    Spawn(String),
    #[error("the command did not finish in time")]
    TimedOut,
}

/// Runs an argv on a host with bounded output: a local process for This
/// computer, an SSH exec channel for a saved host (ADR 0043). This is the
/// narrow form the Projects use case needs; later users extend it.
pub trait HostExec: Send + Sync + 'static {
    fn run<'a>(
        &'a self,
        host: &'a HostRef,
        request: ExecRequest,
    ) -> BoxFuture<'a, Result<ExecOutput, ExecError>>;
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
    /// Why the account cannot open it, when the host says so up front.
    pub denied: Option<String>,
}

impl SubFolder {
    #[must_use]
    pub fn named(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            exact_name: true,
            link: false,
            denied: None,
        }
    }
}

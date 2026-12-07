// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! One login, shared by the shell, SFTP, and forwards that hold it.
//!
//! Each user keeps an `Arc<Connection>`. When the last one drops, the hops
//! disconnect innermost first, on the runtime the connection was made on,
//! so a tunnel closes before the hop that carries it.

use std::fmt::Write as _;
use std::future::Future;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use russh::client::{Handle, Msg};
use russh::{Channel, ChannelMsg, Disconnect};
use tauminus_app::ports::{
    BoxFuture, ConnectError, ControlChannel, ForwardHandle, ProjectFs, SftpPort, SshConnection,
    SshLink, TerminalCodec, TerminalStream, TunnelError,
};
use tauminus_domain::{Encoding, Forward, HostPath, SessionOptions, TerminalSize};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot, watch};
use tokio::time::{Instant, sleep_until, timeout_at};

use crate::transport::LinkState;
use crate::tunnel::Routes;
use crate::{Client, bridge, protocol, tunnel};

#[cfg(test)]
mod exec_capture_tests;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExecCapture {
    pub(crate) stdout: Vec<u8>,
    pub(crate) exit_status: Option<u32>,
    pub(crate) signaled: bool,
}

const MAX_EXEC_OPENS: usize = 4;
const LATE_CLOSE_GRACE: Duration = Duration::from_secs(2);
// Allow the server to reclaim a refused subsystem's session slot. A successful open never waits.
const SFTP_CLOSE_GRACE: Duration = Duration::from_secs(2);
const SFTP_RETRY_INITIAL: Duration = Duration::from_millis(25);
const SFTP_RETRY_MAX: Duration = Duration::from_millis(250);
const EXEC_TIMEOUT: &str = "remote command timed out";

struct CloseOnDrop {
    channel: Option<Channel<Msg>>,
    runtime: tokio::runtime::Handle,
}

impl CloseOnDrop {
    fn channel(&mut self) -> &mut Channel<Msg> {
        self.channel.as_mut().expect("open exec channel")
    }

    async fn finish(mut self, deadline: Instant) {
        if Instant::now() < deadline && timeout_at(deadline, self.channel().close()).await.is_ok() {
            self.channel.take();
        }
    }
}

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        if let Some(channel) = self.channel.take() {
            self.runtime.spawn(async move {
                let _ = tokio::time::timeout(LATE_CLOSE_GRACE, channel.close()).await;
            });
        }
    }
}

async fn capture_exec(
    runtime: &tokio::runtime::Handle,
    deadline: Instant,
    permit: OwnedSemaphorePermit,
    mut closed: watch::Receiver<bool>,
    max_bytes: usize,
    command: &str,
    open: impl Future<Output = Result<Channel<Msg>, russh::Error>> + Send + 'static,
) -> Result<ExecCapture, String> {
    let (send, recv) = oneshot::channel();
    let close_runtime = runtime.clone();
    runtime.spawn(async move {
        let result = tokio::select! {
            biased;
            _ = closed.wait_for(|closed| *closed) => Err("SSH connection closed".to_owned()),
            () = sleep_until(deadline + LATE_CLOSE_GRACE) => Err(EXEC_TIMEOUT.to_owned()),
            result = open => result.map_err(|error| error.to_string()),
        };
        drop(permit);
        // The receiver may be gone by the time the server acknowledges the open.
        // In that case dropping the result closes the channel on the runtime.
        let result = result.map(|channel| CloseOnDrop {
            channel: Some(channel),
            runtime: close_runtime,
        });
        let _ = send.send(result);
    });
    let timed_out = |_| EXEC_TIMEOUT.to_owned();
    let mut guard = timeout_at(deadline, recv)
        .await
        .map_err(timed_out)?
        .map_err(|error| error.to_string())??;
    let result = timeout_at(deadline, read_exec(guard.channel(), command, max_bytes)).await;
    guard.finish(deadline).await;
    result.map_err(timed_out)?
}

async fn read_exec(
    channel: &mut Channel<Msg>,
    command: &str,
    max_bytes: usize,
) -> Result<ExecCapture, String> {
    channel
        .exec(true, command)
        .await
        .map_err(|error| error.to_string())?;
    let mut capture = ExecCapture {
        stdout: Vec::new(),
        exit_status: None,
        signaled: false,
    };
    let mut eof = false;
    while let Some(message) = channel.wait().await {
        match message {
            ChannelMsg::Data { data } => {
                if data.len() > max_bytes - capture.stdout.len() {
                    return Err("remote command output exceeded limit".into());
                }
                capture.stdout.extend_from_slice(&data);
            }
            ChannelMsg::ExitStatus { exit_status } => capture.exit_status = Some(exit_status),
            ChannelMsg::ExitSignal { .. } => capture.signaled = true,
            ChannelMsg::Eof => eof = true,
            ChannelMsg::Close => break,
            ChannelMsg::Failure => return Err("remote command request was refused".into()),
            _ => {}
        }
        // OpenSSH may send EOF before reporting the command's exit status.
        if eof && (capture.exit_status.is_some() || capture.signaled) {
            break;
        }
    }
    Ok(capture)
}

pub(crate) struct Connection {
    me: Weak<Connection>,
    /// Every hop, innermost last; never empty.
    hops: Vec<Handle<Client>>,
    link: LinkState,
    /// Remote forwards running on the last hop.
    pub(crate) routes: Arc<Routes>,
    /// Bytes forwarded connections may hold for their peers; see `pipe`.
    pub(crate) ledger: Arc<crate::pipe::Ledger>,
    /// Upstream opens in flight for every preview listener on this
    /// connection, so a replacement listener meets the opens its
    /// predecessor left outstanding.
    pub(crate) preview_opens: Arc<Semaphore>,
    /// Service probes in flight on this connection, a budget of their own
    /// so a probe cannot starve a preview's opens or the other way round.
    pub(crate) probe_opens: Arc<Semaphore>,
    // Bound the number of channel-open requests awaiting the remote server.
    exec_opens: Arc<Semaphore>,
    /// Only session opens started in this window may retry a capacity refusal.
    sftp_close_until: Mutex<Instant>,
    /// Whether the last hop serves agent channels for a shell that asks.
    forward_agent: bool,
    is_windows_server: bool,
    runtime: tokio::runtime::Handle,
    /// The destination's address, when it was reached straight over TCP.
    peer: Option<std::net::IpAddr>,
}

impl std::fmt::Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection")
            .field("hops", &self.hops.len())
            .field("open", &self.is_open())
            .finish_non_exhaustive()
    }
}

impl Connection {
    /// Must be called on a Tokio runtime, which also runs the teardown.
    pub(crate) fn new(
        hops: Vec<Handle<Client>>,
        link: LinkState,
        routes: Arc<Routes>,
        forward_agent: bool,
        ledger: crate::pipe::Ledger,
        peer: Option<std::net::IpAddr>,
        is_windows_server: bool,
    ) -> Arc<Self> {
        assert!(!hops.is_empty(), "a connection has at least one hop");
        Arc::new_cyclic(|me| Self {
            me: me.clone(),
            hops,
            link,
            routes,
            ledger: Arc::new(ledger),
            preview_opens: Arc::new(Semaphore::new(crate::preview::MAX_PENDING_OPENS)),
            probe_opens: Arc::new(Semaphore::new(crate::preview::MAX_PROBES)),
            exec_opens: Arc::new(Semaphore::new(MAX_EXEC_OPENS)),
            sftp_close_until: Mutex::new(Instant::now()),
            forward_agent,
            is_windows_server,
            runtime: tokio::runtime::Handle::current(),
            peer,
        })
    }

    /// The address the destination was reached at, if straight over TCP.
    pub(crate) const fn peer(&self) -> Option<std::net::IpAddr> {
        self.peer
    }

    /// The hop that reaches the target.
    pub(crate) fn last(&self) -> &Handle<Client> {
        self.hops.last().expect("never empty")
    }

    /// A lease for something that outlives the call that made it.
    pub(crate) fn lease(&self) -> Arc<Self> {
        self.me.upgrade().expect("called through a live Arc")
    }

    pub(crate) fn closed_watch(&self) -> watch::Receiver<bool> {
        self.link.closed.subscribe()
    }

    /// russh 0.65 removes this channel when it sends CLOSE and ignores the peer's
    /// later acknowledgment. A subsequent successful session open confirms capacity.
    pub(crate) async fn close_unstarted_sftp(&self, channel: &Channel<Msg>) {
        if channel.close().await.is_ok() {
            *self
                .sftp_close_until
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Instant::now() + SFTP_CLOSE_GRACE;
        }
    }

    pub(crate) async fn open_session_channel(&self) -> Result<Channel<Msg>, russh::Error> {
        self.open_session_channel_while(|| true).await
    }

    pub(crate) async fn open_session_channel_while(
        &self,
        retry_allowed: impl Fn() -> bool,
    ) -> Result<Channel<Msg>, russh::Error> {
        // Snapshot once: another caller closing SFTP cannot extend this open's retries.
        let until = *self
            .sftp_close_until
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut delay = SFTP_RETRY_INITIAL;
        loop {
            use russh::ChannelOpenFailure::{ConnectFailed, ResourceShortage};
            // A peer can free the slot while its refusal is still in flight.
            // Eligibility belongs to the attempt that sent OPEN, even if its
            // reply comes after the grace period. The final attempt cannot renew it.
            let opened_in_window = Instant::now() < until;
            let error = match self.last().channel_open_session().await {
                // OpenSSH uses CONNECT_FAILED when MaxSessions is full; other servers
                // report RESOURCE_SHORTAGE. No command was sent on a refused open.
                Err(error @ russh::Error::ChannelOpenFailure(ConnectFailed | ResourceShortage)) => {
                    error
                }
                result => return result,
            };
            if !opened_in_window || !retry_allowed() {
                return Err(error);
            }
            let retry_at = (Instant::now() + delay).min(until);
            tokio::select! {
                () = self.closed() => return Err(error),
                () = sleep_until(retry_at) => {}
            }
            if !retry_allowed() {
                return Err(error);
            }
            delay = (delay * 2).min(SFTP_RETRY_MAX);
        }
    }

    pub(crate) async fn exec_capture(
        &self,
        command: &str,
        timeout: Duration,
        max_bytes: usize,
    ) -> Result<ExecCapture, String> {
        let deadline = Instant::now() + timeout;
        let permit = timeout_at(deadline, Arc::clone(&self.exec_opens).acquire_owned())
            .await
            .map_err(|_| EXEC_TIMEOUT.to_owned())?
            .map_err(|error| error.to_string())?;
        if Instant::now() >= deadline {
            return Err(EXEC_TIMEOUT.to_owned());
        }
        let connection = self.lease();
        // The open worker outlives an abandoned capture so it can close a late success.
        // After cancellation or timeout it must not issue another session open.
        let (interest, _caller) = oneshot::channel::<()>();
        capture_exec(
            &self.runtime,
            deadline,
            permit,
            self.closed_watch(),
            max_bytes,
            command,
            async move {
                connection
                    .open_session_channel_while(|| {
                        !interest.is_closed() && Instant::now() < deadline
                    })
                    .await
            },
        )
        .await
    }

    async fn shell(
        &self,
        size: TerminalSize,
        options: &SessionOptions,
    ) -> Result<TerminalStream, ConnectError> {
        let channel = self.open_session_channel().await.map_err(protocol)?;
        channel
            .request_pty(
                true,
                "xterm-256color",
                u32::from(size.cols()),
                u32::from(size.rows()),
                0,
                0,
                &[],
            )
            .await
            .map_err(protocol)?;
        // Like OpenSSH, without asking for a reply: a server refusing a
        // name, as `AcceptEnv` makes most do, is not an error.
        for var in &options.env {
            channel
                .set_env(false, var.name(), var.value())
                .await
                .map_err(protocol)?;
        }
        if self.forward_agent && options.forward_agent {
            channel.agent_forward(false).await.map_err(protocol)?;
        }
        let windows_folder = options
            .folder
            .as_ref()
            .is_some_and(|f| f.family() == tauminus_domain::OsFamily::Windows);
        match (&options.command, &options.folder) {
            // An attach the app verified: the session survives the connection.
            (Some(command), _) => channel
                .exec(true, command.clone())
                .await
                .map_err(protocol)?,
            (None, Some(folder)) if windows_folder => channel
                .exec(true, windows_project_shell(folder, options.shell.as_ref()))
                .await
                .map_err(protocol)?,
            (None, _) if options.shell.is_some() => channel
                .exec(true, selected_shell(options))
                .await
                .map_err(protocol)?,
            (None, Some(folder)) => channel
                .exec(true, project_shell(folder))
                .await
                .map_err(protocol)?,
            (None, None) => channel.request_shell(true).await.map_err(protocol)?,
        }
        if options.command.is_none() && options.folder.is_some() {
            let mut opening = CloseOnDrop {
                channel: Some(channel),
                runtime: self.runtime.clone(),
            };
            let initial = tokio::time::timeout(
                Duration::from_secs(15),
                folder_reply(opening.channel(), windows_folder),
            )
            .await
            .map_err(|_| protocol("timed out waiting for the working directory"))??;
            return Ok(bridge::spawn_shell(
                opening.channel.take().expect("open shell channel"),
                self.lease(),
                options.encoding,
                initial,
            ));
        }
        Ok(bridge::spawn(channel, self.lease(), options.encoding, true))
    }

    /// No PTY, no environment, no agent: the command alone, its output
    /// passed through as bytes.
    async fn control(&self, command: &str) -> Result<TerminalStream, ConnectError> {
        let session = self.session(&|| true).await?;
        session.exec(command.to_owned()).await?;
        Ok(Box::new(session).stream())
    }

    /// A confirmed session channel with nothing sent on it.
    async fn session(&self, waiting: &(dyn Fn() -> bool + Sync)) -> Result<Session, ConnectError> {
        let channel = self
            .open_session_channel_while(waiting)
            .await
            .map_err(protocol)?;
        Ok(Session {
            channel,
            connection: self.lease(),
        })
    }
}

/// A session channel before its command: [`ControlChannel`].
struct Session {
    channel: Channel<Msg>,
    connection: Arc<Connection>,
}

impl ControlChannel for Session {
    fn exec(&self, command: String) -> BoxFuture<'_, Result<(), ConnectError>> {
        Box::pin(async move { self.channel.exec(true, command).await.map_err(protocol) })
    }

    fn stream(self: Box<Self>) -> TerminalStream {
        bridge::spawn(self.channel, self.connection, Encoding::Utf8, true)
    }

    fn exec_stream(
        self: Box<Self>,
        stdin: Option<Vec<u8>>,
        atomic_stdin: bool,
    ) -> tauminus_app::ports::ExecChannelStream {
        bridge::spawn_exec(self.channel, self.connection, stdin, atomic_stdin)
    }

    fn close(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            // A reply to the ordered ping confirms the peer handled the
            // preceding CLOSE. An unresponsive transport retains the slot.
            let sent = tokio::time::timeout(LATE_CLOSE_GRACE, self.channel.close()).await;
            if !matches!(sent, Ok(Ok(())))
                || !tokio::time::timeout(LATE_CLOSE_GRACE, self.connection.ping())
                    .await
                    .unwrap_or(false)
            {
                self.connection.closed().await;
            }
        })
    }
}

struct TerminalTranscoder(tauminus_charset::Transcoder);

impl TerminalCodec for TerminalTranscoder {
    fn decode(&mut self, bytes: &[u8], last: bool) -> Vec<u8> {
        self.0.decode(bytes, last)
    }

    fn encode(&self, text: &str) -> Vec<u8> {
        self.0.encode(text)
    }
}

impl SshConnection for Connection {
    fn terminal_codec(&self, encoding: Encoding) -> Result<Box<dyn TerminalCodec>, ConnectError> {
        Ok(Box::new(TerminalTranscoder(
            tauminus_charset::Transcoder::new(encoding),
        )))
    }

    fn link(&self) -> Option<&dyn SshLink> {
        Some(self)
    }

    fn open_session(&self) -> BoxFuture<'_, Result<Box<dyn ControlChannel>, ConnectError>> {
        self.open_session_while(&|| true)
    }

    fn open_session_while<'a>(
        &'a self,
        waiting: &'a (dyn Fn() -> bool + Sync),
    ) -> BoxFuture<'a, Result<Box<dyn ControlChannel>, ConnectError>> {
        Box::pin(async move {
            let session = self.session(waiting).await?;
            Ok(Box::new(session) as Box<dyn ControlChannel>)
        })
    }

    fn open_shell<'a>(
        &'a self,
        size: TerminalSize,
        options: &'a SessionOptions,
    ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>> {
        Box::pin(self.shell(size, options))
    }

    fn open_control<'a>(
        &'a self,
        command: &'a str,
    ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>> {
        Box::pin(self.control(command))
    }

    fn open_stdout_control<'a>(
        &'a self,
        command: &'a str,
    ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>> {
        Box::pin(async move {
            let session = self.session(&|| true).await?;
            session.exec(command.to_owned()).await?;
            Ok(bridge::spawn(
                session.channel,
                session.connection,
                Encoding::Utf8,
                false,
            ))
        })
    }

    fn open_agent_pty<'a>(
        &'a self,
        size: TerminalSize,
        command: &'a str,
        fence: &'a tauminus_app::ports::AdmissionFence,
    ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>> {
        Box::pin(async move {
            let channel = self.open_session_channel().await.map_err(protocol)?;
            let mut opening = CloseOnDrop {
                channel: Some(channel),
                runtime: self.runtime.clone(),
            };
            opening
                .channel()
                .request_pty(
                    true,
                    "xterm-256color",
                    u32::from(size.cols()),
                    u32::from(size.rows()),
                    0,
                    0,
                    &[],
                )
                .await
                .map_err(protocol)?;
            fence
                .enqueue(opening.channel().exec(true, command.to_owned()))
                .map_err(|_| {
                    protocol("host policy changed or its SSH writer is busy: agent not started")
                })?
                .map_err(protocol)?;
            Ok(bridge::spawn(
                opening.channel.take().expect("open agent channel"),
                self.lease(),
                Encoding::Utf8,
                true,
            ))
        })
    }

    fn start_forward<'a>(
        &'a self,
        forward: &'a Forward,
    ) -> BoxFuture<'a, Result<ForwardHandle, TunnelError>> {
        Box::pin(tunnel::start(self.lease(), forward))
    }

    fn open_streamlocal<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>> {
        Box::pin(async move {
            let channel = self
                .last()
                .channel_open_direct_streamlocal(path)
                .await
                .map_err(protocol)?;
            Ok(bridge::spawn(channel, self.lease(), Encoding::Utf8, true))
        })
    }

    fn open_sftp(&self) -> BoxFuture<'_, Result<Arc<dyn SftpPort>, ConnectError>> {
        self.open_sftp_while(&|| true)
    }

    fn open_sftp_while<'a>(
        &'a self,
        waiting: &'a (dyn Fn() -> bool + Sync),
    ) -> BoxFuture<'a, Result<Arc<dyn SftpPort>, ConnectError>> {
        Box::pin(async move {
            let sftp = crate::sftp::open(self.lease(), waiting).await?;
            Ok(Arc::new(sftp) as Arc<dyn SftpPort>)
        })
    }

    fn open_project_fs(&self) -> BoxFuture<'_, Result<Arc<dyn ProjectFs>, ConnectError>> {
        Box::pin(async move {
            let sftp = crate::sftp::open(self.lease(), &|| true).await?;
            let fs =
                crate::SftpProjectFs::open(sftp, self.is_windows_server, Some(self.lease())).await;
            Ok(Arc::new(fs) as Arc<dyn ProjectFs>)
        })
    }

    fn is_open(&self) -> bool {
        !*self.link.closed.borrow() && !self.last().is_closed()
    }

    fn closed(&self) -> BoxFuture<'_, ()> {
        let mut closed = self.closed_watch();
        Box::pin(async move {
            // An error means every hop's handler is gone: closed as well.
            let _ = closed.wait_for(|closed| *closed).await;
        })
    }
}

impl SshLink for Connection {
    fn idle_for(&self) -> Duration {
        self.link.idle_for()
    }

    fn ping(&self) -> BoxFuture<'_, bool> {
        Box::pin(async {
            tokio::select! {
                biased;
                () = self.closed() => false,
                result = self.last().send_ping() => result.is_ok() && self.is_open(),
            }
        })
    }

    fn disconnect(&self) {
        self.link.close();
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        let hops = std::mem::take(&mut self.hops);
        self.runtime.spawn(async move {
            for hop in hops.iter().rev() {
                let _ = hop.disconnect(Disconnect::ByApplication, "", "en").await;
            }
        });
    }
}

/// Held by each hop's handler. russh drops the handler when that hop's
/// session ends, however it ends, which marks the connection closed.
#[derive(Debug)]
pub(crate) struct Alarm(pub(crate) Arc<watch::Sender<bool>>);

impl Drop for Alarm {
    fn drop(&mut self) {
        self.0.send_replace(true);
    }
}

// The login shell parses the exec request first. Only the inner sh decodes the path.
pub(crate) fn encode_shell_path(path: &str) -> String {
    let mut encoded = String::new();
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'.' | b'_' | b'-') {
            encoded.push(char::from(byte));
        } else {
            write!(encoded, "\\0{byte:03o}").expect("formatting a String cannot fail");
        }
    }
    encoded
}

// Confirm the actual cd on the shell's PTY, before the interactive shell runs.
const FOLDER_CD: &str = r#"dir=$(printf %b "$1"); if cd -- "$dir" 2>/dev/null; then printf "\000tmdir:0\000"; else if [ ! -e "$dir" ]; then e=1; elif [ ! -d "$dir" ]; then e=2; else e=3; fi; printf "\000tmdir:%s\000" "$e"; exit 1; fi"#;
const FOLDER_MARKER: &[u8] = b"\0tmdir:";

async fn folder_reply(channel: &mut Channel<Msg>, windows: bool) -> Result<Vec<u8>, ConnectError> {
    // ConPTY may discard NUL bytes. Consume a printable frame on Windows.
    let marker = if windows {
        b"~tauminus:cwd:".as_slice()
    } else {
        FOLDER_MARKER
    };
    let end = if windows { b'~' } else { 0 };
    let mut bytes = Vec::new();
    while let Some(message) = channel.wait().await {
        match message {
            ChannelMsg::Data { data } | ChannelMsg::ExtendedData { data, .. } => {
                let from = bytes.len().saturating_sub(marker.len() + 1);
                bytes.extend_from_slice(&data);
                if let Some(offset) = bytes[from..]
                    .windows(marker.len())
                    .position(|w| w == marker)
                {
                    let start = from + offset;
                    let code = start + marker.len();
                    if let Some(reply) = bytes.get(code..code + 2) {
                        match reply {
                            [b'0', n] if *n == end => {
                                bytes.drain(start..code + 2);
                                return Ok(bytes);
                            }
                            [b'1', n] if *n == end => {
                                return Err(ConnectError::FolderUnavailable(
                                    "is missing or inaccessible",
                                ));
                            }
                            [b'2', n] if *n == end => {
                                return Err(ConnectError::FolderUnavailable("is not a directory"));
                            }
                            [b'3', n] if *n == end => {
                                return Err(ConnectError::FolderUnavailable(
                                    "could not be entered",
                                ));
                            }
                            _ => return Err(protocol("invalid working directory reply")),
                        }
                    }
                }
                if bytes.len() > 65536 {
                    return Err(protocol("working directory reply exceeded its limit"));
                }
            }
            ChannelMsg::Failure
            | ChannelMsg::Close
            | ChannelMsg::Eof
            | ChannelMsg::ExitStatus { .. }
            | ChannelMsg::ExitSignal { .. } => break,
            _ => {}
        }
    }
    Err(protocol(
        "the shell closed before confirming its working directory",
    ))
}

fn windows_project_shell(folder: &HostPath, selected: Option<&(String, Vec<String>)>) -> String {
    use data_encoding::BASE64;
    // Encode each literal independently so quote marks, spaces and PowerShell
    // metacharacters in a path or a selected argument remain ordinary data.
    let literal = |text: &str| format!("(Decode '{}')", BASE64.encode(text.as_bytes()));
    let mut script = format!(
        "function Decode($v) {{ [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($v)) }}\n$dir = {}\n",
        literal(folder.as_str())
    );
    if let Some((shell, args)) = selected {
        let _ = writeln!(script, "$selected = {}", literal(shell));
        script.push_str("$shellArgs = @(\n");
        for arg in args {
            let _ = writeln!(script, "{}", literal(arg));
        }
        script.push_str(")\n");
    } else {
        script.push_str("$selected = $null\n$shellArgs = @()\n");
    }
    script.push_str(include_str!("connection/windows_folder.ps1"));
    let utf16: Vec<_> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    format!(
        "powershell.exe -NoLogo -NoProfile -EncodedCommand {}",
        BASE64.encode(&utf16)
    )
}

#[cfg(windows)]
#[tokio::test]
async fn windows_shell_enters_the_saved_folder_before_starting_the_selected_program() {
    use tokio::process::Command;
    let root = std::env::var("SystemRoot").unwrap();
    let cmd = format!(r"{root}\System32\cmd.exe");
    let selected = (cmd.clone(), vec!["/d".into(), "/c".into(), "cd".into()]);
    for (dir, status) in [
        (root.clone(), "0"),
        (cmd, "2"),
        (r"\\localhost\C$\Windows".into(), "3"),
        (
            format!(r"{root}\tauminus-missing-folder-{}", std::process::id()),
            "1",
        ),
    ] {
        let path = HostPath::parse(tauminus_domain::OsFamily::Windows, &dir).unwrap();
        let command = windows_project_shell(&path, Some(&selected));
        let output = Command::new("cmd.exe")
            .args(["/d", "/c", &command])
            .output()
            .await
            .unwrap();
        assert_eq!(output.status.success(), status == "0");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let rest = stdout
            .trim_end()
            .strip_prefix(&format!("~tauminus:cwd:{status}~"))
            .unwrap_or_else(|| panic!("unexpected output: {stdout}"));
        assert_eq!(
            rest.to_lowercase(),
            if status == "0" {
                dir.to_lowercase()
            } else {
                String::new()
            }
        );
    }
}

fn project_shell(folder: &HostPath) -> String {
    let encoded = encode_shell_path(folder.as_str());
    format!(r#"sh -c '{FOLDER_CD}; exec "${{SHELL:-/bin/sh}}" -l' sh '{encoded}'"#)
}

#[cfg(all(unix, test))]
#[tokio::test]
async fn failed_cd_reports_the_cause_before_starting_either_shell() {
    let current = std::env::current_exe().unwrap();
    let missing = current.with_extension("missing-directory");
    for (path, reply) in [(current, b"\0tmdir:2\0"), (missing, b"\0tmdir:1\0")] {
        let path =
            HostPath::parse(tauminus_domain::OsFamily::Posix, path.to_str().unwrap()).unwrap();
        let options = SessionOptions {
            shell: Some(("/bin/echo".into(), vec!["unexpected shell".into()])),
            folder: Some(path.clone()),
            ..Default::default()
        };
        for command in [project_shell(&path), selected_shell(&options)] {
            let output = tokio::process::Command::new("/bin/sh")
                .args(["-c", &command])
                .env("SHELL", "/bin/echo")
                .output()
                .await
                .unwrap();
            assert!(!output.status.success());
            assert_eq!(output.stdout.as_slice(), reply.as_slice());
        }
    }
}

#[cfg(all(unix, test))]
#[test]
fn project_shell_keeps_the_folder_literal_across_login_shells() {
    use std::io::{ErrorKind, Write as _};
    use std::process::{Command, Stdio};
    use tauminus_domain::OsFamily;

    let folder = std::env::temp_dir().join(format!(
        r"tauminus-300-{}'s \ review project [draft] café",
        std::process::id()
    ));
    std::fs::create_dir(&folder).unwrap();
    let path = HostPath::parse(OsFamily::Posix, folder.to_str().unwrap()).unwrap();
    let canonical = folder.canonicalize().unwrap();
    for (outer, args) in [
        ("/bin/sh", &[][..]),
        ("fish", &["--no-config"][..]),
        ("tcsh", &["-f"][..]),
        ("zsh", &["-f"][..]),
    ] {
        let mut child = match Command::new(outer)
            .args(args)
            .args(["-c", &project_shell(&path)])
            .env("SHELL", "/bin/sh")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            Err(error) if outer != "/bin/sh" && error.kind() == ErrorKind::NotFound => continue,
            Err(error) => panic!("could not start {outer}: {error}"),
        };
        child.stdin.take().unwrap().write_all(b"pwd -P\n").unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{outer}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(
                output
                    .stdout
                    .strip_prefix(b"\0tmdir:0\0")
                    .expect("cd acknowledged")
            )
            .trim_end(),
            canonical.display().to_string(),
            "{outer}"
        );
    }
    std::fs::remove_dir(folder).unwrap();
}

fn selected_shell(options: &SessionOptions) -> String {
    fn encode(word: &str) -> String {
        let mut encoded = String::new();

        for byte in word.bytes() {
            write!(encoded, "\\0{byte:03o}").expect("String formatting");
        }

        format!("'{encoded}'")
    }

    let (program, args) = options.shell.as_ref().expect("selected shell");

    // Login shells see only fixed syntax and octal literals. POSIX sh alone

    // decodes argv; no apostrophe escapes are interpreted by fish or tcsh.

    // A selected shell, given by absolute path, that is no longer an executable file here (removed after the
    // inventory saved it) falls back to the account's login shell, as a connection without a
    // selection starts it, so the terminal still opens.
    let cd = if options.folder.is_some() {
        FOLDER_CD
    } else {
        ":"
    };
    let script = format!(
        r#"sh -c '{cd}; shift; n=$#; while [ "$n" -gt 0 ]; do word=$1; shift; set -- "$@" "$(printf %b "$word")"; n=$((n-1)); done; case "$1" in /*) [ -f "$1" ] && [ -x "$1" ] || set -- "${{SHELL:-/bin/sh}}" -l;; esac; exec "$@"' sh"#
    );

    let folder = options.folder.as_ref().map_or("", HostPath::as_str);

    let mut command = format!("{script} {} {}", encode(folder), encode(program));

    for arg in args {
        command.push(' ');
        command.push_str(&encode(arg));
    }

    command
}

#[cfg(test)]
mod selected_shell_tests {

    use super::*;

    #[test]

    fn a_new_session_snapshots_shell_argv_and_quotes_each_word() {
        let mut options = SessionOptions {
            shell: Some(("/opt/a'b/fish".into(), vec!["-l".into()])),
            ..Default::default()
        };

        let running = selected_shell(&options);

        options.shell = Some(("/bin/zsh".into(), vec!["-l".into()]));

        assert_ne!(selected_shell(&options), running);

        assert!(!running.contains("a'b"));

        assert!(running.contains("\\0047"));
    }

    #[tokio::test]

    async fn selected_argv_survives_real_outer_shells() {
        let expected = "a'b $HOME ; space\\nutf8-é";

        let options = SessionOptions {
            shell: Some(("/usr/bin/printf".into(), vec!["%s".into(), expected.into()])),
            ..Default::default()
        };

        let command = selected_shell(&options);

        let shells = if cfg!(windows) {
            vec!["C:/Program Files/Git/bin/sh.exe"]
        } else {
            vec![
                "/bin/sh",
                "/bin/bash",
                "/bin/zsh",
                "/usr/bin/fish",
                "/bin/tcsh",
            ]
        };

        for shell in shells {
            if !std::path::Path::new(shell).is_file() {
                continue;
            }

            let output = tokio::process::Command::new(shell)
                .args(["-c", &command])
                .output()
                .await
                .unwrap();

            assert!(
                output.status.success(),
                "{shell}: {}",
                String::from_utf8_lossy(&output.stderr)
            );

            assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
        }
    }

    #[tokio::test]
    async fn a_removed_selected_shell_falls_back_to_the_login_shell() {
        let outer = if cfg!(windows) {
            "C:/Program Files/Git/bin/sh.exe"
        } else {
            "/bin/sh"
        };
        if !std::path::Path::new(outer).is_file() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("tauminus-126-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let posix_dir = if cfg!(windows) {
            let output = tokio::process::Command::new(outer)
                .args(["-c", "cygpath -u \"$1\"", "sh"])
                .arg(&dir)
                .output()
                .await
                .unwrap();
            assert!(output.status.success());
            String::from_utf8(output.stdout)
                .unwrap()
                .trim_end()
                .to_owned()
        } else {
            dir.to_str().unwrap().to_owned()
        };
        let login = dir.join("login-shell");
        std::fs::write(&login, "#!/bin/sh\necho login-shell-started \"$@\"\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&login, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let present = dir.join("present-shell");
        std::fs::write(&present, "#!/bin/sh\necho chosen-shell-started \"$@\"\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&present, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let directory = dir.join("searchable-directory");
        std::fs::create_dir_all(&directory).unwrap();
        for (path, expected) in [
            ("removed/fish", "login-shell-started -l\n"),
            ("present-shell", "chosen-shell-started -l\n"),
            ("searchable-directory", "login-shell-started -l\n"),
        ] {
            let options = SessionOptions {
                shell: Some((format!("{posix_dir}/{path}"), vec!["-l".into()])),
                ..Default::default()
            };
            let output = tokio::process::Command::new(outer)
                .args(["-c", &selected_shell(&options)])
                .env("SHELL", format!("{posix_dir}/login-shell"))
                .output()
                .await
                .unwrap();
            assert!(
                output.status.success(),
                "{}: {}",
                path,
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

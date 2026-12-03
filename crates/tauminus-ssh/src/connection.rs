// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! One login, shared by the shell, SFTP, and forwards that hold it.
//!
//! Each user keeps an `Arc<Connection>`. When the last one drops, the hops
//! disconnect innermost first, on the runtime the connection was made on,
//! so a tunnel closes before the hop that carries it.

use std::fmt::Write as _;
use std::sync::{Arc, Weak};
use std::time::Duration;

use russh::Disconnect;
use russh::client::Handle;
use tauminus_app::ports::{
    BoxFuture, ConnectError, ControlChannel, ForwardHandle, SftpPort, SshConnection, SshLink,
    TerminalStream, TunnelError,
};
use tauminus_domain::{Encoding, Forward, HostPath, SessionOptions, TerminalSize};
use tokio::sync::watch;

use crate::transport::LinkState;
use crate::tunnel::Routes;
use crate::{Client, bridge, protocol, tunnel};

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
    pub(crate) preview_opens: Arc<tokio::sync::Semaphore>,
    /// Service probes in flight on this connection, a budget of their own
    /// so a probe cannot starve a preview's opens or the other way round.
    pub(crate) probe_opens: Arc<tokio::sync::Semaphore>,
    /// Whether the last hop serves agent channels for a shell that asks.
    forward_agent: bool,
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
    ) -> Arc<Self> {
        assert!(!hops.is_empty(), "a connection has at least one hop");
        Arc::new_cyclic(|me| Self {
            me: me.clone(),
            hops,
            link,
            routes,
            ledger: Arc::new(ledger),
            preview_opens: Arc::new(tokio::sync::Semaphore::new(
                crate::preview::MAX_PENDING_OPENS,
            )),
            probe_opens: Arc::new(tokio::sync::Semaphore::new(crate::preview::MAX_PROBES)),
            forward_agent,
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

    async fn shell(
        &self,
        size: TerminalSize,
        options: &SessionOptions,
    ) -> Result<TerminalStream, ConnectError> {
        let channel = self.last().channel_open_session().await.map_err(protocol)?;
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
        match (&options.tmux, &options.folder) {
            // The session survives the connection: the next connect joins it.
            (Some(tmux), _) => channel
                .exec(true, tmux.command(options.encoding == Encoding::Utf8))
                .await
                .map_err(protocol)?,
            (None, Some(folder)) => channel
                .exec(true, project_shell(folder))
                .await
                .map_err(protocol)?,
            (None, None) => channel.request_shell(true).await.map_err(protocol)?,
        }
        Ok(bridge::spawn(channel, self.lease(), options.encoding))
    }

    /// No PTY, no environment, no agent: the command alone, its output
    /// passed through as bytes.
    async fn control(&self, command: &str) -> Result<TerminalStream, ConnectError> {
        let session = self.session().await?;
        session.exec(command.to_owned()).await?;
        Ok(Box::new(session).stream())
    }

    /// A confirmed session channel with nothing sent on it.
    async fn session(&self) -> Result<Session, ConnectError> {
        let channel = self.last().channel_open_session().await.map_err(protocol)?;
        Ok(Session {
            channel,
            connection: self.lease(),
        })
    }
}

/// A session channel before its command: [`ControlChannel`].
struct Session {
    channel: russh::Channel<russh::client::Msg>,
    connection: Arc<Connection>,
}

impl ControlChannel for Session {
    fn exec(&self, command: String) -> BoxFuture<'_, Result<(), ConnectError>> {
        Box::pin(async move { self.channel.exec(true, command).await.map_err(protocol) })
    }

    fn stream(self: Box<Self>) -> TerminalStream {
        bridge::spawn(self.channel, self.connection, Encoding::Utf8)
    }

    fn close(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            // Nothing was sent, or the send was given up: end the channel.
            let _ = self.channel.close().await;
        })
    }
}

impl SshConnection for Connection {
    fn link(&self) -> Option<&dyn SshLink> {
        Some(self)
    }

    fn open_session(&self) -> BoxFuture<'_, Result<Box<dyn ControlChannel>, ConnectError>> {
        Box::pin(async move {
            let session = self.session().await?;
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

    fn start_forward<'a>(
        &'a self,
        forward: &'a Forward,
    ) -> BoxFuture<'a, Result<ForwardHandle, TunnelError>> {
        Box::pin(tunnel::start(self.lease(), forward))
    }

    fn open_sftp(&self) -> BoxFuture<'_, Result<Arc<dyn SftpPort>, ConnectError>> {
        Box::pin(async move {
            let sftp = crate::sftp::open(self.lease()).await?;
            Ok(Arc::new(sftp) as Arc<dyn SftpPort>)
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

fn project_shell(folder: &HostPath) -> String {
    // The login shell parses the exec request first. Only the inner sh decodes the path.
    let mut encoded = String::new();
    for byte in folder.as_str().bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'.' | b'_' | b'-') {
            encoded.push(char::from(byte));
        } else {
            write!(encoded, "\\0{byte:03o}").expect("formatting a String cannot fail");
        }
    }
    format!(
        r#"sh -c 'if cd -- "$(printf %b "$1")"; then exec "${{SHELL:-/bin/sh}}" -l; fi; printf "%s\n" "Could not open the project folder." >&2; exit 1' sh '{encoded}'"#
    )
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
            String::from_utf8_lossy(&output.stdout).trim_end(),
            canonical.display().to_string(),
            "{outer}"
        );
    }
    std::fs::remove_dir(folder).unwrap();
}

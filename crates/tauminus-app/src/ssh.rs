// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::future::Future;
use std::sync::Arc;

use tauminus_domain::{
    Encoding, SavedHost, SessionId, SessionKind, SessionMeta, SshTarget, TerminalSize,
};
use thiserror::Error;

use crate::connections::{DialPermit, Login};
use crate::ports::{
    ConnectError, Credentials, OutputSink, Prompter, ScriptOutcome, SshConnector, TerminalStream,
};
use crate::session::{SessionError, SessionManager};

#[derive(Debug, Error)]
pub enum SshOpenError {
    #[error(transparent)]
    Session(#[from] SessionError),
    #[error(transparent)]
    Connect(#[from] ConnectError),
}

/// Opens SSH shell sessions.
#[derive(Clone)]
pub struct SshSessions {
    connector: Arc<dyn SshConnector>,
    sessions: Arc<SessionManager>,
}

impl std::fmt::Debug for SshSessions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SshSessions").finish_non_exhaustive()
    }
}

impl SshSessions {
    pub fn new(connector: Arc<dyn SshConnector>, sessions: Arc<SessionManager>) -> Self {
        Self {
            connector,
            sessions,
        }
    }

    /// Connects, authenticates, and starts a shell, then streams its output to
    /// `sink`. A slot is reserved before any network work, so a full session
    /// table fails fast and never leaves a half-open connection.
    pub async fn open(
        &self,
        target: &SshTarget,
        size: TerminalSize,
        sink: impl OutputSink,
        prompter: Arc<dyn Prompter>,
    ) -> Result<SessionId, SshOpenError> {
        self.open_with(target, size, sink, prompter, Arc::default())
            .await
    }

    /// Runs a one-off script on `target`, such as adding a key to
    /// `authorized_keys`. No session is kept.
    pub async fn run_script(
        &self,
        target: &SshTarget,
        prompter: Arc<dyn Prompter>,
        credentials: Arc<Credentials>,
        script: &str,
    ) -> Result<ScriptOutcome, ConnectError> {
        self.connector
            .run_script(target, prompter, credentials, script)
            .await
    }

    /// As [`SshSessions::open`], with a vault identity's credentials.
    pub async fn open_with(
        &self,
        target: &SshTarget,
        size: TerminalSize,
        sink: impl OutputSink,
        prompter: Arc<dyn Prompter>,
        credentials: Arc<Credentials>,
    ) -> Result<SessionId, SshOpenError> {
        self.open_for(
            target,
            sink,
            None,
            self.connector
                .connect_with(target, size, prompter, credentials),
        )
        .await
    }

    async fn open_for(
        &self,
        target: &SshTarget,
        sink: impl OutputSink,
        host: Option<SavedHost>,
        connect: impl Future<Output = Result<TerminalStream, ConnectError>>,
    ) -> Result<SessionId, SshOpenError> {
        let slot = self.sessions.reserve()?;
        let stream = connect.await?;
        Ok(self.sessions.attach(
            slot,
            stream,
            sink,
            SessionMeta {
                kind: SessionKind::Ssh,
                host,
                transfers: target.session.encoding == Encoding::Utf8,
            },
        ))
    }

    /// Opens a shell on a saved host, on a connection of its own; SFTP
    /// and forwards never share it (see `Connections`).
    pub async fn open_saved(
        &self,
        dial: DialPermit<'_>,
        login: &Login,
        size: TerminalSize,
        sink: impl OutputSink,
        prompter: Arc<dyn Prompter>,
    ) -> Result<SessionId, SshOpenError> {
        let target = &login.target;
        self.open_for(target, sink, Some(login.saved()), async {
            let connection = dial
                .connect(
                    login,
                    prompter,
                    Arc::clone(&login.credentials),
                    target.session.forward_agent,
                )
                .await?;
            connection.open_shell(size, &target.session).await
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use tokio::sync::mpsc;

    use super::*;
    use crate::fakes::{login, prompter};
    use crate::ports::{
        BoxFuture, ConnectError, ForwardHandle, ScriptOutcome, SftpPort, SinkClosed, SshConnection,
        TerminalStream, Terminator, TunnelError,
    };
    use crate::{Connections, SessionConfig};

    struct Quiet;

    impl OutputSink for Quiet {
        fn send_output(&self, _batch: Vec<u8>) -> Result<(), SinkClosed> {
            Ok(())
        }

        fn send_exit(&self, _code: Option<u32>) {}
    }

    struct Nothing;

    impl Terminator for Nothing {
        fn terminate(&self) {}
    }

    /// Opens a shell that says nothing.
    struct Shells(
        Option<mpsc::UnboundedSender<tokio::sync::oneshot::Sender<Result<(), ConnectError>>>>,
    );

    impl SshConnector for Shells {
        fn connection<'a>(
            &'a self,
            _target: &'a SshTarget,
            _prompter: Arc<dyn Prompter>,
            _credentials: Arc<Credentials>,
            _forward_agent: bool,
        ) -> BoxFuture<'a, Result<Arc<dyn SshConnection>, ConnectError>> {
            Box::pin(async move {
                if let Some(started) = &self.0 {
                    let (finish, result) = tokio::sync::oneshot::channel();
                    started.send(finish).unwrap();
                    result.await.map_err(|_| ConnectError::Cancelled)??;
                }
                Ok(Arc::new(Self(None)) as Arc<dyn SshConnection>)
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

    impl SshConnection for Shells {
        fn open_shell<'a>(
            &'a self,
            _size: TerminalSize,
            _options: &'a tauminus_domain::SessionOptions,
        ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>> {
            Box::pin(async {
                let (input, mut drain) = mpsc::channel(8);
                let (keep, events) = mpsc::channel(8);
                tokio::spawn(async move {
                    let _keep = keep;
                    while drain.recv().await.is_some() {}
                });
                Ok(TerminalStream {
                    input,
                    events,
                    terminator: Box::new(Nothing),
                })
            })
        }

        fn start_forward<'a>(
            &'a self,
            _forward: &'a tauminus_domain::Forward,
        ) -> BoxFuture<'a, Result<ForwardHandle, TunnelError>> {
            Box::pin(async { Err(TunnelError::Closed) })
        }

        fn open_control<'a>(
            &'a self,
            _command: &'a str,
        ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>> {
            Box::pin(async { Err(ConnectError::Cancelled) })
        }

        fn open_sftp(&self) -> BoxFuture<'_, Result<Arc<dyn SftpPort>, ConnectError>> {
            Box::pin(async { Err(ConnectError::Cancelled) })
        }

        fn is_open(&self) -> bool {
            true
        }

        fn closed(&self) -> BoxFuture<'_, ()> {
            Box::pin(std::future::pending())
        }
    }

    #[tokio::test]
    async fn a_saved_host_s_session_records_its_login_and_an_ad_hoc_one_none() {
        let manager = Arc::new(SessionManager::new(SessionConfig::default()));
        let ssh = SshSessions::new(Arc::new(Shells(None)), Arc::clone(&manager));
        let connections = Connections::new(Arc::new(Shells(None)));
        let saved = login("db", "db.example");
        let id = ssh
            .open_saved(
                connections.reserve_dial(&saved.host).await.unwrap(),
                &saved,
                TerminalSize::default(),
                Quiet,
                prompter(),
            )
            .await
            .unwrap();
        assert_eq!(manager.meta(id).unwrap().host, Some(saved.saved()));
        let ad_hoc = ssh
            .open(&saved.target, TerminalSize::default(), Quiet, prompter())
            .await
            .unwrap();
        assert_eq!(manager.meta(ad_hoc).unwrap().host, None);
    }

    #[tokio::test]
    async fn six_saved_dials_queue_the_seventh_and_cancellation_releases_admission() {
        async fn waits(mut future: std::pin::Pin<&mut impl Future>) {
            std::future::poll_fn(|cx| {
                assert!(future.as_mut().poll(cx).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
        }
        let manager = Arc::new(SessionManager::new(SessionConfig::default()));
        let (started, mut attempts) = mpsc::unbounded_channel();
        let connector = Arc::new(Shells(Some(started)));
        let ssh = SshSessions::new(Arc::clone(&connector) as Arc<dyn SshConnector>, manager);
        let connections = Connections::new(connector);
        let saved = login("db", "db.example");
        let other = login("web", "web.example");
        let open = |saved: &Login| {
            let saved = saved.clone();
            let ssh = &ssh;
            let connections = &connections;
            async move {
                let permit = connections.reserve_dial(&saved.host).await.unwrap();
                ssh.open_saved(permit, &saved, TerminalSize::default(), Quiet, prompter())
                    .await
            }
        };
        let mut six = (0..6).map(|_| Box::pin(open(&saved))).collect::<Vec<_>>();
        for started in &mut six {
            waits(started.as_mut()).await;
        }
        let leases = (0..6)
            .map(|_| attempts.try_recv().unwrap())
            .collect::<Vec<_>>();
        let mut seventh = Box::pin(open(&saved));
        waits(seventh.as_mut()).await;
        assert!(attempts.try_recv().is_err());
        drop(seventh);
        let mut eighth = Box::pin(open(&saved));
        waits(eighth.as_mut()).await;
        let mut independent = Box::pin(open(&other));
        waits(independent.as_mut()).await;
        attempts.try_recv().unwrap().send(Ok(())).unwrap();
        independent.await.unwrap();
        assert!(attempts.try_recv().is_err());
        drop(six.pop());
        assert!(leases[5].is_closed());
        waits(eighth.as_mut()).await;
        attempts.try_recv().unwrap().send(Ok(())).unwrap();
        eighth.await.unwrap();
        assert!(attempts.try_recv().is_err());
    }
}

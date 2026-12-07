// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::future::Future;
use std::sync::Arc;

use tauminus_domain::{
    Encoding, SavedHost, SessionId, SessionKind, SessionMeta, SessionOptions, SshTarget,
    TerminalSize,
};
use thiserror::Error;

use crate::connections::{DialPermit, Login};
use crate::ports::{
    ConnectError, Credentials, KeyReplacement, OutputSink, Prompter, ScriptOutcome, SshConnector,
    TerminalStream,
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

    /// Signs in to `login` once and closes the connection: the test of a
    /// host before it is saved. `replace` is the changed host key the user
    /// chose to replace, as [`SshConnector::probe`] takes it.
    ///
    /// # Errors
    /// Why the sign-in failed.
    pub async fn probe(
        &self,
        login: &Login,
        prompter: Arc<dyn Prompter>,
        replace: Option<&KeyReplacement>,
    ) -> Result<(), ConnectError> {
        let probe = self.connector.probe(
            &login.target,
            prompter,
            Arc::clone(&login.credentials),
            replace,
        );
        let mut probe = std::pin::pin!(probe);
        tokio::select! {
            biased;
            () = login.sign_in_changed() => Err(ConnectError::LoginChanged),
            result = std::future::poll_fn(|cx| {
                let _authorized = login.sign_in_guards()?;
                probe.as_mut().poll(cx)
            }) => result,
        }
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

    /// Reserves a slot before any network work, so a full session table
    /// fails fast and never leaves a half-open connection, then streams the
    /// shell's output to `sink`.
    async fn open_for(
        &self,
        target: &SshTarget,
        sink: impl OutputSink,
        host: SavedHost,
        agent: bool,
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
                host: Some(host),
                transfers: target.session.encoding == Encoding::Utf8,
                agent,
                tmux_client: false,
                software_flow: false,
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
        self.open_for(target, sink, login.saved(), false, async {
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

    /// As [`SshSessions::open_saved`], for an agent session: no agent
    /// forwarding, on the connection or the channel, whatever the host's
    /// setting, and the session is flagged so no password is filled into it
    /// (spec 27-R8, ADR 0038).
    pub async fn open_agent(
        &self,
        dial: DialPermit<'_>,
        login: &Login,
        size: TerminalSize,
        sink: impl OutputSink,
        prompter: Arc<dyn Prompter>,
    ) -> Result<SessionId, SshOpenError> {
        let target = &login.target;
        let options = agent_options(&target.session);
        self.open_for(target, sink, login.saved(), true, async {
            let connection = dial
                .connect(login, prompter, Arc::clone(&login.credentials), false)
                .await?;
            connection.open_shell(size, &options).await
        })
        .await
    }
}

/// The options of an agent session: the host's, with agent forwarding off.
#[must_use]
pub(crate) fn agent_options(options: &SessionOptions) -> SessionOptions {
    SessionOptions {
        forward_agent: false,
        ..options.clone()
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

    /// Opens a shell that says nothing, and records whether each login
    /// and each shell asked for agent forwarding.
    struct Shells(
        Option<mpsc::UnboundedSender<tokio::sync::oneshot::Sender<Result<(), ConnectError>>>>,
        Arc<std::sync::Mutex<Vec<(&'static str, bool)>>>,
    );

    impl SshConnector for Shells {
        fn connection<'a>(
            &'a self,
            target: &'a SshTarget,
            prompter: Arc<dyn Prompter>,
            credentials: Arc<Credentials>,
            forward_agent: bool,
        ) -> BoxFuture<'a, Result<Arc<dyn SshConnection>, ConnectError>> {
            Box::pin(async move {
                self.1.lock().unwrap().push(("login", forward_agent));
                if credentials.password.is_some() {
                    let question = crate::ports::Prompt::UnknownHostKey {
                        host: target.destination.host.to_string(),
                        port: target.destination.port,
                        algorithm: "ssh-ed25519".into(),
                        fingerprint: "test fingerprint".into(),
                        certificate_expected: false,
                    };
                    if !matches!(
                        prompter.ask(question).await,
                        crate::ports::Answer::TrustHostKey { .. }
                    ) {
                        return Err(ConnectError::Cancelled);
                    }
                }
                if let Some(started) = &self.0 {
                    let (finish, result) = tokio::sync::oneshot::channel();
                    started.send(finish).unwrap();
                    result.await.map_err(|_| ConnectError::Cancelled)??;
                }
                Ok(Arc::new(Self(None, Arc::clone(&self.1))) as Arc<dyn SshConnection>)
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
            options: &'a SessionOptions,
        ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>> {
            self.1
                .lock()
                .unwrap()
                .push(("shell", options.forward_agent));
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
    async fn vault_lock_retires_a_draft_probe_waiting_for_confirmation() {
        use crate::connections::Draft;
        use crate::vault::{
            IdentityInput,
            tests::{secret, vault},
        };
        struct Confirm(mpsc::UnboundedSender<tokio::sync::oneshot::Sender<crate::ports::Answer>>);
        impl Prompter for Confirm {
            fn ask(&self, question: crate::ports::Prompt) -> BoxFuture<'_, crate::ports::Answer> {
                assert!(matches!(
                    question,
                    crate::ports::Prompt::UnknownHostKey { .. }
                ));
                let (respond, answer) = tokio::sync::oneshot::channel();
                self.0.send(respond).unwrap();
                Box::pin(async { answer.await.unwrap_or(crate::ports::Answer::Cancel) })
            }
        }
        let (_, vault) = vault();
        vault.create(secret("test passphrase")).await.unwrap();
        let id = vault
            .save_identity(IdentityInput {
                name: "Test identity".into(),
                password: Some(secret("test credential")),
                ..IdentityInput::default()
            })
            .await
            .unwrap();
        let base = login("db", "db.example");
        let draft = Draft {
            host: base.host,
            target: base.target,
            identity: Some(tauminus_domain::IdentityId::parse(&id).unwrap()),
        };
        let saved = Login::for_draft(draft.clone(), &vault).await.unwrap();
        let without_identity = Login::for_draft(
            Draft {
                identity: None,
                ..draft
            },
            &vault,
        )
        .await
        .unwrap();
        let (asking, mut prompts) = mpsc::unbounded_channel();
        let (started, mut authentication_attempts) = mpsc::unbounded_channel();
        let ssh = SshSessions::new(
            Arc::new(Shells(Some(started), Arc::default())),
            Arc::new(SessionManager::new(SessionConfig::default())),
        );
        let probe = ssh.probe(&saved, Arc::new(Confirm(asking)), None);
        tokio::pin!(probe);
        let confirmation = tokio::select! {
            result = &mut probe => panic!("probe ended before confirmation: {result:?}"),
            pending = prompts.recv() => pending.unwrap(),
        };
        vault.lock().await;
        confirmation
            .send(crate::ports::Answer::TrustHostKey { remember: true })
            .unwrap();
        assert!(matches!(probe.await, Err(ConnectError::LoginChanged)));
        assert!(authentication_attempts.try_recv().is_err());
        assert!(without_identity.sign_in_guards().is_ok());
    }

    #[tokio::test]
    async fn a_probe_waiting_for_sign_in_stops_if_approval_changes() {
        let (started, mut attempts) = mpsc::unbounded_channel();
        let ssh = SshSessions::new(
            Arc::new(Shells(Some(started), Arc::default())),
            Arc::new(SessionManager::new(SessionConfig::default())),
        );
        let (revision, current) = tokio::sync::watch::channel(0);
        let saved = login("db", "db.example").with_sign_in_sources([current]);
        let probe = ssh.probe(&saved, prompter(), None);
        tokio::pin!(probe);
        let finish = tokio::select! {
            result = &mut probe => panic!("probe completed before approval changed: {result:?}"),
            seen = attempts.recv() => seen.unwrap(),
        };
        revision.send(1).unwrap();
        assert!(matches!(probe.await, Err(ConnectError::LoginChanged)));
        assert!(finish.send(Ok(())).is_err());
        let unstable = login("db", "db.example").with_sign_in_sources([revision.subscribe()]);
        assert!(matches!(
            ssh.probe(&unstable, prompter(), None).await,
            Err(ConnectError::LoginChanged)
        ));
        assert!(attempts.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_saved_host_s_session_records_its_login() {
        let manager = Arc::new(SessionManager::new(SessionConfig::default()));
        let ssh = SshSessions::new(Arc::new(Shells(None, Arc::default())), Arc::clone(&manager));
        let connections = Connections::new(Arc::new(Shells(None, Arc::default())));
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
        let connector = Arc::new(Shells(Some(started), Arc::default()));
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

    #[tokio::test]
    async fn an_agent_session_forwards_no_agent_even_when_the_host_does() {
        let manager = Arc::new(SessionManager::new(SessionConfig::default()));
        let connector = Arc::new(Shells(None, Arc::default()));
        let ssh = SshSessions::new(
            Arc::clone(&connector) as Arc<dyn SshConnector>,
            Arc::clone(&manager),
        );
        let connections = Connections::new(Arc::clone(&connector) as Arc<dyn SshConnector>);
        let mut saved = login("db", "db.example");
        saved.target.session.forward_agent = true;

        let plain = ssh
            .open_saved(
                connections.reserve_dial(&saved.host).await.unwrap(),
                &saved,
                TerminalSize::default(),
                Quiet,
                prompter(),
            )
            .await
            .unwrap();
        let agent = ssh
            .open_agent(
                connections.reserve_dial(&saved.host).await.unwrap(),
                &saved,
                TerminalSize::default(),
                Quiet,
                prompter(),
            )
            .await
            .unwrap();

        assert_eq!(
            *connector.1.lock().unwrap(),
            [
                ("login", true),
                ("shell", true),
                ("login", false),
                ("shell", false)
            ]
        );
        assert!(!manager.meta(plain).unwrap().agent);
        assert!(manager.meta(agent).unwrap().agent);
        assert!(
            saved.target.session.forward_agent,
            "the host keeps its setting"
        );
    }
}

// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::future::{pending, ready};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use russh::keys::{Algorithm, PrivateKey, PublicKeyOrCertificate};
use russh::{ChannelId, Sig, client, server};
use tauminus_app::ports::{Answer, Prompt, Prompter};
use tauminus_domain::{AuthOptions, Endpoint, HostName, Route, SshTarget, UserName};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::time::{sleep, timeout};

use super::*;
use crate::{AgentSource, HostKeyStore, RusshConnector};

mod herdr;

struct TestClient;

impl client::Handler for TestClient {
    type Error = russh::Error;

    fn check_server_key(
        &mut self,
        _: &PublicKeyOrCertificate,
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send {
        ready(Ok(true))
    }
}

struct Fixture {
    opening: Notify,
    allow_open: Notify,
    started: Notify,
    subsystems: AtomicUsize,
    closed: Notify,
    delayed_slot: Option<DelayedSlot>,
    connection_open: watch::Sender<bool>,
    hold_open: bool,
    never_reply: bool,
    open_delay: Duration,
    /// Whether the server runs an SFTP subsystem.
    sftp: bool,
}

impl Default for Fixture {
    fn default() -> Self {
        Self {
            opening: Notify::new(),
            allow_open: Notify::new(),
            started: Notify::new(),
            subsystems: AtomicUsize::new(0),
            closed: Notify::new(),
            delayed_slot: None,
            connection_open: watch::channel(false).0,
            hold_open: false,
            never_reply: false,
            open_delay: Duration::ZERO,
            sftp: false,
        }
    }
}

/// A server that keeps its slot occupied for two open attempts after CLOSE.
#[derive(Default)]
struct DelayedSlot {
    reply_delay: Duration,
    remaining: AtomicUsize,
    refused_opens: AtomicUsize,
    commands: AtomicUsize,
}

struct TestServer(Arc<Fixture>);

impl server::Handler for TestServer {
    type Error = russh::Error;

    fn auth_none(
        &mut self,
        _: &str,
    ) -> impl Future<Output = Result<server::Auth, Self::Error>> + Send {
        ready(Ok(server::Auth::Accept))
    }

    async fn channel_open_session(
        &mut self,
        _: Channel<server::Msg>,
        reply: server::ChannelOpenHandle,
        _: &mut server::Session,
    ) -> Result<(), Self::Error> {
        self.0.opening.notify_one();
        if self.0.hold_open {
            self.0.allow_open.notified().await;
        } else if self.0.never_reply {
            pending::<()>().await;
        } else if !self.0.open_delay.is_zero() {
            sleep(self.0.open_delay).await;
        }
        if let Some(slot) = &self.0.delayed_slot
            && let Ok(remaining) =
                slot.remaining
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
        {
            let reason = if remaining == 2 {
                russh::ChannelOpenFailure::ConnectFailed
            } else {
                russh::ChannelOpenFailure::ResourceShortage
            };
            slot.refused_opens.fetch_add(1, Ordering::Relaxed);
            if !slot.reply_delay.is_zero() {
                sleep(slot.reply_delay).await;
            }
            reply.reject(reason).await;
            return Ok(());
        }
        reply.accept().await;
        Ok(())
    }

    fn channel_close(
        &mut self,
        _: ChannelId,
        _: &mut server::Session,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send {
        if let Some(slot) = &self.0.delayed_slot {
            slot.remaining.store(2, Ordering::Relaxed);
        }
        self.0.closed.notify_one();
        ready(Ok(()))
    }

    /// Without SFTP, as an OpenSSH without a `Subsystem sftp` line, the
    /// server refuses the request. With it, it accepts and says nothing
    /// more here: no SFTP server answers the handshake.
    fn subsystem_request(
        &mut self,
        channel: ChannelId,
        _: &str,
        session: &mut server::Session,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.0.subsystems.fetch_add(1, Ordering::Relaxed);
        ready(if self.0.sftp {
            session.channel_success(channel)
        } else {
            session.channel_failure(channel)
        })
    }

    async fn exec_request(
        &mut self,
        channel: ChannelId,
        command: &[u8],
        session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        session.channel_success(channel)?;
        if let Some(slot) = &self.0.delayed_slot {
            slot.commands.fetch_add(1, Ordering::Relaxed);
        }
        self.0.started.notify_one();
        if command.starts_with(b"sh -c 'dir=") {
            let command = std::str::from_utf8(command).unwrap();
            session.data(channel, b"banner\0tm".as_slice())?;
            let reply = if command.contains("/removed")
                || command.contains(r"\0057\0162\0145\0155\0157\0166\0145\0144")
            {
                b"dir:1\0".as_slice()
            } else {
                b"dir:0\0prompt".as_slice()
            };
            session.data(channel, reply)?;
            session.exit_status_request(channel, 0)?;
            session.close(channel)?;
            return Ok(());
        }
        if command == b"wait" {
            return Ok(());
        }
        if command == b"slow" {
            sleep(Duration::from_millis(600)).await;
        }
        if command == b"pager" {
            session.extended_data(channel, 1, b"Starting session\n".as_slice())?;
            session.data(channel, b"native".as_slice())?;
            session.exit_status_request(channel, 0)?;
            session.close(channel)?;
            return Ok(());
        }
        session.data(channel, b"abc".as_slice())?;
        session.extended_data(
            channel,
            1,
            b"stderr should not count toward stdout".as_slice(),
        )?;
        match command {
            b"missing" => session.close(channel)?,
            b"signal" => {
                session.eof(channel)?;
                session.exit_signal_request(channel, Sig::TERM, false, "", "")?;
            }
            b"status-first" => {
                session.exit_status_request(channel, 0)?;
                session.eof(channel)?;
            }
            _ => {
                session.eof(channel)?;
                session.exit_status_request(channel, 0)?;
            }
        }
        Ok(())
    }
}

fn server_config() -> Arc<server::Config> {
    let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
    Arc::new(server::Config {
        keys: vec![key],
        ..server::Config::default()
    })
}

async fn client(fixture: Arc<Fixture>) -> Arc<Handle<TestClient>> {
    let (left, right) = tokio::io::duplex(64 * 1024);
    let config = server_config();
    tokio::spawn(async move {
        let server = server::run_stream(config, right, TestServer(fixture))
            .await
            .unwrap();
        let _ = server.await;
    });
    let mut client = client::connect_stream(Arc::new(client::Config::default()), left, TestClient)
        .await
        .unwrap();
    assert!(client.authenticate_none("test").await.unwrap().success());
    Arc::new(client)
}

async fn capture(
    client: Arc<Handle<TestClient>>,
    closed: watch::Receiver<bool>,
    command: &str,
    deadline: Duration,
    limit: usize,
) -> Result<ExecCapture, String> {
    let permit = Arc::new(Semaphore::new(1)).acquire_owned().await.unwrap();
    capture_exec(
        &tokio::runtime::Handle::current(),
        Instant::now() + deadline,
        permit,
        closed,
        limit,
        command,
        async move { client.channel_open_session().await },
    )
    .await
}

struct TrustTestHost;

impl Prompter for TrustTestHost {
    fn ask(&self, prompt: Prompt) -> BoxFuture<'_, Answer> {
        assert!(matches!(prompt, Prompt::UnknownHostKey { .. }));
        Box::pin(ready(Answer::TrustHostKey { remember: false }))
    }
}

async fn connected_fixture(fixture: Arc<Fixture>) -> Arc<Connection> {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = server_config();
    tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let session = server::run_stream(config, socket, TestServer(fixture))
            .await
            .unwrap();
        let _ = session.await;
    });
    let target = fixture_target(port);
    let keys = HostKeyStore::new(
        vec![],
        std::env::temp_dir().join(format!(
            "tauminus-no-host-key-{}-{port}",
            std::process::id()
        )),
    );
    let connector = RusshConnector::new(keys, None, AgentSource::None);
    connector
        .connect(
            &target,
            Arc::new(TrustTestHost),
            Arc::default(),
            false,
            None,
        )
        .await
        .unwrap()
}

fn fixture_target(port: u16) -> SshTarget {
    SshTarget::new(
        Endpoint::new(
            UserName::parse("test").unwrap(),
            HostName::parse("127.0.0.1").unwrap(),
            port,
        )
        .unwrap(),
        vec![],
        Route::Direct,
        AuthOptions::default(),
    )
    .unwrap()
}

#[tokio::test]
async fn folder_shells_use_their_own_authenticated_channel_without_sftp() {
    use tauminus_app::ports::TerminalEvent;
    let fixture = Arc::new(Fixture::default());
    let connection = connected_fixture(Arc::clone(&fixture)).await;
    for selected in [false, true] {
        for path in ["/available", "/removed"] {
            let options = SessionOptions {
                folder: Some(HostPath::parse(tauminus_domain::OsFamily::Posix, path).unwrap()),
                shell: selected.then(|| ("/bin/sh".into(), vec!["-l".into()])),
                ..Default::default()
            };
            let answer = connection
                .shell(TerminalSize::new(80, 24).unwrap(), &options)
                .await;
            if path == "/removed" {
                assert!(matches!(answer, Err(ConnectError::FolderUnavailable(_))));
            } else {
                let mut stream = answer.unwrap();
                let mut bytes = Vec::new();
                while let Some(event) = stream.events.recv().await {
                    if let TerminalEvent::Output(chunk) = event {
                        bytes.extend(chunk);
                    }
                }
                assert_eq!(bytes, b"bannerprompt");
            }
        }
    }
    assert_eq!(fixture.subsystems.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn a_server_without_sftp_refuses_the_subsystem_at_once_and_exec_still_works() {
    use tauminus_app::ports::{SshConnection, TerminalEvent};
    let fixture = Arc::new(Fixture::default());
    let connection = connected_fixture(Arc::clone(&fixture)).await;
    for _ in 0..3 {
        // The refusal is read before any handshake, well within a caller's
        // deadline, so the caller can fall back to exec.
        let opened = timeout(Duration::from_secs(1), connection.open_sftp())
            .await
            .expect("the refusal arrives at once");
        let Err(error) = opened else {
            panic!("no SFTP session on a server without the subsystem");
        };
        assert!(
            error.to_string().contains("refused the SFTP subsystem"),
            "{error}"
        );
        // The refused channel was closed, and the server saw it: its
        // session slot is free again.
        timeout(Duration::from_secs(1), fixture.closed.notified())
            .await
            .expect("the server saw the refused channel closed");
    }
    let mut stream = connection.open_stdout_control("pager").await.unwrap();
    assert!(matches!(
        stream.events.recv().await,
        Some(TerminalEvent::Output(_))
    ));
}

#[tokio::test]
async fn repeated_sftp_refusals_then_exec_share_a_slowly_released_slot() {
    use tauminus_app::ports::SshConnection;
    let fixture = Arc::new(Fixture {
        delayed_slot: Some(DelayedSlot::default()),
        ..Fixture::default()
    });
    let connection = connected_fixture(Arc::clone(&fixture)).await;
    for _ in 0..2 {
        let Err(error) = connection.open_sftp().await else {
            panic!("the server has no SFTP subsystem");
        };
        assert!(
            error.to_string().contains("refused the SFTP subsystem"),
            "{error}"
        );
    }
    let output = connection
        .exec_capture("ok", Duration::from_secs(2), 32)
        .await
        .unwrap();
    assert_eq!(output.stdout, b"abc");
    let slot = fixture.delayed_slot.as_ref().unwrap();
    assert_eq!(slot.refused_opens.load(Ordering::Relaxed), 4);
    assert_eq!(slot.commands.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn a_late_capacity_reply_still_allows_one_final_open() {
    use tauminus_app::ports::SshConnection;
    let fixture = Arc::new(Fixture {
        delayed_slot: Some(DelayedSlot {
            reply_delay: SFTP_CLOSE_GRACE + Duration::from_millis(50),
            ..DelayedSlot::default()
        }),
        ..Fixture::default()
    });
    let connection = connected_fixture(Arc::clone(&fixture)).await;
    assert!(connection.open_sftp().await.is_err());
    fixture.closed.notified().await;
    let slot = fixture.delayed_slot.as_ref().unwrap();
    slot.remaining.store(1, Ordering::Relaxed);
    let output = connection
        .exec_capture("ok", Duration::from_secs(6), 32)
        .await
        .unwrap();
    assert_eq!(output.stdout, b"abc");
    assert_eq!(slot.refused_opens.load(Ordering::Relaxed), 1);
    assert_eq!(slot.commands.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn a_late_capacity_reply_cannot_restart_an_expired_exec() {
    use tauminus_app::ports::SshConnection;
    let fixture = Arc::new(Fixture {
        delayed_slot: Some(DelayedSlot {
            reply_delay: Duration::from_millis(400),
            ..DelayedSlot::default()
        }),
        ..Fixture::default()
    });
    let connection = connected_fixture(Arc::clone(&fixture)).await;
    assert!(connection.open_sftp().await.is_err());
    fixture.closed.notified().await;
    let slot = fixture.delayed_slot.as_ref().unwrap();
    slot.remaining.store(usize::MAX, Ordering::Relaxed);
    let error = connection
        .exec_capture("ok", Duration::from_millis(150), 32)
        .await
        .unwrap_err();
    assert_eq!(error, EXEC_TIMEOUT);
    // Wait for the outstanding open to settle before counting the attempts.
    let _permits = timeout(
        Duration::from_secs(2),
        connection
            .exec_opens
            .acquire_many(u32::try_from(MAX_EXEC_OPENS).unwrap()),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(slot.refused_opens.load(Ordering::Relaxed), 1);
    assert_eq!(slot.commands.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn a_permanent_slot_refusal_has_a_bounded_retry_window() {
    use tauminus_app::ports::SshConnection;
    let fixture = Arc::new(Fixture {
        delayed_slot: Some(DelayedSlot::default()),
        ..Fixture::default()
    });
    let connection = connected_fixture(Arc::clone(&fixture)).await;
    let slot = fixture.delayed_slot.as_ref().unwrap();
    // Before any refused subsystem, a capacity error returns immediately.
    slot.remaining.store(usize::MAX, Ordering::Relaxed);
    assert!(connection.open_session().await.is_err());
    assert_eq!(slot.refused_opens.load(Ordering::Relaxed), 1);
    slot.remaining.store(0, Ordering::Relaxed);
    assert!(connection.open_sftp().await.is_err());
    fixture.closed.notified().await;
    slot.remaining.store(usize::MAX, Ordering::Relaxed);
    let before = slot.refused_opens.load(Ordering::Relaxed);
    let result = timeout(Duration::from_secs(4), connection.open_session())
        .await
        .expect("the grace period must end");
    assert!(result.is_err());
    let attempts = slot.refused_opens.load(Ordering::Relaxed) - before;
    assert!((2..=12).contains(&attempts), "{attempts} session opens");
    assert_eq!(slot.commands.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn abandoning_an_exec_after_a_slot_refusal_stops_its_open_retries() {
    use tauminus_app::ports::SshConnection;
    let fixture = Arc::new(Fixture {
        delayed_slot: Some(DelayedSlot::default()),
        ..Fixture::default()
    });
    let connection = connected_fixture(Arc::clone(&fixture)).await;
    assert!(connection.open_sftp().await.is_err());
    fixture.closed.notified().await;
    fixture.opening.notified().await; // Consume the SFTP open's notification.
    let slot = fixture.delayed_slot.as_ref().unwrap();
    slot.remaining.store(usize::MAX, Ordering::Relaxed);
    let owner = Arc::clone(&connection);
    let job =
        tokio::spawn(async move { owner.exec_capture("ok", Duration::from_secs(5), 32).await });
    fixture.opening.notified().await;
    job.abort();
    assert!(job.await.unwrap_err().is_cancelled());
    // The cleanup worker owns its permit until it has processed the refusal.
    let _permits = timeout(
        Duration::from_secs(1),
        connection
            .exec_opens
            .acquire_many(u32::try_from(MAX_EXEC_OPENS).unwrap()),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(slot.refused_opens.load(Ordering::Relaxed), 1);
    assert_eq!(slot.commands.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn an_accepted_subsystem_goes_on_to_the_sftp_handshake() {
    use tauminus_app::ports::SshConnection;
    let connection = connected_fixture(Arc::new(Fixture {
        sftp: true,
        ..Fixture::default()
    }))
    .await;
    // Past the answer, the client waits for the server's SFTP version.
    assert!(
        timeout(Duration::from_millis(300), connection.open_sftp())
            .await
            .is_err(),
        "an accepted subsystem is not refused"
    );
}

#[tokio::test]
async fn pager_control_reads_stdout_despite_startup_diagnostics() {
    use tauminus_app::ports::{SshConnection, TerminalEvent};
    let connection = connected_fixture(Arc::new(Fixture::default())).await;
    let mut stream = connection.open_stdout_control("pager").await.unwrap();
    let mut bytes = Vec::new();
    loop {
        match stream.events.recv().await.unwrap() {
            TerminalEvent::Output(chunk) => bytes.extend(chunk),
            TerminalEvent::Exited { code: Some(0) } => break,
            other => panic!("unexpected event {other:?}"),
        }
    }
    assert_eq!(bytes, b"native");
}

#[tokio::test]
async fn permanently_stalled_opens_are_bounded_and_release_connection_leases() {
    let fixture = Arc::new(Fixture {
        never_reply: true,
        ..Fixture::default()
    });
    let connection = connected_fixture(fixture).await;

    tokio::time::pause();
    let limit = Duration::from_secs(1);
    for _ in 0..2 {
        let start = Instant::now();
        let mut jobs = tokio::task::JoinSet::new();
        for _ in 0..2 * MAX_EXEC_OPENS {
            let connection = Arc::clone(&connection);
            jobs.spawn(async move { connection.exec_capture("wait", limit, 3).await });
        }
        while let Some(result) = jobs.join_next().await {
            assert_eq!(result.unwrap().unwrap_err(), EXEC_TIMEOUT);
        }
        assert!(
            start.elapsed() >= limit && start.elapsed() < limit + Duration::from_millis(50),
            "elapsed: {:?}",
            start.elapsed()
        );
        assert_eq!(connection.exec_opens.available_permits(), 0);
        assert_eq!(Arc::strong_count(&connection), MAX_EXEC_OPENS + 1);
    }
    let weak = Arc::downgrade(&connection);
    drop(connection);
    tokio::time::advance(LATE_CLOSE_GRACE).await;
    timeout(Duration::from_millis(100), async {
        while weak.upgrade().is_some() {
            sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn unused_late_session_recovers_its_permit_on_the_live_connection() {
    let fixture = Arc::new(Fixture {
        hold_open: true,
        ..Fixture::default()
    });
    let connection = connected_fixture(Arc::clone(&fixture)).await;
    let slots = Arc::new(Semaphore::new(1));
    let permit = Arc::clone(&slots).acquire_owned().await.unwrap();
    let owner = Arc::clone(&connection);
    let (answer, reply) = oneshot::channel();
    tokio::spawn(async move {
        let channel = owner.open_session().await.unwrap();
        if let Err(unused) = answer.send(channel) {
            unused.close().await;
        }
        drop(permit);
    });
    fixture.opening.notified().await;
    assert!(timeout(Duration::from_millis(20), reply).await.is_err());
    assert_eq!(slots.available_permits(), 0);
    fixture.allow_open.notify_one();
    timeout(Duration::from_secs(1), fixture.closed.notified())
        .await
        .unwrap();
    let permit = timeout(Duration::from_secs(1), slots.acquire())
        .await
        .unwrap()
        .unwrap();
    assert!(connection.is_open());
    fixture.allow_open.notify_one();
    let output = connection
        .exec_capture("ok", Duration::from_secs(2), 32)
        .await
        .unwrap();
    assert_eq!(output.stdout, b"abc");
    drop(permit);
}

#[tokio::test(start_paused = true)]
async fn stalled_channel_open_is_bounded_and_late_channel_is_closed() {
    let fixture = Arc::new(Fixture {
        hold_open: true,
        ..Fixture::default()
    });
    let client = client(fixture.clone()).await;
    let limit = Duration::from_secs(1);
    let start = Instant::now();
    assert!(
        capture(
            client.clone(),
            fixture.connection_open.subscribe(),
            "wait",
            limit,
            3,
        )
        .await
        .unwrap_err()
        .contains("timed out")
    );
    assert_eq!(start.elapsed(), limit);
    fixture.allow_open.notify_one();
    timeout(limit, fixture.closed.notified()).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn opening_and_running_share_one_deadline() {
    let fixture = Arc::new(Fixture {
        open_delay: Duration::from_millis(600),
        ..Fixture::default()
    });
    let client = client(fixture.clone()).await;
    let limit = Duration::from_secs(1);
    let start = Instant::now();
    assert!(
        capture(
            client.clone(),
            fixture.connection_open.subscribe(),
            "slow",
            limit,
            3,
        )
        .await
        .unwrap_err()
        .contains("timed out")
    );
    assert_eq!(start.elapsed(), limit);
    timeout(limit, fixture.closed.notified()).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn cancelling_open_or_execution_still_closes_the_channel() {
    for hold_open in [true, false] {
        let fixture = Arc::new(Fixture {
            hold_open,
            ..Fixture::default()
        });
        let client = client(fixture.clone()).await;
        let task = tokio::spawn(capture(
            client.clone(),
            fixture.connection_open.subscribe(),
            "wait",
            Duration::from_secs(60),
            3,
        ));
        let ready = if hold_open {
            &fixture.opening
        } else {
            &fixture.started
        };
        timeout(Duration::from_secs(1), ready.notified())
            .await
            .unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        fixture.allow_open.notify_one();
        timeout(Duration::from_secs(1), fixture.closed.notified())
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn captures_both_eof_orders_missing_status_signals_and_only_stdout() {
    let fixture = Arc::new(Fixture::default());
    let client = client(fixture.clone()).await;
    let limit = Duration::from_secs(2);
    for (command, exit_status, signaled) in [
        ("eof-first", Some(0), false),
        ("status-first", Some(0), false),
        ("missing", None, false),
        ("signal", None, true),
    ] {
        assert_eq!(
            capture(
                client.clone(),
                fixture.connection_open.subscribe(),
                command,
                limit,
                3,
            )
            .await
            .unwrap(),
            ExecCapture {
                stdout: b"abc".to_vec(),
                exit_status,
                signaled
            }
        );
    }
    assert_eq!(
        capture(
            client,
            fixture.connection_open.subscribe(),
            "eof-first",
            limit,
            2,
        )
        .await
        .unwrap_err(),
        "remote command output exceeded limit"
    );
}

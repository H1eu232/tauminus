// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Herdr uses the app's detached channel opener. Capture has its own worker,
//! so its cancellation tests cannot observe the lifetime of a Herdr request.

use super::*;
use tauminus_app::ports::{Credentials, ScriptOutcome, SshConnector};
use tauminus_app::{
    Connections, LiveKey, Login, LoginSource, SessionConfig, SessionManager, SshHosts, TmuxSessions,
};
use tauminus_domain::HostId;

struct Existing(Arc<Connection>);

impl SshConnector for Existing {
    fn connection<'a>(
        &'a self,
        _: &'a SshTarget,
        _: Arc<dyn Prompter>,
        _: Arc<Credentials>,
        _: bool,
    ) -> BoxFuture<'a, Result<Arc<dyn SshConnection>, ConnectError>> {
        Box::pin(ready(Ok(self.0.clone() as Arc<dyn SshConnection>)))
    }

    fn run_script<'a>(
        &'a self,
        _: &'a SshTarget,
        _: Arc<dyn Prompter>,
        _: Arc<Credentials>,
        _: &'a str,
    ) -> BoxFuture<'a, Result<ScriptOutcome, ConnectError>> {
        panic!("Herdr uses its existing login's session channels")
    }
}

impl LoginSource for Existing {
    fn login<'a>(&'a self, _: &'a HostId) -> BoxFuture<'a, Result<Login, String>> {
        panic!("Herdr already has its login")
    }

    fn live_key<'a>(&'a self, _: &'a HostId) -> BoxFuture<'a, Result<LiveKey, String>> {
        panic!("Herdr already has its connection")
    }
}

#[derive(Clone, Copy)]
enum Action {
    StartCore,
    ReadSnapshot,
}

/// The real server holds its OPEN reply until the Herdr request has been dropped.
async fn abandon_open(action: Action, refuse: bool) {
    let fixture = Arc::new(Fixture {
        hold_open: true,
        delayed_slot: Some(DelayedSlot::default()),
        ..Fixture::default()
    });
    let connection = connected_fixture(Arc::clone(&fixture)).await;
    fixture.allow_open.notify_one();
    assert!(connection.open_sftp().await.is_err());
    fixture.opening.notified().await;
    fixture.closed.notified().await;
    let slot = fixture.delayed_slot.as_ref().unwrap();
    slot.remaining.store(usize::from(refuse), Ordering::Relaxed);
    {
        let existing = Arc::new(Existing(Arc::clone(&connection)));
        let connections = Arc::new(Connections::new(existing.clone()));
        let access = SshHosts::new(existing, Arc::clone(&connections));
        let host = HostId::parse("herdr").unwrap();
        let caller = async {
            match action {
                Action::StartCore => {
                    let login = Login::new(host.clone(), fixture_target(22), None, Arc::default());
                    let dial = connections.reserve_dial(&host).await.unwrap();
                    let sessions =
                        TmuxSessions::new(Arc::new(SessionManager::new(SessionConfig::default())));
                    let _ = sessions
                        .start_herdr(dial, &login, Arc::new(TrustTestHost), &access)
                        .await;
                }
                Action::ReadSnapshot => {
                    let ssh: Arc<dyn SshConnection> = connection.clone();
                    let _ = access.scan_snapshot_sources(&host, &ssh).await;
                }
            }
        };
        tokio::select! {
            () = caller => panic!("Herdr finished before its channel opened"),
            () = fixture.opening.notified() => {}
        }
    }
    fixture.allow_open.notify_one();
    if !refuse {
        timeout(Duration::from_secs(2), fixture.closed.notified())
            .await
            .expect("server saw the late channel closed");
    }
    // A second OPEN would remain blocked at the gate and keep its worker's lease.
    timeout(Duration::from_secs(2), async {
        while Arc::strong_count(&connection) != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("detached worker finished without another OPEN");
    assert_eq!(
        slot.refused_opens.load(Ordering::Relaxed),
        usize::from(refuse)
    );
    assert_eq!(slot.commands.load(Ordering::Relaxed), 0);
    assert_eq!(
        fixture.subsystems.load(Ordering::Relaxed),
        1,
        "only the initial SFTP request"
    );
    assert!(connection.is_open());
}

#[tokio::test]
async fn cancelled_herdr_does_not_retry_a_delayed_refusal() {
    for action in [Action::StartCore, Action::ReadSnapshot] {
        abandon_open(action, true).await;
    }
}

#[tokio::test]
async fn cancelled_herdr_closes_a_late_session_without_using_it() {
    for action in [Action::StartCore, Action::ReadSnapshot] {
        abandon_open(action, false).await;
    }
}

#[tokio::test]
async fn herdr_codecs_keep_split_legacy_output_and_encode_text_independently() {
    let connection = connected_fixture(Arc::new(Fixture::default())).await;
    let mut output = connection.terminal_codec(Encoding::ShiftJis).unwrap();
    let input = connection.terminal_codec(Encoding::ShiftJis).unwrap();
    assert_eq!(output.decode(&[0x82], false), Vec::<u8>::new());
    assert_eq!(input.encode("\u{3042}"), [0x82, 0xa0]);
    assert_eq!(output.decode(&[0xa0], false), "\u{3042}".as_bytes());
    assert_eq!(output.decode(&[0x82], false), Vec::<u8>::new());
    assert_eq!(output.decode(&[], true), "\u{fffd}".as_bytes());
}

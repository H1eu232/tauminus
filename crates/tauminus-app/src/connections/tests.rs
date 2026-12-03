// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use super::*;
use crate::fakes::{FakeConnector, login, prompter};
use crate::ports::Secret;
use crate::vault::{SecretError, SecretSource};
use tauminus_domain::{SecretRef, SecretSlot};

fn registry(connector: &Arc<FakeConnector>) -> Connections {
    Connections::new(Arc::clone(connector) as Arc<dyn SshConnector>)
}

#[tokio::test]
async fn a_live_connection_is_reused_while_held() {
    let connector = Arc::new(FakeConnector::default());
    let connections = registry(&connector);
    let db = login("db", "db.internal");
    let first = connections.acquire(&db, prompter()).await.unwrap();
    let second = connections.acquire(&db, prompter()).await.unwrap();
    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(connector.logins(), 1);
    drop((first, second));
    connector.made.lock().unwrap().clear();
    // Nothing holds it, so it is gone and the next acquire logs in.
    let _third = connections.acquire(&db, prompter()).await.unwrap();
    assert_eq!(connector.logins(), 2);
}

#[tokio::test]
async fn a_closed_connection_or_a_changed_host_logs_in_again() {
    let connector = Arc::new(FakeConnector::default());
    let connections = registry(&connector);
    let db = login("db", "db.internal");
    let first = connections.acquire(&db, prompter()).await.unwrap();
    connector.made.lock().unwrap()[0]
        .closed
        .store(true, Ordering::Relaxed);
    let second = connections.acquire(&db, prompter()).await.unwrap();
    assert!(!Arc::ptr_eq(&first, &second));
    // The host now points elsewhere: same id, different target.
    let moved = login("db", "db2.internal");
    let third = connections.acquire(&moved, prompter()).await.unwrap();
    assert!(!Arc::ptr_eq(&second, &third));
    // And a different identity is a different login too.
    let mut other = moved.clone();
    other.identity = Some(IdentityId::parse("ops").unwrap());
    let fourth = connections.acquire(&other, prompter()).await.unwrap();
    assert!(!Arc::ptr_eq(&third, &fourth));
    assert_eq!(connector.logins(), 4);
}

#[tokio::test]
async fn a_shared_connection_ignores_pane_channel_options() {
    let connector = Arc::new(FakeConnector::default());
    let connections = registry(&connector);
    let mut db = login("db", "db.internal");
    let first = connections.acquire(&db, prompter()).await.unwrap();
    db.target.session.forward_agent = true;
    let second = connections.acquire(&db, prompter()).await.unwrap();
    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(connector.logins(), 1);
}

#[tokio::test]
async fn acquires_at_once_share_one_login() {
    let connector = Arc::new(FakeConnector {
        delay: Duration::from_millis(50),
        ..FakeConnector::default()
    });
    let connections = Arc::new(registry(&connector));
    let db = login("db", "db.internal");
    let tasks: Vec<_> = (0..8)
        .map(|_| {
            let connections = Arc::clone(&connections);
            let db = db.clone();
            tokio::spawn(async move { connections.acquire(&db, prompter()).await.unwrap() })
        })
        .collect();
    let mut got = Vec::new();
    for task in tasks {
        got.push(task.await.unwrap());
    }
    assert_eq!(connector.logins(), 1);
    assert!(got.iter().all(|c| Arc::ptr_eq(c, &got[0])));
    // Another host does not wait on this one's lock.
    let _web = connections
        .acquire(&login("web", "web.internal"), prompter())
        .await
        .unwrap();
    assert_eq!(connector.logins(), 2);
}

#[tokio::test]
async fn a_failed_login_is_not_kept() {
    let connector = Arc::new(FakeConnector::default());
    let connections = registry(&connector);
    let db = login("db", "db.internal");
    connector.refuse.store(true, Ordering::Relaxed);
    assert!(connections.acquire(&db, prompter()).await.is_err());
    connector.refuse.store(false, Ordering::Relaxed);
    assert!(connections.acquire(&db, prompter()).await.is_ok());
}

#[tokio::test]
async fn a_background_connection_preserves_transport_errors() {
    let connector = Arc::new(FakeConnector::default());
    let connections = registry(&connector);
    let db = login("db", "db.internal");
    connector.unreachable.store(true, Ordering::Relaxed);
    assert!(matches!(
        connections.acquire_background(&db).await,
        Err(BackgroundLoginError::Connect(ConnectError::Timeout { .. }))
    ));
}

#[tokio::test]
async fn an_external_password_reference_requires_interactive_sign_in() {
    #[derive(Default)]
    struct PasswordManager(AtomicUsize);

    impl SecretSource for PasswordManager {
        fn fetch<'a>(
            &'a self,
            _reference: &'a SecretRef,
            _slot: SecretSlot,
        ) -> BoxFuture<'a, Result<Secret, SecretError>> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Box::pin(async { Ok(Secret::new("fake response".into())) })
        }
    }

    let connector = Arc::new(FakeConnector {
        fetch_password: true,
        ..FakeConnector::default()
    });
    let connections = registry(&connector);
    let mut db = login("db", "db.internal");
    let manager = Arc::new(PasswordManager::default());
    let credentials = Arc::make_mut(&mut db.credentials);
    credentials.references.password = Some(SecretRef::OnePassword {
        reference: "op://test/item/password".into(),
    });
    credentials.source = Some(Arc::clone(&manager) as Arc<dyn SecretSource>);

    assert!(matches!(
        connections.acquire_background(&db).await,
        Err(BackgroundLoginError::PromptRequired),
    ));
    assert_eq!(manager.0.load(Ordering::Relaxed), 0);
    assert!(connections.live(&db).is_none());
    assert!(connections.acquire(&db, prompter()).await.is_ok());
    assert_eq!(manager.0.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn acquired_connections_never_forward_the_agent() {
    let connector = Arc::new(FakeConnector::default());
    let connections = registry(&connector);
    let mut agent = login("bastion", "bastion.internal");
    agent.target.session.forward_agent = true;
    let _forward = connections.acquire(&agent, prompter()).await.unwrap();
    assert_eq!(*connector.logins.lock().unwrap(), [false]);
}

#[tokio::test]
async fn a_shared_dial_queued_before_disable_cannot_start_after_enable() {
    let connector = Arc::new(FakeConnector::default());
    let connections = registry(&connector);
    let db = login("db", "db.internal");
    let gate = connections.gate(&db.host);
    let one_login = gate.dialing.lock().await;
    let mut queued = std::pin::pin!(connections.acquire(&db, prompter()));
    poll_fn(|cx| {
        assert!(queued.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    connections.set_disabled(&db.host, true);
    connections.set_disabled(&db.host, false);
    drop(one_login);
    assert!(matches!(queued.await, Err(ConnectError::HostDisabled)));
    assert_eq!(connector.logins(), 0);
}

#[tokio::test]
async fn a_delayed_shared_acquisition_does_not_reuse_a_stale_login() {
    let connector = Arc::new(FakeConnector::default());
    let connections = registry(&connector);
    let db = login("db", "db.internal");
    let live = connections.acquire(&db, prompter()).await.unwrap();
    let (revision, changed) = watch::channel(0);
    let checked = db.with_sign_in_sources([changed]);
    let gate = connections.gate(&checked.host);
    let one_login = gate.dialing.lock().await;
    let mut queued = std::pin::pin!(connections.acquire(&checked, prompter()));
    poll_fn(|cx| {
        assert!(queued.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    revision.send_replace(2);
    drop(one_login);
    assert!(matches!(queued.await, Err(ConnectError::LoginChanged)));
    assert!(live.is_open());
    assert_eq!(connector.logins(), 1);
}

#[tokio::test]
async fn authorization_being_edited_cannot_start_a_dial() {
    let connector = Arc::new(FakeConnector::default());
    let connections = registry(&connector);
    let (_revision, changed) = watch::channel(1);
    let db = login("db", "db.internal").with_sign_in_sources([changed]);
    assert!(matches!(
        connections.acquire(&db, prompter()).await,
        Err(ConnectError::LoginChanged)
    ));
    assert_eq!(connector.logins(), 0);
}

#[tokio::test(start_paused = true)]
async fn private_authentication_observes_disable_before_admission_and_during_auth() {
    let connector = Arc::new(FakeConnector {
        delay: Duration::from_secs(1),
        ..FakeConnector::default()
    });
    let connections = registry(&connector);
    let db = login("db", "db.internal");
    let old_epoch = *connections.gate(&db.host).mode.borrow();
    let mut full = Vec::new();
    for _ in 0..CONNECTS_PER_HOST {
        full.push(connections.reserve_dial(&db.host).await.unwrap());
    }
    let mut queued = std::pin::pin!(connections.reserve_dial(&db.host));
    poll_fn(|cx| {
        assert!(queued.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    connections.set_disabled(&db.host, true);
    assert!(matches!(
        connections.reserve_dial(&db.host).await,
        Err(ConnectError::HostDisabled)
    ));
    connections.set_disabled(&db.host, false);
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(1), queued)
            .await
            .expect("disable retires the queued dial before admission"),
        Err(ConnectError::HostDisabled)
    ));
    assert!(matches!(
        connections.reserve(&db.host, Some(old_epoch)).await,
        Err(ConnectError::HostDisabled)
    ));
    drop(full);

    let permit = connections.reserve_dial(&db.host).await.unwrap();
    let mut attempt =
        std::pin::pin!(permit.connect(&db, prompter(), Arc::clone(&db.credentials), true));
    poll_fn(|cx| {
        assert!(attempt.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    connections.set_disabled(&db.host, true);
    assert!(matches!(attempt.await, Err(ConnectError::HostDisabled)));
    assert_eq!(connector.logins(), 0);
}

#[tokio::test]
async fn a_live_key_rejects_a_revoked_approval_without_dialing() {
    let connector = Arc::new(FakeConnector::default());
    let connections = registry(&connector);
    let db = login("db", "db.internal");
    let live = connections.acquire(&db, prompter()).await.unwrap();
    let admitted = *connections.gate(&db.host).mode.borrow();
    let (approval, changed) = watch::channel(0);
    let key = LiveKey::of(&db).with_sign_in_sources([changed]);
    assert!(Arc::ptr_eq(
        &live,
        &connections
            .authorized_live_by(&key, admitted)
            .unwrap()
            .unwrap()
    ));
    approval.send_replace(2);
    assert!(matches!(
        connections.authorized_live_by(&key, admitted),
        Err(ConnectError::LoginChanged)
    ));
    assert!(live.is_open());
    assert_eq!(connector.logins(), 1);
}

#[tokio::test]
async fn a_live_key_cannot_cross_disable_or_retirement_to_a_new_lease() {
    let connector = Arc::new(FakeConnector::default());
    let connections = registry(&connector);
    let db = login("db", "db.internal");
    let key = LiveKey::of(&db);
    let gate = connections.gate(&db.host);
    let _first = connections.acquire(&db, prompter()).await.unwrap();
    let admitted = *gate.mode.borrow();
    connections.set_disabled(&db.host, true);
    assert!(matches!(
        connections.authorized_live_by(&key, admitted),
        Err(ConnectError::HostDisabled)
    ));
    connections.set_disabled(&db.host, false);
    let _enabled = connections.acquire(&db, prompter()).await.unwrap();
    assert!(matches!(
        connections.authorized_live_by(&key, admitted),
        Err(ConnectError::HostDisabled)
    ));
    let before_retirement = *gate.mode.borrow();
    connections.retire_host(&db.host);
    let recreated = connections.acquire(&db, prompter()).await.unwrap();
    assert!(matches!(
        connections.authorized_live_by(&key, before_retirement),
        Err(ConnectError::HostDisabled)
    ));
    let now = *gate.mode.borrow();
    assert!(Arc::ptr_eq(
        &recreated,
        &connections.authorized_live_by(&key, now).unwrap().unwrap()
    ));
    assert_eq!(connector.logins(), 3);
}

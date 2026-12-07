// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tauminus_domain::{
    Bind, BindAddress, Destination, Forward, ForwardId, ForwardRule, HostName, Label, ProcessName,
};

use super::*;
use crate::connections::Login;
use crate::fakes::{FakeClock, FakeConnector, FakePorts, Fault, login, prompter};
use crate::ports::SshConnector;

fn rule(id: &str, port: u16) -> ForwardRule {
    ForwardRule {
        id: ForwardId::parse(id).unwrap(),
        label: Label::parse(id).unwrap(),
        forward: Forward::Dynamic {
            bind: Bind {
                address: BindAddress::Loopback,
                port,
            },
        },
        auto_start: false,
        project: None,
    }
}

fn local(id: &str, port: u16) -> ForwardRule {
    ForwardRule {
        forward: Forward::Local {
            bind: Bind {
                address: BindAddress::Loopback,
                port,
            },
            to: Destination::new(HostName::parse("dev-box").unwrap(), 3000).unwrap(),
        },
        ..rule(id, port)
    }
}

fn remote(id: &str, port: u16) -> ForwardRule {
    ForwardRule {
        forward: Forward::Remote {
            bind: Bind {
                address: BindAddress::Loopback,
                port,
            },
            to: Destination::new(HostName::parse("localhost").unwrap(), 3000).unwrap(),
        },
        ..rule(id, port)
    }
}

fn ticket(forwards: &Forwards, login: &Login, rule: &str) -> Ticket {
    forwards.ticket(&login.host, &ForwardId::parse(rule).unwrap())
}

struct Rig {
    connector: Arc<FakeConnector>,
    ports: Arc<FakePorts>,
    clock: Arc<FakeClock>,
    forwards: Arc<Forwards>,
}

fn rig(connector: FakeConnector) -> Rig {
    let connector = Arc::new(connector);
    let connections = Arc::new(Connections::new(
        Arc::clone(&connector) as Arc<dyn SshConnector>
    ));
    let ports = Arc::new(FakePorts {
        taken: Arc::clone(&connector.busy),
        ..FakePorts::default()
    });
    let clock = Arc::new(FakeClock::default());
    let forwards = Arc::new(Forwards::with_clock(
        connections,
        Arc::clone(&ports) as Arc<dyn LocalPorts>,
        Arc::clone(&clock) as Arc<dyn Clock>,
    ));
    Rig {
        connector,
        ports,
        clock,
        forwards,
    }
}

fn setup() -> (Arc<FakeConnector>, Arc<Forwards>) {
    let rig = rig(FakeConnector::default());
    (rig.connector, rig.forwards)
}

#[tokio::test]
async fn rules_on_one_host_share_a_login_and_list_their_ports() {
    let (connector, forwards) = setup();
    let db = login("db", "db.internal");
    assert_eq!(
        forwards
            .start(
                &db,
                &rule("socks", 1080),
                ticket(&forwards, &db, "socks"),
                prompter()
            )
            .await
            .unwrap(),
        1080
    );
    let picked = forwards
        .start(
            &db,
            &rule("any", 0),
            ticket(&forwards, &db, "any"),
            prompter(),
        )
        .await
        .unwrap();
    assert_ne!(picked, 0);
    assert_eq!(connector.logins(), 1);
    let list = forwards.list();
    let ports: Vec<_> = list.iter().map(|s| (s.rule.as_str(), s.port)).collect();
    assert_eq!(ports, [("any", Some(picked)), ("socks", Some(1080))]);
}

#[tokio::test]
async fn starting_a_running_rule_again_changes_nothing() {
    let (connector, forwards) = setup();
    let db = login("db", "db.internal");
    forwards
        .start(
            &db,
            &rule("socks", 0),
            ticket(&forwards, &db, "socks"),
            prompter(),
        )
        .await
        .unwrap();
    let port = forwards.list()[0].port;
    forwards
        .start(
            &db,
            &rule("socks", 0),
            ticket(&forwards, &db, "socks"),
            prompter(),
        )
        .await
        .unwrap();
    assert_eq!(forwards.list()[0].port, port);
    assert_eq!(
        connector.made.lock().unwrap()[0]
            .forwards
            .lock()
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn forwarding_reports_only_the_open_authorized_transport_without_dialing() {
    let (connector, forwards) = setup();
    let (changes, approved) = tokio::sync::watch::channel(0);
    let db = login("db", "db.internal").with_sign_in_sources([approved]);
    let rule = rule("socks", 1080);
    forwards
        .start(&db, &rule, ticket(&forwards, &db, "socks"), prompter())
        .await
        .unwrap();
    assert!(forwards.list()[0].transport_connected);
    let connection = Arc::clone(&connector.made.lock().unwrap()[0]);
    connection.closed.store(true, Ordering::Relaxed);
    assert_eq!(forwards.list()[0].phase, Phase::Active);
    assert!(!forwards.list()[0].transport_connected);
    connection.closed.store(false, Ordering::Relaxed);
    changes.send_modify(|value| *value += 2);
    assert!(!forwards.list()[0].transport_connected);
    assert!(forwards.stop(&db.host, &rule.id));
    assert!(forwards.list().is_empty());
    assert_eq!(connector.logins(), 1);
}

#[tokio::test]
async fn a_lost_connection_shows_and_a_restart_logs_in_again() {
    let (connector, forwards) = setup();
    let db = login("db", "db.internal");
    forwards
        .start(
            &db,
            &rule("socks", 1080),
            ticket(&forwards, &db, "socks"),
            prompter(),
        )
        .await
        .unwrap();
    assert!(forwards.list()[0].transport_connected);
    connector.made.lock().unwrap()[0].drop_link();
    assert!(!forwards.list()[0].transport_connected);
    let state = &forwards.list()[0];
    assert_eq!(state.port, None);
    assert_eq!(state.status.ended.as_deref(), Some("the connection closed"));
    forwards
        .start(
            &db,
            &rule("socks", 1080),
            ticket(&forwards, &db, "socks"),
            prompter(),
        )
        .await
        .unwrap();
    assert_eq!(connector.logins(), 2);
    assert_eq!(forwards.list()[0].status.ended, None);
}

#[tokio::test]
async fn a_failed_start_is_listed_with_its_reason_and_stop_forgets() {
    let (connector, forwards) = setup();
    let db = login("db", "db.internal");
    connector.refuse.store(true, Ordering::Relaxed);
    assert!(
        forwards
            .start(
                &db,
                &rule("socks", 1080),
                ticket(&forwards, &db, "socks"),
                prompter()
            )
            .await
            .is_err()
    );
    let state = &forwards.list()[0];
    assert_eq!(state.port, None);
    assert_eq!(state.status.ended.as_deref(), Some("cancelled"));
    assert!(
        !forwards.stop(&db.host, &state.rule),
        "a failed rule was not running"
    );
    assert_eq!(forwards.list(), Vec::new());

    connector.refuse.store(false, Ordering::Relaxed);
    forwards
        .start(&db, &rule("a", 1), ticket(&forwards, &db, "a"), prompter())
        .await
        .unwrap();
    forwards
        .start(
            &login("web", "web"),
            &rule("b", 2),
            ticket(&forwards, &login("web", "web"), "b"),
            prompter(),
        )
        .await
        .unwrap();
    assert!(forwards.stop(&db.host, &ForwardId::parse("a").unwrap()));
    forwards.stop_host(&HostId::parse("web").unwrap());
    assert_eq!(forwards.list(), Vec::new());
}

fn slow_setup() -> (Arc<FakeConnector>, Arc<Forwards>) {
    let rig = rig(FakeConnector {
        delay: std::time::Duration::from_millis(50),
        ..FakeConnector::default()
    });
    (rig.connector, rig.forwards)
}

#[tokio::test]
async fn a_second_start_while_the_first_logs_in_is_refused_and_harms_nothing() {
    let (connector, forwards) = slow_setup();
    let db = login("db", "db.internal");
    let first = {
        let forwards = Arc::clone(&forwards);
        let db = db.clone();
        tokio::spawn(async move {
            forwards
                .start(
                    &db,
                    &rule("pg", 5432),
                    ticket(&forwards, &db, "pg"),
                    prompter(),
                )
                .await
        })
    };
    tokio::task::yield_now().await;
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    let second = forwards
        .start(
            &db,
            &rule("pg", 5432),
            ticket(&forwards, &db, "pg"),
            prompter(),
        )
        .await;
    assert!(matches!(second, Err(StartError::Busy)));
    assert_eq!(first.await.unwrap().unwrap(), 5432);
    assert_eq!(forwards.list()[0].port, Some(5432));
    assert_eq!(connector.made.lock().unwrap()[0].live_forwards(), 1);
}

#[tokio::test]
async fn a_stop_during_the_login_wins() {
    let (connector, forwards) = slow_setup();
    let db = login("db", "db.internal");
    let started = {
        let forwards = Arc::clone(&forwards);
        let db = db.clone();
        tokio::spawn(async move {
            forwards
                .start(
                    &db,
                    &rule("pg", 5432),
                    ticket(&forwards, &db, "pg"),
                    prompter(),
                )
                .await
        })
    };
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    assert!(forwards.stop(&db.host, &ForwardId::parse("pg").unwrap()));
    assert!(matches!(started.await.unwrap(), Err(StartError::Stopped)));
    assert_eq!(forwards.list(), Vec::new());
    assert_eq!(connector.made.lock().unwrap()[0].live_forwards(), 0);
    // Let the connection go, so the next start logs in again.
    connector.made.lock().unwrap().clear();

    // The same for deleting the host.
    let started = {
        let forwards = Arc::clone(&forwards);
        let db = db.clone();
        tokio::spawn(async move {
            forwards
                .start(
                    &db,
                    &rule("pg", 5432),
                    ticket(&forwards, &db, "pg"),
                    prompter(),
                )
                .await
        })
    };
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    forwards.stop_host(&db.host);
    assert!(matches!(started.await.unwrap(), Err(StartError::Stopped)));
    assert_eq!(forwards.list(), Vec::new());
}

#[tokio::test]
async fn a_rule_read_before_a_stop_never_starts() {
    let (connector, forwards) = setup();
    let db = login("db", "db.internal");
    // An auto-start took its ticket and read the rule; then an edit
    // removed the rule, before anything ran.
    let stale = ticket(&forwards, &db, "pg");
    assert!(!forwards.stop(&db.host, &ForwardId::parse("pg").unwrap()));
    let started = forwards
        .start(&db, &rule("pg", 5432), stale, prompter())
        .await;
    assert!(matches!(started, Err(StartError::Stopped)));
    assert_eq!(connector.logins(), 0, "no login for a rule that is gone");
    // The same after the host is deleted.
    let stale = ticket(&forwards, &db, "pg");
    forwards.stop_host(&db.host);
    let started = forwards
        .start(&db, &rule("pg", 5432), stale, prompter())
        .await;
    assert!(matches!(started, Err(StartError::Stopped)));
    // A fresh ticket starts it.
    let fresh = ticket(&forwards, &db, "pg");
    forwards
        .start(&db, &rule("pg", 5432), fresh, prompter())
        .await
        .unwrap();
}

#[tokio::test]
async fn a_start_stopped_and_started_again_keeps_the_second() {
    let (connector, forwards) = slow_setup();
    let db = login("db", "db.internal");
    let spawn_start = |port: u16| {
        let forwards = Arc::clone(&forwards);
        let db = db.clone();
        tokio::spawn(async move {
            let ticket = ticket(&forwards, &db, "pg");
            forwards
                .start(&db, &rule("pg", port), ticket, prompter())
                .await
        })
    };
    let first = spawn_start(5432);
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    assert!(forwards.stop(&db.host, &ForwardId::parse("pg").unwrap()));
    let second = spawn_start(6543);
    assert!(matches!(first.await.unwrap(), Err(StartError::Stopped)));
    assert_eq!(second.await.unwrap().unwrap(), 6543);
    let states = forwards.list();
    assert_eq!(states.len(), 1);
    assert_eq!(states[0].port, Some(6543));
    let live: usize = connector
        .made
        .lock()
        .unwrap()
        .iter()
        .map(|c| c.live_forwards())
        .sum();
    assert_eq!(live, 1, "the first start's forward was let go");
}

#[tokio::test]
async fn a_host_that_points_elsewhere_restarts_its_rule() {
    let (connector, forwards) = setup();
    let db = login("db", "db.internal");
    forwards
        .start(
            &db,
            &rule("pg", 5432),
            ticket(&forwards, &db, "pg"),
            prompter(),
        )
        .await
        .unwrap();
    let moved = login("db", "db2.internal");
    forwards
        .start(
            &moved,
            &rule("pg", 5432),
            ticket(&forwards, &moved, "pg"),
            prompter(),
        )
        .await
        .unwrap();
    assert_eq!(connector.logins(), 2, "a login to the new address");
    let live: usize = connector
        .made
        .lock()
        .unwrap()
        .iter()
        .map(|c| c.live_forwards())
        .sum();
    assert_eq!(live, 1);
}

#[tokio::test]
async fn a_host_moved_after_it_was_resolved_starts_nothing_on_the_old_login() {
    let (connector, forwards) = setup();
    let db = login("db", "db.internal");
    // The shell resolved the host, then an edit moved it.
    let mark = forwards.host_mark(&db.host);
    forwards.stop_host(&db.host);
    let id = ForwardId::parse("pg").unwrap();
    let ticket = forwards.ticket_since(&db.host, &id, mark);
    let started = forwards
        .start(&db, &rule("pg", 5432), ticket, prompter())
        .await;
    assert!(matches!(started, Err(StartError::Stopped)));
    assert_eq!(connector.logins(), 0);
}

async fn go(rig: &Rig, db: &Login, rule: &ForwardRule) -> Result<u16, StartError> {
    let ticket = ticket(&rig.forwards, db, rule.id.as_str());
    rig.forwards.start(db, rule, ticket, prompter()).await
}

async fn apply(rig: &Rig, db: &Login, rule: &ForwardRule) -> Result<u16, StartError> {
    let ticket = ticket(&rig.forwards, db, rule.id.as_str());
    rig.forwards.apply(db, rule, ticket, prompter()).await
}

fn state(rig: &Rig, id: &str) -> RuleState {
    rig.forwards
        .list()
        .into_iter()
        .find(|s| s.rule.as_str() == id)
        .unwrap()
}

fn rule_id(id: &str) -> ForwardId {
    ForwardId::parse(id).unwrap()
}

/// Waits (in virtual time) for the first probe of `id` to land.
async fn settle(rig: &Rig, id: &str) -> ServiceState {
    for _ in 0..20_000 {
        let service = state(rig, id).service;
        if service != ServiceState::NotChecked {
            return service;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    panic!("no probe answered for {id}");
}

fn first_connection(rig: &Rig) -> Arc<crate::fakes::FakeConnection> {
    Arc::clone(&rig.connector.made.lock().unwrap()[0])
}

fn asked(rig: &Rig) -> usize {
    rig.connector.service.asked.load(Ordering::Relaxed)
}

#[tokio::test]
async fn a_busy_local_port_names_its_owner_and_suggests_a_free_one() {
    let rig = rig(FakeConnector::default());
    let db = login("db", "db.internal");
    rig.connector
        .busy
        .lock()
        .unwrap()
        .extend([8080, 8081, 8082]);
    rig.ports.owners.lock().unwrap().insert(8080, "node".into());
    let Err(StartError::PortInUse(conflict)) = go(&rig, &db, &local("web", 8080)).await else {
        panic!("expected PortInUse");
    };
    assert_eq!(conflict.port, 8080);
    assert_eq!(
        conflict.owner,
        PortOwner::Process(ProcessName::new("node").unwrap())
    );
    assert_eq!(conflict.suggestion, Some(8083));
    assert!((8081..=8130).contains(&8083));
    // One owner lookup, and a bind per port tried: three here.
    assert_eq!(rig.ports.owner_lookups.load(Ordering::Relaxed), 1);
    assert_eq!(rig.ports.free_checks.load(Ordering::Relaxed), 3);
    let shown = state(&rig, "web");
    assert_eq!(shown.phase, Phase::Failed);
    assert_eq!(shown.failure, Some(Failure::PortInUse(conflict)));
    assert!(shown.status.ended.unwrap().contains("node"));
    // Another port is accepted, and the failed entry gives way.
    assert_eq!(go(&rig, &db, &local("web", 8083)).await.unwrap(), 8083);
    let shown = state(&rig, "web");
    assert_eq!((shown.phase, shown.failure), (Phase::Active, None));
}

#[tokio::test]
async fn a_busy_port_with_no_free_port_in_the_next_fifty_has_no_suggestion() {
    let rig = rig(FakeConnector::default());
    let db = login("db", "db.internal");
    rig.connector.busy.lock().unwrap().extend(8080..=8130);
    let Err(StartError::PortInUse(conflict)) = go(&rig, &db, &local("web", 8080)).await else {
        panic!("expected PortInUse");
    };
    assert_eq!(conflict.suggestion, None);
    assert_eq!(rig.ports.free_checks.load(Ordering::Relaxed), 50);
}

#[tokio::test]
async fn an_unknown_owner_reads_unknown() {
    let rig = rig(FakeConnector::default());
    let db = login("db", "db.internal");
    rig.connector.busy.lock().unwrap().insert(8080);
    let error = go(&rig, &db, &local("web", 8080)).await.unwrap_err();
    let StartError::PortInUse(conflict) = &error else {
        panic!("expected PortInUse");
    };
    assert_eq!(conflict.owner, PortOwner::Unknown);
    assert!(error.to_string().contains("held by: unknown"), "{error}");
    // A name that is only control characters is unknown as well.
    rig.ports
        .owners
        .lock()
        .unwrap()
        .insert(8080, "\u{202e}\u{7}".into());
    let Err(StartError::PortInUse(conflict)) = go(&rig, &db, &local("web", 8080)).await else {
        panic!("expected PortInUse");
    };
    assert_eq!(conflict.owner, PortOwner::Unknown);
}

#[tokio::test]
async fn another_rule_of_the_app_is_named_without_asking_the_os() {
    let rig = rig(FakeConnector::default());
    let db = login("db", "db.internal");
    go(&rig, &db, &local("api", 5000)).await.unwrap();
    rig.connector.busy.lock().unwrap().insert(5000);
    rig.ports
        .owners
        .lock()
        .unwrap()
        .insert(5000, "other".into());
    let Err(StartError::PortInUse(conflict)) = go(&rig, &db, &local("web", 5000)).await else {
        panic!("expected PortInUse");
    };
    assert_eq!(
        conflict.owner,
        PortOwner::Rule {
            host: db.host.clone(),
            label: Label::parse("api").unwrap()
        }
    );
    assert_eq!(rig.ports.owner_lookups.load(Ordering::Relaxed), 0);
    // The name follows a rename at once.
    rig.forwards.renamed(
        &db.host,
        &[ForwardRule {
            label: Label::parse("API v2").unwrap(),
            ..local("api", 5000)
        }],
    );
    let Err(StartError::PortInUse(conflict)) = go(&rig, &db, &local("web", 5000)).await else {
        panic!("expected PortInUse");
    };
    assert!(matches!(conflict.owner, PortOwner::Rule { label, .. } if label.as_str() == "API v2"));
}

#[tokio::test]
async fn port_zero_never_conflicts_and_a_remote_rule_has_no_local_owner() {
    let rig = rig(FakeConnector::default());
    let db = login("db", "db.internal");
    // The fake reports PortInUse for port 0 only if asked to; a remote rule
    // reports a busy port as the adapter's own error, with no lookup.
    rig.connector.busy.lock().unwrap().insert(9000);
    let error = go(&rig, &db, &remote("r", 9000)).await.unwrap_err();
    assert!(matches!(
        error,
        StartError::Tunnel(TunnelError::PortInUse { .. })
    ));
    assert_eq!(rig.ports.owner_lookups.load(Ordering::Relaxed), 0);
    assert_eq!(rig.ports.free_checks.load(Ordering::Relaxed), 0);
    rig.connector.busy.lock().unwrap().insert(0);
    let error = go(&rig, &db, &rule("any", 0)).await.unwrap_err();
    assert!(matches!(
        error,
        StartError::Tunnel(TunnelError::PortInUse { .. })
    ));
    assert_eq!(rig.ports.owner_lookups.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn a_bind_refusal_from_the_server_and_a_missing_permission_are_distinct() {
    let rig = rig(FakeConnector::default());
    let db = login("db", "db.internal");
    *rig.connector.fault.lock().unwrap() = Some(Fault::Permission);
    let denied = go(&rig, &db, &local("low", 80)).await.unwrap_err();
    assert!(matches!(denied, StartError::BindPermission(_)), "{denied}");
    assert!(matches!(
        state(&rig, "low").failure,
        Some(Failure::BindPermission(_))
    ));
    *rig.connector.fault.lock().unwrap() = Some(Fault::Denied);
    let refused = go(&rig, &db, &remote("r", 9000)).await.unwrap_err();
    assert!(matches!(refused, StartError::ServerRefused(_)), "{refused}");
    assert!(matches!(
        state(&rig, "r").failure,
        Some(Failure::ServerRefused(_))
    ));
    assert_ne!(denied.to_string(), refused.to_string());
    assert!(denied.to_string().contains("permission"));
    assert!(refused.to_string().contains("server"));
    // Neither is a busy port.
    assert!(!matches!(denied, StartError::PortInUse(_)));
    assert!(!matches!(refused, StartError::PortInUse(_)));
}

#[tokio::test(start_paused = true)]
async fn the_probe_runs_on_start_on_demand_and_on_a_preview_error_and_never_on_a_timer() {
    let rig = rig(FakeConnector::default());
    let db = login("db", "db.internal");
    rig.clock.0.store(1_000, Ordering::Relaxed);
    go(&rig, &db, &local("web", 8080)).await.unwrap();
    // Case 1: the rule became active.
    assert_eq!(
        settle(&rig, "web").await,
        ServiceState::Answering { at: 1_000 }
    );
    assert_eq!(asked(&rig), 1);
    // Never on a timer: an hour passes and nothing is asked.
    tokio::time::sleep(Duration::from_secs(3600)).await;
    assert_eq!(asked(&rig), 1);
    // Case 2: Check, once the 2 s floor since the last probe is over.
    rig.clock.0.store(2_000, Ordering::Relaxed);
    let host = db.host.clone();
    let web = rule_id("web");
    assert_eq!(
        rig.forwards.check(&host, &web).await,
        Ok(ServiceState::Answering { at: 2_000 })
    );
    assert_eq!(asked(&rig), 2);
    // Pressed again inside 2 s: the held answer comes back, nothing is sent.
    rig.clock.0.store(2_500, Ordering::Relaxed);
    assert_eq!(
        rig.forwards.check(&host, &web).await,
        Ok(ServiceState::Answering { at: 2_000 })
    );
    assert_eq!(asked(&rig), 2);
    // Case 3: a preview could not reach the destination, with the same floor.
    tokio::time::sleep(Duration::from_secs(2)).await;
    rig.clock.0.store(5_000, Ordering::Relaxed);
    assert_eq!(
        rig.forwards.preview_failed(&host, &web).await,
        Ok(ServiceState::Answering { at: 5_000 })
    );
    assert_eq!(asked(&rig), 3);
    rig.forwards.preview_failed(&host, &web).await.unwrap();
    assert_eq!(asked(&rig), 3);
    // The pause and the hour changed nothing else.
    tokio::time::sleep(Duration::from_secs(7200)).await;
    assert_eq!(asked(&rig), 3);
}

#[tokio::test(start_paused = true)]
async fn nothing_is_probed_for_a_rule_that_is_not_running() {
    let rig = rig(FakeConnector::default());
    let db = login("db", "db.internal");
    let host = db.host.clone();
    // Never started.
    assert_eq!(
        rig.forwards.check(&host, &rule_id("web")).await,
        Err(CheckError::NotRunning)
    );
    // Failed to start.
    rig.connector.busy.lock().unwrap().insert(8080);
    go(&rig, &db, &local("web", 8080)).await.unwrap_err();
    assert_eq!(
        rig.forwards.check(&host, &rule_id("web")).await,
        Err(CheckError::NotRunning)
    );
    // Running, then the link drops: the answer resets and no probe goes out.
    rig.connector.busy.lock().unwrap().clear();
    go(&rig, &db, &local("web", 8080)).await.unwrap();
    settle(&rig, "web").await;
    assert_eq!(asked(&rig), 1);
    first_connection(&rig).drop_link();
    tokio::time::sleep(Duration::from_secs(10)).await;
    let shown = state(&rig, "web");
    assert_eq!(
        (shown.phase, shown.service),
        (Phase::Failed, ServiceState::NotChecked)
    );
    assert_eq!(
        rig.forwards.check(&host, &rule_id("web")).await,
        Err(CheckError::NotRunning)
    );
    // Stopped.
    go(&rig, &db, &local("web", 8080)).await.unwrap();
    settle(&rig, "web").await;
    let before = asked(&rig);
    rig.forwards.stop(&host, &rule_id("web"));
    assert_eq!(
        rig.forwards.check(&host, &rule_id("web")).await,
        Err(CheckError::NotRunning)
    );
    assert_eq!(asked(&rig), before);
}

#[tokio::test(start_paused = true)]
async fn a_running_tunnel_in_front_of_a_service_that_does_not_answer_is_not_an_error() {
    let rig = rig(FakeConnector::default());
    let db = login("db", "db.internal");
    rig.clock.0.store(7_000, Ordering::Relaxed);
    *rig.connector.service.answer.lock().unwrap() = Err("connection refused".into());
    go(&rig, &db, &local("web", 8080)).await.unwrap();
    let service = settle(&rig, "web").await;
    assert_eq!(
        service,
        ServiceState::NotResponding {
            cause: "connection refused".into(),
            at: 7_000
        }
    );
    let running = state(&rig, "web");
    assert_eq!(running.phase, Phase::Active);
    assert_eq!(running.failure, None);
    assert_eq!(running.status.ended, None);
    assert_eq!(running.port, Some(8080));
    // A rule in error is another state, and its service is not checked.
    rig.connector.busy.lock().unwrap().insert(9090);
    go(&rig, &db, &local("bad", 9090)).await.unwrap_err();
    let failed = state(&rig, "bad");
    assert_eq!(failed.phase, Phase::Failed);
    assert!(failed.failure.is_some());
    assert_eq!(failed.service, ServiceState::NotChecked);
    assert_ne!(running.phase, failed.phase);
}

#[tokio::test(start_paused = true)]
async fn a_probe_is_limited_to_five_seconds_and_remote_and_dynamic_rules_probe_apart() {
    let rig = rig(FakeConnector::default());
    let db = login("db", "db.internal");
    *rig.connector.service.delay.lock().unwrap() = Duration::from_secs(60);
    rig.clock.0.store(9_000, Ordering::Relaxed);
    go(&rig, &db, &local("web", 8080)).await.unwrap();
    assert_eq!(
        settle(&rig, "web").await,
        ServiceState::NotResponding {
            cause: "no answer in 5 s".into(),
            at: 9_000
        }
    );
    // A remote rule connects from this machine, over no channel.
    *rig.ports.connect_answer.lock().unwrap() = Some("refused".into());
    go(&rig, &db, &remote("back", 9000)).await.unwrap();
    assert!(matches!(
        settle(&rig, "back").await,
        ServiceState::NotResponding { cause, .. } if cause == "refused"
    ));
    assert_eq!(rig.ports.connects.load(Ordering::Relaxed), 1);
    assert_eq!(asked(&rig), 1, "only the local rule used the channel");
    // A proxy has no destination: nothing to ask, ever.
    go(&rig, &db, &rule("socks", 1080)).await.unwrap();
    assert_eq!(state(&rig, "socks").service, ServiceState::NotApplicable);
    assert_eq!(
        rig.forwards.check(&db.host, &rule_id("socks")).await,
        Ok(ServiceState::NotApplicable)
    );
    assert_eq!(rig.ports.connects.load(Ordering::Relaxed), 1);
    assert_eq!(asked(&rig), 1);
}

#[tokio::test(start_paused = true)]
async fn a_probe_that_ends_after_its_rule_stopped_is_dropped() {
    let rig = rig(FakeConnector::default());
    let db = login("db", "db.internal");
    *rig.connector.service.delay.lock().unwrap() = Duration::from_secs(3);
    go(&rig, &db, &local("web", 8080)).await.unwrap();
    tokio::task::yield_now().await;
    rig.forwards.stop(&db.host, &rule_id("web"));
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert_eq!(rig.forwards.list(), Vec::new());
    // The next run starts clean and is probed itself.
    *rig.connector.service.delay.lock().unwrap() = Duration::ZERO;
    go(&rig, &db, &local("web", 8080)).await.unwrap();
    assert!(matches!(
        settle(&rig, "web").await,
        ServiceState::Answering { .. }
    ));
}

#[tokio::test]
async fn an_edit_of_a_running_rule_changes_nothing_until_apply() {
    let rig = rig(FakeConnector::default());
    let db = login("db", "db.internal");
    assert_eq!(go(&rig, &db, &rule("pg", 5432)).await.unwrap(), 5432);
    // The saved rule now says 6543. Starting again, as a reconnect or a
    // second press would, keeps what runs.
    let edited = rule("pg", 6543);
    assert_eq!(go(&rig, &db, &edited).await.unwrap(), 5432);
    let shown = state(&rig, "pg");
    assert_eq!(shown.port, Some(5432));
    assert_eq!(shown.running, Some(rule("pg", 5432).forward));
    let connection = first_connection(&rig);
    assert_eq!(connection.live_forwards(), 1);
    assert_eq!(*connection.starts.lock().unwrap(), [(5432, 0)]);
    // Apply starts the new listener while the old one still runs, then
    // lets the old one go.
    assert_eq!(apply(&rig, &db, &edited).await.unwrap(), 6543);
    assert_eq!(*connection.starts.lock().unwrap(), [(5432, 0), (6543, 1)]);
    assert_eq!(connection.live_forwards(), 1);
    let shown = state(&rig, "pg");
    assert_eq!((shown.port, shown.phase), (Some(6543), Phase::Active));
    assert_eq!(shown.running, Some(edited.forward));
    assert!(!shown.applying);
}

#[tokio::test]
async fn apply_on_the_same_bind_lets_go_before_it_listens_again() {
    let rig = rig(FakeConnector::default());
    let db = login("db", "db.internal");
    go(&rig, &db, &local("web", 8080)).await.unwrap();
    let moved = ForwardRule {
        forward: Forward::Local {
            bind: Bind {
                address: BindAddress::Loopback,
                port: 8080,
            },
            to: Destination::new(HostName::parse("other-box").unwrap(), 4000).unwrap(),
        },
        ..local("web", 8080)
    };
    // Only the destination changed.
    assert_eq!(go(&rig, &db, &moved).await.unwrap(), 8080);
    assert_eq!(state(&rig, "web").running, Some(local("web", 8080).forward));
    assert_eq!(apply(&rig, &db, &moved).await.unwrap(), 8080);
    let connection = first_connection(&rig);
    assert_eq!(*connection.starts.lock().unwrap(), [(8080, 0), (8080, 0)]);
    assert_eq!(connection.live_forwards(), 1);
    assert_eq!(state(&rig, "web").running, Some(moved.forward.clone()));
    // Restart: nothing pending, the same call listens again.
    assert_eq!(apply(&rig, &db, &moved).await.unwrap(), 8080);
    assert_eq!(connection.starts.lock().unwrap().len(), 3);
    // Port 0 gets a new port each time.
    let any = rule("any", 0);
    let first = go(&rig, &db, &any).await.unwrap();
    let second = apply(&rig, &db, &any).await.unwrap();
    assert_ne!(first, second);
    assert_eq!(state(&rig, "any").port, Some(second));
}

#[tokio::test]
async fn a_failed_apply_with_a_new_port_leaves_the_old_tunnel_running() {
    let rig = rig(FakeConnector::default());
    let db = login("db", "db.internal");
    go(&rig, &db, &local("web", 8080)).await.unwrap();
    rig.connector.busy.lock().unwrap().insert(9090);
    rig.ports
        .owners
        .lock()
        .unwrap()
        .insert(9090, "postgres".into());
    let error = apply(&rig, &db, &local("web", 9090)).await.unwrap_err();
    assert!(matches!(error, StartError::PortInUse(_)));
    let shown = state(&rig, "web");
    assert_eq!((shown.phase, shown.port), (Phase::Active, Some(8080)));
    assert_eq!(shown.running, Some(local("web", 8080).forward));
    assert!(matches!(shown.failure, Some(Failure::PortInUse(c)) if c.port == 9090));
    assert!(!shown.applying);
    assert_eq!(first_connection(&rig).live_forwards(), 1);
    // A free port then applies, and the failure is gone.
    assert_eq!(apply(&rig, &db, &local("web", 9091)).await.unwrap(), 9091);
    let shown = state(&rig, "web");
    assert_eq!((shown.port, shown.failure), (Some(9091), None));
}

#[tokio::test]
async fn a_rule_that_is_starting_refuses_apply() {
    let (connector, forwards) = slow_setup();
    let db = login("db", "db.internal");
    let first = {
        let forwards = Arc::clone(&forwards);
        let db = db.clone();
        tokio::spawn(async move {
            let t = forwards.ticket(&db.host, &rule_id("pg"));
            forwards.start(&db, &rule("pg", 5432), t, prompter()).await
        })
    };
    tokio::time::sleep(Duration::from_millis(10)).await;
    let t = forwards.ticket(&db.host, &rule_id("pg"));
    let refused = forwards.apply(&db, &rule("pg", 6543), t, prompter()).await;
    assert!(matches!(refused, Err(StartError::Busy)));
    assert_eq!(first.await.unwrap().unwrap(), 5432);
    assert_eq!(connector.made.lock().unwrap()[0].live_forwards(), 1);
}

#[tokio::test]
async fn apply_on_a_rule_that_is_not_running_starts_it() {
    let rig = rig(FakeConnector::default());
    let db = login("db", "db.internal");
    assert_eq!(apply(&rig, &db, &rule("pg", 5432)).await.unwrap(), 5432);
    // An Apply read before a stop does not start anything.
    let stale = ticket(&rig.forwards, &db, "pg");
    rig.forwards.stop(&db.host, &rule_id("pg"));
    let late = rig
        .forwards
        .apply(&db, &rule("pg", 5432), stale, prompter())
        .await;
    assert!(matches!(late, Err(StartError::Stopped)));
}

struct Saved(Option<Vec<ForwardRule>>);

impl RuleSource for Saved {
    fn rules(&self) -> BoxFuture<'_, Option<Vec<ForwardRule>>> {
        let rules = self.0.clone();
        Box::pin(async move { rules })
    }
}

#[tokio::test]
async fn a_rule_with_auto_start_comes_back_after_a_reconnect_and_one_without_does_not() {
    let rig = rig(FakeConnector::default());
    let db = login("db", "db.internal");
    let auto = ForwardRule {
        auto_start: true,
        ..local("auto", 8080)
    };
    let manual = local("manual", 8081);
    let saved = Saved(Some(vec![auto.clone(), manual.clone()]));
    // On connect: the rule marked to start does, the other waits.
    let mark = rig.forwards.host_mark(&db.host);
    let results = rig.forwards.restore(&db, mark, prompter(), &saved).await;
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].0, auto.id);
    assert_eq!(*results[0].1.as_ref().unwrap(), 8080);
    assert!(rig.forwards.list().iter().all(|s| s.rule != manual.id));
    go(&rig, &db, &manual).await.unwrap();
    // The link drops: both end.
    first_connection(&rig).drop_link();
    for id in ["auto", "manual"] {
        let shown = state(&rig, id);
        assert_eq!(shown.phase, Phase::Failed, "{id}");
        assert_eq!(shown.port, None);
    }
    // The host connects again: the first comes back on a new login.
    let mark = rig.forwards.host_mark(&db.host);
    let results = rig.forwards.restore(&db, mark, prompter(), &saved).await;
    assert_eq!(results.len(), 1);
    assert!(results[0].1.is_ok());
    assert_eq!(rig.connector.logins(), 2);
    let back = state(&rig, "auto");
    assert_eq!((back.phase, back.port), (Phase::Active, Some(8080)));
    let left = state(&rig, "manual");
    assert_eq!(left.phase, Phase::Failed);
    assert_eq!(left.status.ended.as_deref(), Some("the connection closed"));
    // A running rule is left alone.
    let mark = rig.forwards.host_mark(&db.host);
    rig.forwards.restore(&db, mark, prompter(), &saved).await;
    assert_eq!(rig.connector.logins(), 2);
    assert_eq!(
        rig.connector.made.lock().unwrap()[1]
            .starts
            .lock()
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn restore_stops_when_the_source_does_and_skips_a_rule_edited_away() {
    let rig = rig(FakeConnector::default());
    let db = login("db", "db.internal");
    let mark = rig.forwards.host_mark(&db.host);
    assert!(
        rig.forwards
            .restore(&db, mark, prompter(), &Saved(None))
            .await
            .is_empty()
    );
    assert_eq!(rig.connector.logins(), 0);
    // A stop of the host after the mark voids the rule it would start.
    let auto = ForwardRule {
        auto_start: true,
        ..local("auto", 8080)
    };
    rig.forwards.stop_host(&db.host);
    let results = rig
        .forwards
        .restore(&db, mark, prompter(), &Saved(Some(vec![auto])))
        .await;
    assert!(matches!(results[0].1, Err(StartError::Stopped)));
    assert_eq!(rig.connector.logins(), 0);
}

fn local_on(id: &str, address: BindAddress, port: u16) -> ForwardRule {
    let mut rule = local(id, port);
    let Forward::Local { to, .. } = rule.forward.clone() else {
        unreachable!()
    };
    rule.forward = Forward::Local {
        bind: Bind { address, port },
        to,
    };
    rule
}

#[tokio::test]
async fn apply_changes_the_bind_address_on_the_same_port_both_ways() {
    let rig = rig(FakeConnector::default());
    let db = login("db", "db.internal");
    go(&rig, &db, &local_on("web", BindAddress::Loopback, 8080))
        .await
        .unwrap();
    // Loopback to every interface: the old listener lets go first.
    let wide = local_on("web", BindAddress::Any, 8080);
    assert_eq!(apply(&rig, &db, &wide).await.unwrap(), 8080);
    let shown = state(&rig, "web");
    assert_eq!((shown.phase, shown.failure), (Phase::Active, None));
    assert_eq!(shown.running, Some(wide.forward.clone()));
    // And back to loopback.
    let narrow = local_on("web", BindAddress::Loopback, 8080);
    assert_eq!(apply(&rig, &db, &narrow).await.unwrap(), 8080);
    assert_eq!(state(&rig, "web").running, Some(narrow.forward));
    let connection = first_connection(&rig);
    assert_eq!(
        *connection.starts.lock().unwrap(),
        [(8080, 0), (8080, 0), (8080, 0)]
    );
    assert_eq!(connection.live_forwards(), 1);
    // The owner lookup was never needed: Tauminus did not name itself.
    assert_eq!(rig.ports.owner_lookups.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn a_same_port_apply_that_cannot_bind_listens_for_the_old_rule_again() {
    let rig = rig(FakeConnector::default());
    let db = login("db", "db.internal");
    let old = local_on("web", BindAddress::Loopback, 8080);
    go(&rig, &db, &old).await.unwrap();
    *rig.connector.fault_once.lock().unwrap() = Some(Fault::Permission);
    let error = apply(&rig, &db, &local_on("web", BindAddress::Any, 8080))
        .await
        .unwrap_err();
    assert!(matches!(error, StartError::BindPermission(_)), "{error}");
    let shown = state(&rig, "web");
    assert_eq!((shown.phase, shown.port), (Phase::Active, Some(8080)));
    assert_eq!(shown.running, Some(old.forward.clone()));
    assert!(matches!(shown.failure, Some(Failure::BindPermission(_))));
    assert_eq!(first_connection(&rig).live_forwards(), 1);
    // When the old bind cannot come back either, the rule is failed.
    *rig.connector.fault.lock().unwrap() = Some(Fault::Permission);
    apply(&rig, &db, &local_on("web", BindAddress::Any, 8080))
        .await
        .unwrap_err();
    assert_eq!(state(&rig, "web").phase, Phase::Failed);
}

#[tokio::test]
async fn a_local_conflict_ignores_a_remote_rule_and_names_a_local_rule_of_another_host() {
    let rig = rig(FakeConnector::default());
    let db = login("db", "db.internal");
    let web = login("web", "web.internal");
    // A remote rule's port 8080 is on the server, not here.
    go(&rig, &db, &remote("r", 8080)).await.unwrap();
    rig.connector.busy.lock().unwrap().insert(8080);
    rig.ports
        .owners
        .lock()
        .unwrap()
        .insert(8080, "nginx".into());
    let Err(StartError::PortInUse(conflict)) = go(&rig, &web, &local("l", 8080)).await else {
        panic!("expected PortInUse");
    };
    assert_eq!(
        conflict.owner,
        PortOwner::Process(ProcessName::new("nginx").unwrap())
    );
    assert_eq!(conflict.suggestion, Some(8081));
    // A local rule of another host does bind on this machine.
    go(&rig, &web, &local("other", 7000)).await.unwrap();
    rig.connector.busy.lock().unwrap().insert(7000);
    let Err(StartError::PortInUse(conflict)) = go(&rig, &db, &local("mine", 7000)).await else {
        panic!("expected PortInUse");
    };
    assert!(matches!(conflict.owner, PortOwner::Rule { host, .. } if host == web.host));
}

#[tokio::test(start_paused = true)]
async fn text_from_the_network_is_shown_without_invisible_characters() {
    let rig = rig(FakeConnector::default());
    let db = login("db", "db.internal");
    *rig.connector.service.answer.lock().unwrap() = Err("re\u{202e}fused\u{7}".into());
    go(&rig, &db, &local("web", 8080)).await.unwrap();
    assert!(matches!(
        settle(&rig, "web").await,
        ServiceState::NotResponding { cause, .. } if cause == "refused"
    ));
    assert_eq!(
        Failure::other("link\u{2066} lost\u{0}"),
        Failure::Other("link lost".into())
    );
}

#[tokio::test]
async fn apply_keeps_the_old_listener_when_the_new_address_can_coexist() {
    let rig = rig(FakeConnector::default());
    let db = login("db", "db.internal");
    let old = local_on("web", BindAddress::Loopback, 8080);
    go(&rig, &db, &old).await.unwrap();
    let other = local_on("web", BindAddress::Ip("127.0.0.2".parse().unwrap()), 8080);
    // 127.0.0.2 can listen beside 127.0.0.1 on one port, so the new
    // listener goes first, and a failed bind leaves the original running.
    *rig.connector.fault_once.lock().unwrap() = Some(Fault::Permission);
    let error = apply(&rig, &db, &other).await.unwrap_err();
    assert!(matches!(error, StartError::BindPermission(_)), "{error}");
    let shown = state(&rig, "web");
    assert_eq!((shown.phase, shown.port), (Phase::Active, Some(8080)));
    assert_eq!(shown.running, Some(old.forward.clone()));
    assert_eq!(shown.status.ended, None);
    assert!(matches!(shown.failure, Some(Failure::BindPermission(_))));
    let connection = first_connection(&rig);
    assert_eq!(
        connection.live_forwards(),
        1,
        "the original was not stopped"
    );
    assert_eq!(*connection.starts.lock().unwrap(), [(8080, 0)]);
    // Without the fault the replacement is up before the old one stops.
    assert_eq!(apply(&rig, &db, &other).await.unwrap(), 8080);
    assert_eq!(*connection.starts.lock().unwrap(), [(8080, 0), (8080, 1)]);
    assert_eq!(connection.live_forwards(), 1);
    assert_eq!(state(&rig, "web").running, Some(other.forward.clone()));
    // A wildcard collides with the specific address, so it lets go first.
    let wide = local_on("web", BindAddress::Any, 8080);
    assert_eq!(apply(&rig, &db, &wide).await.unwrap(), 8080);
    assert_eq!(connection.starts.lock().unwrap()[2], (8080, 0));
}

#[tokio::test]
async fn an_identical_bind_that_cannot_listen_again_leaves_the_rule_failed() {
    let rig = rig(FakeConnector::default());
    let db = login("db", "db.internal");
    let rule = local("web", 8080);
    go(&rig, &db, &rule).await.unwrap();
    rig.connector.busy.lock().unwrap().insert(8080);
    let error = apply(&rig, &db, &rule).await.unwrap_err();
    assert!(matches!(error, StartError::PortInUse(_)), "{error}");
    // As ADR 0010 says: stopped, then Failed with the cause.
    let shown = state(&rig, "web");
    assert_eq!(shown.phase, Phase::Failed);
    assert!(matches!(shown.failure, Some(Failure::PortInUse(_))));
}

#[tokio::test]
async fn a_conflict_names_a_rule_only_when_its_listener_overlaps_the_failed_address() {
    let rig = rig(FakeConnector::default());
    let db = login("db", "db.internal");
    let on = |id: &str, ip: &str, port| local_on(id, BindAddress::Ip(ip.parse().unwrap()), port);
    // A rule on 127.0.0.2 does not hold 127.0.0.1:8080.
    go(&rig, &db, &on("a", "127.0.0.2", 8080)).await.unwrap();
    go(&rig, &db, &on("c", "127.0.0.2", 8081)).await.unwrap();
    rig.connector.busy.lock().unwrap().insert(8080);
    rig.ports
        .owners
        .lock()
        .unwrap()
        .insert(8080, "nginx".into());
    let Err(StartError::PortInUse(conflict)) = go(&rig, &db, &local("b", 8080)).await else {
        panic!("expected PortInUse");
    };
    assert_eq!(
        conflict.owner,
        PortOwner::Process(ProcessName::new("nginx").unwrap())
    );
    // 8081 is free on loopback, though another interface uses it.
    assert_eq!(conflict.suggestion, Some(8081));
    // A rule on every interface does hold it, and its port is skipped.
    go(&rig, &db, &local_on("d", BindAddress::Any, 7000))
        .await
        .unwrap();
    go(&rig, &db, &local_on("e", BindAddress::Any, 7001))
        .await
        .unwrap();
    rig.connector.busy.lock().unwrap().insert(7000);
    let Err(StartError::PortInUse(conflict)) = go(&rig, &db, &local("f", 7000)).await else {
        panic!("expected PortInUse");
    };
    assert!(matches!(&conflict.owner, PortOwner::Rule { label, .. } if label.as_str() == "d"));
    assert_eq!(conflict.suggestion, Some(7002));
}

#[tokio::test(start_paused = true)]
async fn one_probe_runs_per_rule_across_an_apply() {
    let rig = rig(FakeConnector::default());
    let db = login("db", "db.internal");
    *rig.connector.service.delay.lock().unwrap() = Duration::from_secs(3);
    go(&rig, &db, &local("web", 8080)).await.unwrap();
    tokio::task::yield_now().await;
    assert_eq!(asked(&rig), 1, "the first probe is open");
    // Apply moves the rule to another port while that probe is held open.
    *rig.connector.service.delay.lock().unwrap() = Duration::ZERO;
    assert_eq!(apply(&rig, &db, &local("web", 9090)).await.unwrap(), 9090);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(asked(&rig), 1, "no second probe beside the first");
    assert_eq!(state(&rig, "web").service, ServiceState::NotChecked);
    // When the first ends, the new run is probed once, and its answer shows.
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert_eq!(asked(&rig), 2);
    assert!(matches!(
        state(&rig, "web").service,
        ServiceState::Answering { .. }
    ));
}

#[tokio::test]
async fn apply_after_a_port_zero_start_compares_the_assigned_port() {
    let rig = rig(FakeConnector::default());
    let db = login("db", "db.internal");
    let any = local_on("web", BindAddress::Loopback, 0);
    let assigned = go(&rig, &db, &any).await.unwrap();
    assert_ne!(assigned, 0);
    // The user saves the port the rule was given. That is the rule's own
    // listener, so Apply lets go of it first and listens again.
    let saved = local_on("web", BindAddress::Loopback, assigned);
    assert_eq!(apply(&rig, &db, &saved).await.unwrap(), assigned);
    assert_eq!(state(&rig, "web").running, Some(saved.forward));
    assert_eq!(first_connection(&rig).live_forwards(), 1);
}

#[tokio::test]
async fn local_and_remote_binds_are_different_namespaces_in_apply() {
    let rig = rig(FakeConnector::default());
    let db = login("db", "db.internal");
    let old = local("web", 8080);
    go(&rig, &db, &old).await.unwrap();
    // Local to remote with the same address and port: the server's listener
    // starts first, and a refusal keeps the local one running.
    *rig.connector.fault_once.lock().unwrap() = Some(Fault::Denied);
    let error = apply(&rig, &db, &remote("web", 8080)).await.unwrap_err();
    assert!(matches!(error, StartError::ServerRefused(_)), "{error}");
    let shown = state(&rig, "web");
    assert_eq!((shown.phase, shown.port), (Phase::Active, Some(8080)));
    assert_eq!(shown.running, Some(old.forward.clone()));
    assert!(matches!(shown.failure, Some(Failure::ServerRefused(_))));
    let connection = first_connection(&rig);
    assert_eq!(connection.live_forwards(), 1);
    assert_eq!(*connection.starts.lock().unwrap(), [(8080, 0)]);
    // Accepted, the remote listener is up before the local one stops.
    assert_eq!(apply(&rig, &db, &remote("web", 8080)).await.unwrap(), 8080);
    assert_eq!(*connection.starts.lock().unwrap(), [(8080, 0), (8080, 1)]);
    assert_eq!(connection.live_forwards(), 1);
    // And the reverse.
    *rig.connector.fault_once.lock().unwrap() = Some(Fault::Permission);
    apply(&rig, &db, &old).await.unwrap_err();
    assert_eq!(state(&rig, "web").phase, Phase::Active);
    assert_eq!(apply(&rig, &db, &old).await.unwrap(), 8080);
    assert_eq!(connection.starts.lock().unwrap().last(), Some(&(8080, 1)));
}

#[tokio::test(start_paused = true)]
async fn the_activation_probe_task_ends_when_the_link_ends_before_it_runs() {
    let rig = rig(FakeConnector::default());
    let db = login("db", "db.internal");
    let before = Arc::strong_count(&rig.forwards.shared);
    go(&rig, &db, &local("web", 8080)).await.unwrap();
    // The link ends before the spawned probe first runs.
    first_connection(&rig).drop_link();
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert_eq!(
        asked(&rig),
        0,
        "nothing is asked of a rule that is not running"
    );
    assert_eq!(
        Arc::strong_count(&rig.forwards.shared),
        before,
        "the probe task has ended"
    );
}

#[tokio::test]
async fn the_owner_lookup_is_asked_about_the_address_that_failed() {
    let rig = rig(FakeConnector::default());
    let db = login("db", "db.internal");
    rig.connector.busy.lock().unwrap().insert(8080);
    go(&rig, &db, &local("web", 8080)).await.unwrap_err();
    assert_eq!(
        *rig.ports.owner_asked.lock().unwrap(),
        [("127.0.0.1".parse::<std::net::IpAddr>().unwrap(), 8080)]
    );
}

#[tokio::test]
async fn a_failed_restart_of_a_port_zero_rule_keeps_its_listener() {
    let rig = rig(FakeConnector::default());
    let db = login("db", "db.internal");
    let any = local_on("web", BindAddress::Loopback, 0);
    let assigned = go(&rig, &db, &any).await.unwrap();
    // Another ephemeral port can coexist with the assigned one, so the new
    // listener goes first and a failure leaves the old one running.
    *rig.connector.fault_once.lock().unwrap() = Some(Fault::Permission);
    let error = apply(&rig, &db, &any).await.unwrap_err();
    assert!(matches!(error, StartError::BindPermission(_)), "{error}");
    let shown = state(&rig, "web");
    assert_eq!((shown.phase, shown.port), (Phase::Active, Some(assigned)));
    assert!(matches!(shown.failure, Some(Failure::BindPermission(_))));
    assert_eq!(first_connection(&rig).live_forwards(), 1);
    // Restarted for real, it gets another port and the old one goes.
    let next = apply(&rig, &db, &any).await.unwrap();
    assert_ne!(next, assigned);
    assert_eq!(first_connection(&rig).live_forwards(), 1);
    // Asking for the assigned port itself still collides, so it goes first.
    let same = local_on("web", BindAddress::Loopback, next);
    assert_eq!(apply(&rig, &db, &same).await.unwrap(), next);
}

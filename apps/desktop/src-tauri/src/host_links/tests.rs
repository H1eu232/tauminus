// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::json;
use tauminus_app::ports::{
    Answer, ConnectError, Credentials, Prompt, Prompter, ScriptOutcome, SshConnector,
};
use tauminus_domain::Label;
use tauminus_domain::SshTarget;

use super::*;
use crate::ipc_tests::{app, call};

#[test]
fn sync_removal_retires_the_old_worker_and_stream_before_recreation() {
    let (app, _scratch) = app("link-retirement");
    let create = |label: &str| {
        let inventory = call(
            &app,
            "host_save",
            json!({
                "host": {"label": label, "address": format!("{label}.invalid")}
            }),
        )
        .unwrap();
        let saved = inventory["hosts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|host| host["label"] == label)
            .unwrap();
        HostId::parse(saved["id"].as_str().unwrap()).unwrap()
    };
    let removed = create("removed");
    let retained = create("retained");
    let subscribe = |id: &HostId| {
        call(
            &app,
            "link_status",
            json!({
                "id": id.as_str(), "onStatus": "__CHANNEL__:3"
            }),
        )
    };
    subscribe(&removed).unwrap();
    subscribe(&retained).unwrap();

    let hosts = app.state::<Hosts>();
    let book = hosts.book().unwrap();
    let saved = app.state::<Arc<SavedLinks>>();
    let links = saved.links().unwrap();
    let mut old_status = links.status(&removed);
    let retained_status = links.status(&retained);
    let has_stream = |id| saved.streams.lock().unwrap().tasks.contains_key(id);
    assert!(has_stream(&removed) && has_stream(&retained));

    let (previous, original, after_removal) = tauri::async_runtime::block_on(async {
        let previous = with_ssh_host(&hosts, removed.as_str(), |id| Ok(links.disable(&id, true)))
            .await
            .unwrap();
        let original = book.snapshot().await;
        let mut next = original.clone();
        next.remove_host(&removed).unwrap();
        let mut edit = next.host(&retained).unwrap().clone();
        edit.label = Label::parse("new label").unwrap();
        next.put_host(edit).unwrap();
        assert!(book.replace_if(&original, next).await.unwrap());
        (previous, original, book.snapshot().await)
    });
    assert!(!has_stream(&removed));
    assert!(has_stream(&retained));
    assert!(retained_status.has_changed().is_ok());
    assert_eq!(subscribe(&removed).unwrap_err()["code"], "not_found");

    assert!(tauri::async_runtime::block_on(book.replace_if(&after_removal, original)).unwrap());
    subscribe(&removed).unwrap();
    assert!(!tauri::async_runtime::block_on(previous));
    assert_eq!(*links.status(&removed).borrow(), LinkStatus::Idle);
    assert!(has_stream(&removed));
    assert!(tauri::async_runtime::block_on(async {
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            old_status.wait_for(|_| false),
        )
        .await
        .unwrap()
        .is_err()
    }));

    call(&app, "host_delete", json!({"id": removed.as_str()})).unwrap();
    assert!(!has_stream(&removed));
    assert!(has_stream(&retained));
    saved.clear_streams();
}

#[test]
fn a_disabled_host_refuses_new_shell_and_runtime_opens_before_sign_in() {
    let (app, _scratch) = app("disabled-opens");
    let inventory = call(
        &app,
        "host_save",
        json!({
            "host": {"label": "db", "address": "db.invalid", "settings": {"identity": "ops"}}
        }),
    )
    .unwrap();
    let id = inventory["hosts"][0]["id"].as_str().unwrap();
    call(&app, "link_disable", json!({"id": id, "disabled": true})).unwrap();
    for (kind, command) in [("shell", "host_connect"), ("runtime", "runtime_attach")] {
        let attempt = call(&app, "host_open_begin", json!({"hostId": id, "kind": kind})).unwrap();
        let error = call(
            &app,
            command,
            json!({
                "id": id, "attempt": attempt, "size": {"cols": 80, "rows": 24},
                "key": {"instance": "tmux:4242:1700000000", "runtimeId": "$0"},
                "witness": 1_700_000_001,
                "onTopology": "__CHANNEL__:1", "onPrompt": "__CHANNEL__:2",
                "onOutput": "__CHANNEL__:3", "onExit": "__CHANNEL__:4"
            }),
        )
        .unwrap_err();
        assert_eq!(error["code"], "not_allowed", "{command}: {error}");
    }
}

#[test]
fn a_runtime_attach_with_a_key_that_is_not_one_is_refused_before_it_connects() {
    let (app, _scratch) = app("runtime-bad-key");
    let inventory = call(
        &app,
        "host_save",
        json!({"host": {"label": "db", "address": "127.0.0.1", "settings": {"port": 1}}}),
    )
    .unwrap();
    let id = inventory["hosts"][0]["id"].as_str().unwrap();
    let attempt = call(
        &app,
        "host_open_begin",
        json!({"hostId": id, "kind": "runtime"}),
    )
    .unwrap();
    for (instance, runtime_id, witness) in [
        // A Herdr terminal is a valid key since Herdr attaches (#350): this one is not
        // a terminal address.
        ("herdr:core1", "work", json!(1)),
        ("tmux:1", "$0", json!(1)),
        ("tmux:4242:1700000000", "work", json!(1)),
        ("tmux:4242:1700000000", "$0", json!(-1)),
        ("tmux:4242:1700000000", "$0", json!(1.5)),
        (
            "tmux:4242:1700000000",
            "$0",
            json!(9_007_199_254_740_992_u64),
        ),
    ] {
        let error = call(
            &app,
            "runtime_attach",
            json!({
                "id": id, "attempt": attempt, "size": {"cols": 80, "rows": 24},
                "key": {"instance": instance, "runtimeId": runtime_id},
                "witness": witness,
                "onTopology": "__CHANNEL__:1", "onPrompt": "__CHANNEL__:2",
                "onOutput": "__CHANNEL__:3", "onExit": "__CHANNEL__:4"
            }),
        )
        .unwrap_err();
        assert_eq!(
            error["code"], "invalid_argument",
            "{instance} {runtime_id} {witness}: {error}"
        );
    }
}

struct TrustFixture(String);

impl Prompter for TrustFixture {
    fn ask(&self, prompt: Prompt) -> BoxFuture<'_, Answer> {
        Box::pin(async move {
            match prompt {
                Prompt::UnknownHostKey { fingerprint, .. } if fingerprint == self.0 => {
                    Answer::TrustHostKey { remember: false }
                }
                _ => Answer::Cancel,
            }
        })
    }
}

#[test]
#[ignore = "needs the isolated OpenSSH host snapshot fixture"]
fn a_saved_link_reports_the_openssh_fixture_snapshot() {
    use tauminus_app::host_links::{HerdrScan, JournalCursor, TmuxSessionScan};

    let get = |key| std::env::var(key).expect("isolated OpenSSH fixture parameter");
    let port = get("TAUMINUS_SNAPSHOT_PORT").parse::<u16>().unwrap();
    let key = get("TAUMINUS_SNAPSHOT_KEY");
    let fingerprint = get("TAUMINUS_SNAPSHOT_FINGERPRINT");
    let expected = get("TAUMINUS_SNAPSHOT_EXPECTED");
    let (app, _scratch) = app("real-link-snapshot");
    let inventory = call(
        &app,
        "host_save",
        json!({
            "host": {
                "label": "snapshot fixture",
                "address": "127.0.0.1",
                "settings": {
                    "user": "root", "port": port,
                    "identityFiles": [key], "identitiesOnly": true
                }
            }
        }),
    )
    .unwrap();
    let host = HostId::parse(inventory["hosts"][0]["id"].as_str().unwrap()).unwrap();
    let links = app.state::<Arc<SavedLinks>>();
    let links = links.links().unwrap();
    let mut status = links.status(&host);
    let result = tauri::async_runtime::block_on(async {
        assert!(
            links
                .reconnect(&host, Arc::new(TrustFixture(fingerprint)))
                .await
        );
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            status.wait_for(|status| {
                matches!(
                    status,
                    LinkStatus::Connected(_)
                        | LinkStatus::StateUnavailable(_)
                        | LinkStatus::NeedsAttention { .. }
                        | LinkStatus::Unreachable { .. }
                )
            }),
        )
        .await
        .unwrap()
        .unwrap()
        .clone()
    });
    match (&*expected, result) {
        ("absent", LinkStatus::Connected(snapshot)) => {
            assert_eq!(snapshot.tmux, TmuxSessionScan::NotRunning);
            assert_eq!(snapshot.herdr, HerdrScan::Absent);
            assert_eq!(snapshot.journal, None);
        }
        ("present", LinkStatus::Connected(snapshot)) => {
            assert!(
                matches!(&snapshot.tmux, TmuxSessionScan::Sessions(sessions) if sessions.len() == 1)
            );
            assert!(
                matches!(&snapshot.herdr, HerdrScan::Running { version, sessions }
                if version == "0.1.22" && sessions.len() == 1
                    && sessions[0].name.as_deref() == Some("snapshot-fixture"))
            );
            let offset = get("TAUMINUS_SNAPSHOT_OFFSET").parse().unwrap();
            assert_eq!(
                snapshot.journal,
                Some(JournalCursor {
                    generation: 3,
                    created_ms: 1000,
                    offset
                })
            );
        }
        ("journal-failed", LinkStatus::StateUnavailable(state)) => {
            assert!(state.tmux.is_some());
            assert!(state.reason.contains("journal"), "{state:?}");
        }
        ("herdr-failed", LinkStatus::StateUnavailable(state)) => {
            assert!(state.tmux.is_some());
            assert!(state.reason.contains("Herdr"), "{state:?}");
        }
        ("tmux-failed", LinkStatus::StateUnavailable(state)) => {
            assert!(state.tmux.is_none());
            assert!(state.reason.contains("tmux"), "{state:?}");
        }
        (expected, status) => panic!("expected {expected} snapshot, got {status:?}"),
    }
}

#[test]
fn releasing_an_old_status_subscription_keeps_the_new_one() {
    let (app, _scratch) = app("link-status-release");
    let inventory = call(
        &app,
        "host_save",
        json!({
            "host": {"label": "database", "address": "db.invalid"}
        }),
    )
    .unwrap();
    let host = inventory["hosts"][0]["id"].as_str().unwrap();
    let subscribe = |channel: &str| {
        call(
            &app,
            "link_status",
            json!({
                "id": host,
                "onStatus": channel,
            }),
        )
        .unwrap()
    };
    let old = subscribe("__CHANNEL__:1");
    let current = subscribe("__CHANNEL__:2");
    assert_ne!(old, current);
    let release = |id| {
        call(
            &app,
            "link_status_release",
            json!({
                "id": host,
                "subscription": id,
            }),
        )
        .unwrap()
    };
    release(old.clone());
    release(old);

    let saved = app.state::<Arc<SavedLinks>>();
    let host = HostId::parse(host).unwrap();
    let has_current = || {
        saved
            .streams
            .lock()
            .unwrap()
            .tasks
            .get(&host)
            .is_some_and(|tasks| {
                tasks
                    .keys()
                    .any(|id| current.as_u64() == Some(u64::from(*id)))
            })
    };
    assert!(has_current());
    saved.clear_streams();
    assert!(!has_current());
}

#[derive(Default)]
struct CheckedDial(AtomicUsize);

impl SshConnector for CheckedDial {
    fn connection<'a>(
        &'a self,
        _target: &'a SshTarget,
        _prompter: Arc<dyn Prompter>,
        _credentials: Arc<Credentials>,
        _forward_agent: bool,
    ) -> BoxFuture<'a, Result<Arc<dyn SshConnection>, ConnectError>> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Box::pin(async { Err(ConnectError::Cancelled) })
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

struct Decline;

impl Prompter for Decline {
    fn ask(&self, _prompt: Prompt) -> BoxFuture<'_, Answer> {
        Box::pin(async { Answer::Cancel })
    }
}

#[test]
fn saved_source_watches_transport_settings_even_during_admission() {
    let (app, _scratch) = app("link-settings");
    let inventory = call(
        &app,
        "host_save",
        json!({
            "host": {"label": "database", "address": "db.invalid"}
        }),
    )
    .unwrap();
    let host = HostId::parse(inventory["hosts"][0]["id"].as_str().unwrap()).unwrap();
    let hosts = app.state::<Hosts>();
    let Hosts::Ready(book) = &*hosts else {
        panic!("expected the saved host book");
    };
    let source = SavedSource {
        hosts: Arc::clone(book),
        vault: Arc::clone(app.state::<Arc<Vault>>().inner()),
        gate: app.state::<sync::Gate>().inner().clone(),
        user: Some(UserName::parse("ops").unwrap()),
        access: None,
    };
    tauri::async_runtime::block_on(async {
        let changes = source.revisions(&host);
        let login = source.login(&host).await.unwrap();
        source
            .hosts
            .edit(|inventory| {
                let mut saved = inventory.host(&host).unwrap().clone();
                saved.settings.history = Some(false);
                inventory.put_host(saved)
            })
            .await
            .unwrap();
        assert!(!changes.has_changed().unwrap());
        let connector = Arc::new(CheckedDial::default());
        let connections = Connections::new(Arc::clone(&connector) as Arc<dyn SshConnector>);
        assert!(matches!(
            connections.acquire(&login, Arc::new(Decline)).await,
            Err(ConnectError::Cancelled)
        ));
        assert_eq!(connector.0.load(Ordering::Relaxed), 1);
    });
}

#[test]
fn a_failed_herdr_or_journal_read_is_incomplete_but_an_absence_is_complete() {
    let absent = snapshot_result(
        TmuxSessionScan::NotRunning,
        TmuxVersionRead::NotAsked,
        Ok((HerdrScan::Absent, None)),
    )
    .unwrap();
    assert_eq!(absent.herdr, HerdrScan::Absent);
    assert_eq!(absent.journal, None);
    assert_eq!(absent.tmux, TmuxSessionScan::NotRunning);

    let state = snapshot_result(
        TmuxSessionScan::NotRunning,
        TmuxVersionRead::NotAsked,
        Err(ExecError::Spawn(
            "Could not read Herdr session state".into(),
        )),
    )
    .unwrap_err();
    assert!(state.reason.contains("Could not read Herdr session state"));
    assert_eq!(state.tmux.as_deref(), Some(&TmuxSessionScan::NotRunning));
}

fn snapshot(tmux: TmuxSessionScan) -> LinkStatus {
    LinkStatus::Connected(Arc::new(HostSnapshot {
        tmux,
        tmux_version: TmuxVersionRead::NotAsked,
        herdr: HerdrScan::Absent,
        journal: None,
    }))
}

fn axes(view: &LinkView) -> (&ConnectionView, &HostRuntimeView, FreshnessView) {
    match view {
        LinkView::Status {
            connection,
            runtime,
            freshness,
            ..
        } => (connection, runtime, *freshness),
        LinkView::Removed => panic!("a status, not removal"),
    }
}

/// The shared record as the link keeps it.
fn fresh(at_ms: Option<u64>, link: Option<&LinkStatus>) -> Fresh {
    Fresh {
        at_ms,
        snapshot: match link {
            Some(LinkStatus::Connected(snapshot)) => Some(Arc::clone(snapshot)),
            _ => None,
        },
    }
}

#[test]
fn a_host_without_tmux_reads_as_not_installed_and_a_stopped_server_as_not_running() {
    let mut tracker = StatusTracker::new();
    let missing = snapshot(TmuxSessionScan::NotInstalled);
    let view = tracker.update(&missing, &fresh(Some(20), Some(&missing)));
    assert_eq!(axes(&view).0, &ConnectionView::Connected);
    let HostRuntimeView::NotInstalled { reason } = axes(&view).1 else {
        panic!("{:?}", axes(&view).1);
    };
    assert!(reason.contains("tmux is not installed"), "{reason}");

    let stopped = snapshot(TmuxSessionScan::NotRunning);
    let view = tracker.update(&stopped, &fresh(Some(30), Some(&stopped)));
    assert_eq!(axes(&view).1, &HostRuntimeView::NotRunning);
}

#[test]
fn status_axes_change_independently_and_freshness_follows_the_link() {
    let mut tracker = StatusTracker::new();
    let first = tracker.update(&LinkStatus::Connecting, &Fresh::default());
    assert_eq!(
        axes(&first).0,
        &ConnectionView::Connecting { syncing: false }
    );
    assert_eq!(axes(&first).1, &HostRuntimeView::Unchecked);
    assert_eq!(axes(&first).2, FreshnessView::NeverRead);

    let connected = snapshot(TmuxSessionScan::NotRunning);
    let live = tracker.update(&connected, &fresh(Some(20), Some(&connected)));
    assert_eq!(
        axes(&live),
        (
            &ConnectionView::Connected,
            &HostRuntimeView::NotRunning,
            FreshnessView::Live { at_ms: 20.0 }
        )
    );

    // A lost link: connection changes, the runtime keeps its last value and
    // freshness reads Cached at the time the state was last fresh.
    let lost = tracker.update(
        &LinkStatus::Reconnecting {
            attempt: 1,
            retry_at_ms: 1_500,
            reason: "The SSH link stopped answering".into(),
            class: ConnectionErrorClass::Timeout,
        },
        &fresh(Some(30), Some(&connected)),
    );
    let (connection, runtime, cached) = axes(&lost);
    assert!(matches!(
        connection,
        ConnectionView::Reconnecting {
            attempt: 1,
            class: ErrorClassView::Timeout,
            ..
        }
    ));
    assert_eq!(runtime, &HostRuntimeView::NotRunning);
    assert_eq!(cached, FreshnessView::Cached { at_ms: 30.0 });

    // Connected again but not yet refreshed keeps the cached time.
    let syncing = tracker.update(&LinkStatus::Syncing, &fresh(Some(30), Some(&connected)));
    assert_eq!(axes(&syncing).2, FreshnessView::Cached { at_ms: 30.0 });
    let again = snapshot(TmuxSessionScan::Sessions(Vec::new()));
    let fresh_again = tracker.update(&again, &fresh(Some(50), Some(&again)));
    assert_eq!(
        axes(&fresh_again),
        (
            &ConnectionView::Connected,
            &HostRuntimeView::Running { version: None },
            FreshnessView::Live { at_ms: 50.0 }
        )
    );
    // Only the live snapshot names the runtimes it confirmed running.
    assert!(matches!(
        &fresh_again,
        LinkView::Status { runtimes, .. } if runtimes == &["tmux".to_owned()]
    ));
    assert!(matches!(
        &syncing,
        LinkView::Status { runtimes, .. } if runtimes.is_empty()
    ));
}

#[test]
fn a_late_subscriber_reads_the_links_cached_time_and_runtime() {
    // The view reloaded while the host was down: its new tracker has seen
    // nothing, yet reads the time and runtime the link kept, not its own
    // subscription time.
    let connected = snapshot(TmuxSessionScan::Sessions(Vec::new()));
    let mut tracker = StatusTracker::new();
    let view = tracker.update(
        &LinkStatus::Unreachable {
            since_ms: 900,
            reason: "refused".into(),
            class: ConnectionErrorClass::NetworkOrDns,
        },
        &fresh(Some(800), Some(&connected)),
    );
    assert_eq!(
        axes(&view),
        (
            &ConnectionView::Unreachable {
                since_ms: 900.0,
                reason: "refused".into(),
                class: ErrorClassView::NetworkOrDns,
            },
            &HostRuntimeView::Running { version: None },
            FreshnessView::Cached { at_ms: 800.0 }
        )
    );
    // Down before any state was read: nothing reads live or cached.
    let mut first = StatusTracker::new();
    let never = first.update(
        &LinkStatus::Reconnecting {
            attempt: 2,
            retry_at_ms: 5,
            reason: "x".into(),
            class: ConnectionErrorClass::Timeout,
        },
        &Fresh::default(),
    );
    assert_eq!(axes(&never).2, FreshnessView::NeverRead);
}

#[test]
fn connected_host_whose_state_is_unreadable_keeps_connected_and_is_not_live() {
    let connected = snapshot(TmuxSessionScan::NotRunning);
    let unavailable = LinkStatus::StateUnavailable("tmux did not answer".to_owned().into());
    let mut tracker = StatusTracker::new();
    tracker.update(&connected, &fresh(Some(10), Some(&connected)));
    let view = tracker.update(&unavailable, &fresh(Some(20), Some(&connected)));
    assert_eq!(
        axes(&view),
        (
            &ConnectionView::Connected,
            &HostRuntimeView::CheckFailed {
                reason: "tmux did not answer".into()
            },
            FreshnessView::Cached { at_ms: 20.0 }
        )
    );
    // Subscribing while the state read fails: Connected, never Live.
    let mut late = StatusTracker::new();
    let view = late.update(&unavailable, &Fresh::default());
    assert_eq!(axes(&view).0, &ConnectionView::Connected);
    assert_eq!(axes(&view).2, FreshnessView::NeverRead);
}

#[test]
fn needs_attention_carries_its_class_to_the_view() {
    let mut tracker = StatusTracker::new();
    let view = tracker.update(
        &LinkStatus::NeedsAttention {
            reason: "host key changed".into(),
            retry_at_ms: None,
            class: ConnectionErrorClass::HostKey,
        },
        &Fresh::default(),
    );
    let json = serde_json::to_value(&view).unwrap();
    assert_eq!(json["kind"], "status");
    assert_eq!(json["connection"]["kind"], "needsAttention");
    assert_eq!(json["connection"]["class"], "hostKey");
    assert_eq!(json["runtime"]["kind"], "unchecked");
    assert_eq!(json["survivesLogout"], "unknown");
    assert_eq!(json["freshness"]["kind"], "neverRead");
}

#[test]
fn a_connected_host_whose_herdr_core_needs_an_update_says_so_on_the_runtime_axis() {
    let connected = |herdr| {
        LinkStatus::Connected(Arc::new(HostSnapshot {
            tmux: TmuxSessionScan::NotRunning,
            tmux_version: TmuxVersionRead::NotAsked,
            herdr,
            journal: None,
        }))
    };
    let old = connected(HerdrScan::NeedsUpdate {
        version: "0.1.20".into(),
    });
    let mut tracker = StatusTracker::new();
    let view = tracker.update(&old, &fresh(Some(10), Some(&old)));
    // The connection stays Connected; the runtime says what to update, and
    // a core that needs an update is not a running runtime.
    assert_eq!(axes(&view).0, &ConnectionView::Connected);
    assert_eq!(
        axes(&view).1,
        &HostRuntimeView::NeedsUpdate {
            name: "herdr".into(),
            version: Some("0.1.20".into()),
            reason: Some(format!(
                "Herdr 0.1.20 needs an update. {}",
                crate::inventory::HERDR_RANGE
            )),
        }
    );
    assert!(matches!(&view, LinkView::Status { runtimes, .. } if runtimes.is_empty()));
    // Down, the runtime and its reason are the last ones read.
    let lost = tracker.update(
        &LinkStatus::Unreachable {
            since_ms: 20,
            reason: "no route".into(),
            class: ConnectionErrorClass::NetworkOrDns,
        },
        &fresh(Some(10), Some(&old)),
    );
    assert!(matches!(
        axes(&lost).1,
        HostRuntimeView::NeedsUpdate {
            reason: Some(_),
            ..
        }
    ));
    let running = connected(HerdrScan::Running {
        version: "0.1.22".into(),
        sessions: vec![],
    });
    let view = tracker.update(&running, &fresh(Some(30), Some(&running)));
    assert_eq!(
        axes(&view).1,
        &HostRuntimeView::Running {
            version: Some("0.1.22".into())
        }
    );
}

#[test]
fn a_connected_host_whose_tmux_is_too_old_to_create_says_so_on_the_runtime_axis() {
    let connected = |tmux, version: &str, herdr| {
        LinkStatus::Connected(Arc::new(HostSnapshot {
            tmux,
            tmux_version: TmuxVersionRead::Read(version.to_owned()),
            herdr,
            journal: None,
        }))
    };
    let mut tracker = StatusTracker::new();

    // A running 3.1c server and no Herdr: the host stays Connected, its
    // sessions are still running ones, and the runtime axis names the
    // version and why a create is refused.
    let old = connected(TmuxSessionScan::Sessions(vec![]), "3.1c", HerdrScan::Absent);
    let view = tracker.update(&old, &fresh(Some(10), Some(&old)));
    assert_eq!(axes(&view).0, &ConnectionView::Connected);
    assert_eq!(
        axes(&view).1,
        &HostRuntimeView::NeedsUpdate {
            name: "tmux".into(),
            version: Some("3.1c".into()),
            reason: Some(
                "tmux 3.1c needs an update: new tmux sessions need tmux 3.2 or later. \
                 Its running sessions still open."
                    .into()
            ),
        }
    );
    assert!(matches!(&view, LinkView::Status { runtimes, .. } if runtimes == &["tmux"]));

    // No server yet: the same issue, with no running session to speak of.
    let stopped = connected(TmuxSessionScan::NotRunning, "3.1c", HerdrScan::Absent);
    let view = tracker.update(&stopped, &fresh(Some(20), Some(&stopped)));
    assert!(matches!(
        axes(&view).1,
        HostRuntimeView::NeedsUpdate { name, reason: Some(reason), .. }
            if name == "tmux" && !reason.contains("running sessions")
    ));

    // A running Herdr core does not hide it: a tmux create is still refused.
    let beside = connected(
        TmuxSessionScan::NotRunning,
        "3.1c",
        HerdrScan::Running {
            version: "0.1.22".into(),
            sessions: vec![],
        },
    );
    let view = tracker.update(&beside, &fresh(Some(30), Some(&beside)));
    assert!(matches!(axes(&view).1, HostRuntimeView::NeedsUpdate { name, .. } if name == "tmux"));

    // 3.2 and later run with their version and no issue.
    let current = connected(TmuxSessionScan::Sessions(vec![]), "3.4", HerdrScan::Absent);
    let view = tracker.update(&current, &fresh(Some(40), Some(&current)));
    assert_eq!(
        axes(&view).1,
        &HostRuntimeView::Running {
            version: Some("3.4".into())
        }
    );
    // A version not asked for names none.
    let unread = snapshot(TmuxSessionScan::Sessions(vec![]));
    let view = tracker.update(&unread, &fresh(Some(50), None));
    assert_eq!(axes(&view).1, &HostRuntimeView::Running { version: None });
}

#[test]
fn a_connected_host_whose_tmux_lists_sessions_but_fails_its_version_check_says_so() {
    // A wrapper lists the sessions, and `tmux -V` gives no version, which a
    // create checks first and fails on.
    let failed = LinkStatus::Connected(Arc::new(HostSnapshot {
        tmux: TmuxSessionScan::Sessions(vec![]),
        tmux_version: TmuxVersionRead::Failed("The reply of tmux could not be read.".into()),
        herdr: HerdrScan::Running {
            version: "0.1.22".into(),
            sessions: vec![],
        },
        journal: None,
    }));
    let mut tracker = StatusTracker::new();
    let view = tracker.update(&failed, &fresh(Some(10), Some(&failed)));
    // The host stays Connected, its sessions are still listed, and the
    // runtime axis says why a new tmux session fails, a running Herdr core
    // beside it or not.
    assert_eq!(axes(&view).0, &ConnectionView::Connected);
    assert_eq!(
        axes(&view).1,
        &HostRuntimeView::CheckFailed {
            reason: "tmux sessions are listed, but new ones cannot start: \
                     The reply of tmux could not be read."
                .into()
        }
    );
    assert!(
        matches!(&view, LinkView::Status { runtimes, .. } if runtimes.iter().any(|r| r == "tmux"))
    );
    // Down, the reason is the last one read.
    let lost = tracker.update(
        &LinkStatus::Unreachable {
            since_ms: 20,
            reason: "no route".into(),
            class: ConnectionErrorClass::NetworkOrDns,
        },
        &fresh(Some(10), Some(&failed)),
    );
    assert!(matches!(axes(&lost).1, HostRuntimeView::CheckFailed { .. }));
}

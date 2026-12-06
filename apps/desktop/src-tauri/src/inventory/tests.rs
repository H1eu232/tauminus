// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use serde_json::json;
use tauminus_app::inventory::{
    HostSessions, PaneRecord, RuntimeFact, RuntimeState, ScanFacts, SessionRecord,
};
use tauminus_domain::{
    DiscoveredSession, OsFamily, RuntimeId, RuntimeInstance, SessionKey, UnassignedReason, Window,
};

use super::*;
use crate::ipc_tests::{app, call};

fn record(id: &str, name: &str) -> SessionRecord {
    SessionRecord {
        session: DiscoveredSession {
            key: SessionKey::new(
                HostRef::Saved(HostId::parse("web").unwrap()),
                RuntimeInstance::tmux(10, 20),
                RuntimeId::parse(id).unwrap(),
            ),
            name: name.to_owned(),
            os: OsFamily::Posix,
            home: None,
            windows: vec![Window {
                index: 0,
                id: Some(0),
                name: "sh".into(),
                start_dir: Some("/srv/api".into()),
                current_dir: Some("/srv/api/src".into()),
            }],
        },
        witness: 30,
        attached: 2,
        panes: vec![
            PaneRecord {
                window: 0,
                id: "%0".into(),
                pid: 1,
                dead: false,
                start_dir: Some("/srv/api".into()),
                current_dir: Some("/srv/api/src".into()),
            },
            PaneRecord {
                window: 0,
                id: "%1".into(),
                pid: 2,
                dead: false,
                start_dir: Some("/srv/api".into()),
                current_dir: None,
            },
        ],
        space: None,
        metadata_unavailable: false,
    }
}

fn facts() -> HostSessions {
    let mut sessions = HostSessions::default();
    sessions.apply_success(
        ScanFacts {
            runtimes: vec![RuntimeFact {
                kind: RuntimeKind::Tmux,
                state: RuntimeState::NotRunning,
                version: Some("3.4".into()),
                observed_ms: None,
                session_list_complete: None,
            }],
            sessions: vec![record("$0", "build")],
            skipped: 4,
        },
        1_000,
    );
    sessions
}

#[test]
fn the_view_carries_the_inventory_as_the_ui_reads_it() {
    let snapshot = Snapshot {
        scanning: true,
        sessions: facts(),
        unassigned: Some(1),
        placements: Some(vec![Placement::Project {
            id: ProjectId::parse("api").unwrap(),
            confirmed: false,
        }]),
    };
    let json = serde_json::to_value(view(snapshot, 1)).unwrap();
    assert_eq!(
        json,
        json!({
            "scanning": true,
            "scannedMs": 1000.0,
            "runtimes": [{
                "kind": "tmux",
                "state": "notRunning",
                "version": "3.4",
                "reason": null,
                "observedMs": 1000.0
            }],
            "sessions": [{
                "runtime": "tmux",
                "instance": "tmux:10:20",
                "id": "$0",
                "witness": 30.0,
                "name": "build",
                "attached": 2,
                "windows": [{
                    "index": 0,
                    "id": 0,
                    "name": "sh",
                    "panes": 2,
                    "startDir": "/srv/api",
                    "currentDir": "/srv/api/src"
                }],
                "paneDirectories": [
                    {"id": "%0", "startDir": "/srv/api", "currentDir": "/srv/api/src"},
                    {"id": "%1", "startDir": "/srv/api", "currentDir": null}
                ],
                "placement": {"kind": "project", "projectId": "api", "confirmed": false},
                "space": null,
                "metadataUnavailable": false
            }],
            "skipped": 4,
            "unassigned": 1,
            "new": 1,
            "failure": null,
            "spaces": []
        })
    );
}

#[test]
fn herdr_spaces_reach_the_ui_as_projects_of_the_host_with_the_runtime_state() {
    let herdr = |id: &str, space: Option<&str>, unreadable: bool| {
        let mut one = record(id, id);
        one.session.key = SessionKey::new(
            HostRef::Saved(HostId::parse("web").unwrap()),
            RuntimeInstance::herdr("core").unwrap(),
            RuntimeId::parse(id).unwrap(),
        );
        one.space = space.map(str::to_owned);
        one.metadata_unavailable = unreadable;
        one.panes.clear();
        one
    };
    let mut sessions = facts();
    sessions.apply_runtime(
        RuntimeFact {
            kind: RuntimeKind::Herdr,
            state: RuntimeState::NeedsUpdate,
            version: Some("0.1.20".into()),
            observed_ms: None,
            session_list_complete: None,
        },
        Some(vec![
            herdr("t1", Some("s1"), false),
            herdr("t2", Some("s1"), false),
            herdr("t3", None, true),
        ]),
        1,
    );
    let space = || Placement::Space {
        space: "s1".into(),
        folder: "/srv/train".into(),
    };
    let json = serde_json::to_value(view(
        Snapshot {
            scanning: false,
            sessions,
            unassigned: Some(2),
            placements: Some(vec![
                Placement::Unassigned {
                    reason: UnassignedReason::Outside { window: 0 },
                },
                space(),
                space(),
                Placement::Unassigned {
                    reason: UnassignedReason::MetadataUnavailable,
                },
            ]),
        },
        0,
    ))
    .unwrap();
    assert_eq!(
        json["runtimes"][1],
        json!({
            "kind": "herdr",
            "state": "needsUpdate",
            "version": "0.1.20",
            "reason": HERDR_RANGE,
            "observedMs": 1.0,
        })
    );
    assert_eq!(
        json["spaces"],
        json!([{
            "id": "herdr:core#s1",
            "space": "s1",
            "folder": "/srv/train",
            "name": "train",
        }])
    );
    assert_eq!(
        json["sessions"][1]["placement"],
        json!({"kind": "space", "spaceId": "herdr:core#s1"})
    );
    assert_eq!(json["sessions"][1]["runtime"], "herdr");
    assert_eq!(json["sessions"][1]["space"], "s1");
    assert_eq!(json["sessions"][3]["metadataUnavailable"], true);
    assert_eq!(
        json["sessions"][3]["placement"],
        json!({"kind": "unassigned", "reason": "Metadata unavailable"})
    );
}

#[test]
fn a_failure_reaches_the_ui_as_the_fixed_message_beside_the_last_sessions() {
    let mut sessions = facts();
    sessions.apply_failure(Reason::Overflow, 2_000);
    let json = serde_json::to_value(view(
        Snapshot {
            scanning: false,
            sessions,
            unassigned: None,
            placements: None,
        },
        0,
    ))
    .unwrap();
    assert_eq!(
        json["failure"],
        json!({"message": Reason::Overflow.message(), "atMs": 2000.0})
    );
    assert_eq!(json["sessions"][0]["name"], "build");
    assert_eq!(json["scannedMs"], 1000.0);
    assert_eq!(json["unassigned"], serde_json::Value::Null);
}

#[test]
fn a_lease_that_failed_maps_to_one_scan_reason() {
    for (lease, scan) in [
        (LeaseReason::NotConnected, Reason::NotConnected),
        (LeaseReason::ConnectFailed, Reason::ConnectFailed),
        (LeaseReason::LeaseTimeout, Reason::TimedOut),
        (LeaseReason::Timeout, Reason::TimedOut),
        (LeaseReason::Unreachable, Reason::Unreachable),
        (LeaseReason::WindowsSsh, Reason::Unreachable),
    ] {
        assert_eq!(lease_reason(lease), scan, "{lease:?}");
    }
}

#[test]
fn the_error_codes_tell_busy_from_changed_from_a_store_failure() {
    let busy = error(InventoryError::Busy);
    let changed = error(InventoryError::HostChanged);
    let store = error(InventoryError::Store(
        tauminus_app::state::StateError::Unavailable("x".into()),
    ));
    let code = |e: &CommandError| serde_json::to_value(e).unwrap()["code"].clone();
    assert_eq!(code(&busy), "busy");
    assert_eq!(code(&changed), "cancelled");
    assert_eq!(code(&store), "store_failed");
}

#[test]
fn the_commands_answer_through_ipc_and_a_host_that_cannot_be_reached_is_a_failed_scan() {
    let (app, _dir) = app("inventory-scan");
    // Nothing was scanned: no sessions, no failure, not scanning.
    let read = call(&app, "inventory_sessions_get", json!({"hostId": "web"})).unwrap();
    assert_eq!(read["sessions"], json!([]));
    assert_eq!(read["scanning"], false);
    assert_eq!(read["failure"], serde_json::Value::Null);
    // A saved host the app does not know cannot be logged in to: the scan
    // fails with a fixed message and nothing in the answer comes from the host.
    let scan = call(&app, "inventory_scan", json!({"hostId": "web"})).unwrap();
    assert_eq!(scan["sessions"], json!([]));
    assert_eq!(scan["scanning"], false);
    assert_eq!(scan["failure"]["message"], Reason::Unreachable.message());
    // A bad id is refused before anything runs.
    let bad = call(&app, "inventory_scan", json!({"hostId": ""})).unwrap_err();
    assert_eq!(bad["code"], "invalid_argument");
}

#[test]
fn a_linked_window_shows_under_each_of_its_indices_with_its_pane_once_in_each() {
    let mut linked = record("$0", "build");
    linked.session.windows.push(Window {
        index: 7,
        id: Some(7),
        name: "sh".into(),
        start_dir: None,
        current_dir: None,
    });
    // One pane, listed under both memberships.
    let pane = |window| PaneRecord {
        window,
        id: "%0".into(),
        pid: 1,
        dead: false,
        start_dir: None,
        current_dir: None,
    };
    linked.panes = vec![pane(0), pane(7)];
    let sessions = HostSessions {
        sessions: vec![linked],
        ..HostSessions::default()
    };
    let json = serde_json::to_value(view(
        Snapshot {
            scanning: false,
            sessions,
            unassigned: None,
            placements: None,
        },
        0,
    ))
    .unwrap();
    let windows = json["sessions"][0]["windows"].as_array().unwrap();
    let shape: Vec<(i64, i64)> = windows
        .iter()
        .map(|w| (w["index"].as_i64().unwrap(), w["panes"].as_i64().unwrap()))
        .collect();
    assert_eq!(shape, [(0, 1), (7, 1)]);
}

#[test]
fn a_placement_reaches_the_ui_as_a_project_or_the_reason_it_is_unassigned() {
    use tauminus_domain::ProjectId;
    let mut sessions = facts();
    sessions.sessions.push(record("$1", "scratch"));
    sessions.sessions.push(record("$2", "unplaced"));
    let placed = |placements| {
        let json = serde_json::to_value(view(
            Snapshot {
                scanning: false,
                sessions: sessions.clone(),
                unassigned: None,
                placements,
            },
            0,
        ))
        .unwrap();
        json["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["placement"].clone())
            .collect::<Vec<_>>()
    };
    let known = placed(Some(vec![
        Placement::Project {
            id: ProjectId::parse("api").unwrap(),
            confirmed: true,
        },
        Placement::Unassigned {
            reason: UnassignedReason::Outside { window: 0 },
        },
        Placement::Unassigned {
            reason: UnassignedReason::Span { projects: 2 },
        },
    ]));
    assert_eq!(
        known,
        [
            json!({"kind": "project", "projectId": "api", "confirmed": true}),
            json!({"kind": "unassigned", "reason": "Window 0 is outside every project"}),
            json!({"kind": "unassigned", "reason": "Windows span 2 projects"}),
        ]
    );
    // Projects that could not be read place nothing: every session says so.
    for placement in placed(None) {
        assert_eq!(placement["kind"], "unassigned");
        assert_eq!(placement["reason"], PROJECTS_UNREADABLE);
    }
}

#[test]
fn assigning_a_cached_session_and_removing_its_mapping_replaces_its_placement_without_a_scan() {
    use tauminus_app::inventory::SessionStore;
    use tauminus_app::preflight::HostBindings;
    use tauri::Manager as _;

    use tauminus_app::ports::HostStore as _;
    use tauminus_domain::{Host, HostName, Label};
    let host_id = "web";
    let (app, _dir) = crate::ipc_tests::app_with_builder(
        "assign-session",
        |config| {
            std::fs::create_dir_all(config).unwrap();
            let mut hosts = tauminus_domain::Inventory::default();
            hosts
                .put_host(Host::new(
                    HostId::parse(host_id).unwrap(),
                    Label::parse("Synthetic").unwrap(),
                    HostName::parse("synthetic.invalid").unwrap(),
                ))
                .unwrap();
            let store = tauminus_store::JsonHostStore::new(config.join("hosts.json"));
            tauri::async_runtime::block_on(async {
                let (_, version) = store.load().await.unwrap();
                store.save(&hosts, version).await.unwrap();
            });
            let projects = [("target", host_id), ("foreign", "another")].map(|(id, host)| {
                json!({"id": id, "host": host, "name": "Target", "path": "/outside",
                    "order": 0, "origin": {"kind": "manual"}})
            });
            std::fs::write(
                config.join("projects.json"),
                json!({"version": 1, "projects": projects}).to_string(),
            )
            .unwrap();
        },
        tauri::test::mock_builder(),
    );
    let host = host(host_id).unwrap();
    let state = app.state::<InventoryState>();
    let device = app.state::<crate::settings::StateDb>();
    let db = device.store.as_ref().unwrap();
    let cache = tauminus_store::sessions::StateSessions::new(Arc::clone(db));
    let key = json!({"instance": "tmux:10:20", "runtimeId": "$0"});
    let assign = |id: serde_json::Value| {
        call(
            &app,
            "inventory_set_mapping",
            json!({"hostId": host_id, "key": key, "projectId": id}),
        )
    };
    let read = || call(&app, "inventory_sessions_get", json!({"hostId": host_id})).unwrap();
    let mut sessions = facts();
    sessions.sessions[0].session.key.host = host.clone();
    tauri::async_runtime::block_on(async {
        sessions.binding = state.access.as_ref().unwrap().current(&host).await.unwrap();
        cache.put(&host, &sessions, 1_000).await.unwrap();
    });
    assert_eq!(read()["sessions"][0]["placement"]["kind"], "unassigned");
    assert_eq!(
        assign(json!("home")).unwrap_err()["code"],
        "invalid_argument"
    );
    assert!(
        tauri::async_runtime::block_on(db.mappings())
            .unwrap()
            .is_empty()
    );

    assert_eq!(
        assign(json!("foreign")).unwrap_err()["code"],
        "invalid_argument"
    );
    assign(json!("target")).unwrap();
    assert_eq!(
        read()["sessions"][0]["placement"],
        json!({"kind":"project", "projectId":"target", "confirmed":true})
    );
    assign(serde_json::Value::Null).unwrap();
    assert!(
        tauri::async_runtime::block_on(db.mappings())
            .unwrap()
            .is_empty()
    );
    assert_eq!(read()["sessions"][0]["placement"]["kind"], "unassigned");

    let absent = call(&app, "inventory_set_mapping", json!({
        "hostId": host_id, "key": {"instance": "tmux:10:21", "runtimeId": "$0"}, "projectId":"gone"
    })).unwrap_err();
    assert_eq!(absent["code"], "not_found");
}

#[test]
fn a_runtime_whose_last_read_failed_reaches_the_ui_as_unconfirmed_with_why() {
    let mut sessions = facts();
    sessions.apply_runtime(
        RuntimeFact {
            kind: RuntimeKind::Herdr,
            state: RuntimeState::Running,
            version: Some("0.1.22".into()),
            observed_ms: None,
            session_list_complete: None,
        },
        Some(vec![]),
        1,
    );
    sessions.apply_runtime_failure(RuntimeKind::Herdr, 2);
    let json = serde_json::to_value(view(
        Snapshot {
            scanning: false,
            sessions,
            unassigned: None,
            placements: None,
        },
        0,
    ))
    .unwrap();
    assert_eq!(
        json["runtimes"][1],
        json!({
            "kind": "herdr",
            "state": "unconfirmed",
            "version": "0.1.22",
            "reason": UNCONFIRMED,
            // The failed read is dated apart from the exec scan.
            "observedMs": 2.0,
        })
    );
    // The tmux runtime beside it says nothing of the kind.
    assert_eq!(json["runtimes"][0]["reason"], serde_json::Value::Null);
    assert_eq!(json["failure"], serde_json::Value::Null);
}

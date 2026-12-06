// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use tauminus_app::state::{MAX_SESSION_ROW_BYTES, MemoryStateStore};
use tauminus_domain::HostId;

use super::*;

fn saved() -> HostRef {
    HostRef::Saved(HostId::parse("web").unwrap())
}

fn session(n: u32, name: &str, dir: &str, panes: usize) -> SessionRecord {
    SessionRecord {
        session: DiscoveredSession {
            key: SessionKey::new(
                saved(),
                RuntimeInstance::tmux(4242, 1_700_000_000),
                RuntimeId::parse(&format!("${n}")).unwrap(),
            ),
            name: name.to_owned(),
            os: OsFamily::Posix,
            home: None,
            windows: vec![Window {
                index: 0,
                id: Some(0),
                name: "editor".to_owned(),
                start_dir: Some(dir.to_owned()),
                current_dir: Some(dir.to_owned()),
            }],
        },
        witness: 1_700_000_001,
        attached: 1,
        panes: (0..panes)
            .map(|i| PaneRecord {
                window: 0,
                id: format!("%{i}"),
                pid: 100 + u32::try_from(i).unwrap(),
                dead: false,
                start_dir: Some(dir.to_owned()),
                current_dir: Some(dir.to_owned()),
            })
            .collect(),
        space: None,
        metadata_unavailable: false,
    }
}

fn row(sessions: Vec<SessionRecord>) -> HostSessions {
    HostSessions {
        binding: Some("ab".repeat(32)),
        scanned_ms: Some(77),
        runtimes: vec![RuntimeFact {
            kind: RuntimeKind::Tmux,
            state: RuntimeState::Running,
            version: Some("3.4".to_owned()),
            observed_ms: None,
            session_list_complete: Some(true),
        }],
        sessions,
        skipped: 3,
        failure: Some(Failure {
            reason: Reason::Overflow,
            at_ms: 78,
        }),
    }
}

fn store() -> (Arc<MemoryStateStore>, StateSessions) {
    let state = Arc::new(MemoryStateStore::default());
    (Arc::clone(&state), StateSessions::new(state))
}

#[tokio::test]
async fn a_row_reads_back_as_written_and_a_host_with_none_reads_empty() {
    let (_, sessions) = store();
    assert_eq!(
        sessions.get(&saved()).await.unwrap(),
        HostSessions::default()
    );
    let value = row(vec![session(0, "build", "/srv/api", 2)]);
    sessions.put(&saved(), &value, 78).await.unwrap();
    assert_eq!(sessions.get(&saved()).await.unwrap(), value);
    let other = HostRef::Saved(HostId::parse("db").unwrap());
    assert_eq!(sessions.get(&other).await.unwrap(), HostSessions::default());
}

#[tokio::test]
async fn a_herdr_terminal_keeps_its_space_and_unread_metadata_and_old_rows_still_read() {
    let (state, sessions) = store();
    let mut herdr = session(0, "t1", "/srv/train", 0);
    herdr.session.key = SessionKey::new(
        saved(),
        RuntimeInstance::herdr("core").unwrap(),
        RuntimeId::parse("t1").unwrap(),
    );
    herdr.space = Some("s1".into());
    let mut unread = herdr.clone();
    unread.session.key = SessionKey::new(
        saved(),
        RuntimeInstance::herdr("core").unwrap(),
        RuntimeId::parse("t2").unwrap(),
    );
    unread.space = None;
    unread.metadata_unavailable = true;
    unread.session.windows.clear();
    let mut value = row(vec![herdr, unread]);
    value.runtimes.push(RuntimeFact {
        kind: RuntimeKind::Herdr,
        state: RuntimeState::NeedsUpdate,
        version: Some("0.1.20".into()),
        observed_ms: Some(77),
        session_list_complete: None,
    });
    sessions.put(&saved(), &value, 78).await.unwrap();
    assert_eq!(sessions.get(&saved()).await.unwrap(), value);

    // A row written before these fields existed reads with none of them.
    let old = r#"{"version":1,"binding":null,"scanned_ms":null,"runtimes":[{"kind":"tmux","state":"running","version":"3.4"}],"sessions":[{"instance":"herdr:core","id":"t1","name":"t1","os":"posix","witness":1,"attached":0,"windows":[],"panes":[]}],"skipped":0,"failure":null}"#;
    state
        .put_inventory(
            key(&saved()),
            InventoryCacheRecord {
                payload: old.into(),
                fetched_ms: 1,
            },
        )
        .await
        .unwrap();
    let read = sessions.get(&saved()).await.unwrap();
    assert_eq!(read.sessions[0].space, None);
    assert!(!read.sessions[0].metadata_unavailable);
    assert_eq!(read.runtimes[0].observed_ms, None);
    assert_eq!(read.runtimes[0].session_list_complete, None);
}

#[tokio::test]
async fn the_row_sits_beside_the_preflight_row_and_never_replaces_it() {
    let (state, sessions) = store();
    let preflight = InventoryCacheRecord {
        payload: "{}".into(),
        fetched_ms: 1,
    };
    state
        .put_inventory("ssh:web".into(), preflight.clone())
        .await
        .unwrap();
    sessions
        .put(&saved(), &row(vec![session(0, "build", "/a", 1)]), 2)
        .await
        .unwrap();
    assert_eq!(
        state.inventory("ssh:web".into()).await.unwrap(),
        Some(preflight)
    );
}

#[tokio::test]
async fn a_newer_or_damaged_row_is_refused_by_the_reader_and_named_corrupt() {
    for payload in [
        "{not json",
        r#"{"version":2,"binding":null,"scanned_ms":null,"runtimes":[],"sessions":[],"skipped":0,"failure":null}"#,
        r#"{"version":1,"binding":null,"scanned_ms":null,"runtimes":[],"sessions":[],"skipped":0,"failure":{"code":"password hunter2","at_ms":1}}"#,
    ] {
        let (state, sessions) = store();
        state
            .put_inventory(
                key(&saved()),
                InventoryCacheRecord {
                    payload: payload.into(),
                    fetched_ms: 1,
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(sessions.get(&saved()).await, Err(StateError::Corrupt(_))),
            "{payload}"
        );
    }
}

/// Values at and past every limit. A write either reads back exactly or is
/// refused at write time, and a refused write leaves the old row readable.
#[tokio::test]
async fn every_limit_round_trips_or_is_refused_at_write_time() {
    let name = |n: usize| "n".repeat(n);
    let mut cases: Vec<(String, HostSessions)> = Vec::new();
    for n in [0, 1, 50, 200] {
        let list = (0..n).map(|i| session(i, "s", "/srv", 1)).collect();
        cases.push((format!("{n} sessions"), row(list)));
    }
    for n in [MAX_NAME_CHARS - 1, MAX_NAME_CHARS, MAX_NAME_CHARS + 1] {
        cases.push((
            format!("name of {n}"),
            row(vec![session(0, &name(n), "/a", 0)]),
        ));
    }
    for n in [MAX_PATH - 1, MAX_PATH, MAX_PATH + 1] {
        let dir = format!("/{}", "d".repeat(n - 1));
        cases.push((format!("path of {n}"), row(vec![session(0, "s", &dir, 1)])));
    }
    cases.push((
        "an empty directory".into(),
        row(vec![session(0, "s", "", 1)]),
    ));
    cases.push((
        "a name with a control character".into(),
        row(vec![session(0, "a\u{1b}[31mb", "/a", 0)]),
    ));
    cases.push((
        "the same key twice".into(),
        row(vec![session(0, "a", "/a", 0), session(0, "b", "/a", 0)]),
    ));
    // Many sessions of full-size paths: past the row size the state store says no.
    cases.push((
        "past the row size".into(),
        row((0..120)
            .map(|i| session(i, "s", &format!("/{}", "d".repeat(MAX_PATH - 1)), 4))
            .collect()),
    ));
    let old = row(vec![session(0, "old", "/old", 1)]);
    for (label, value) in cases {
        let (_, sessions) = store();
        sessions.put(&saved(), &old, 1).await.unwrap();
        match sessions.put(&saved(), &value, 2).await {
            Ok(()) => assert_eq!(sessions.get(&saved()).await.unwrap(), value, "{label}"),
            Err(error) => {
                assert!(
                    matches!(error, StateError::Invalid { .. } | StateError::Limit { .. }),
                    "{label}: {error}"
                );
                assert_eq!(
                    sessions.get(&saved()).await.unwrap(),
                    old,
                    "{label}: a refused write leaves the old row readable"
                );
            }
        }
    }
}

#[tokio::test]
async fn the_window_id_round_trips_beside_the_index() {
    let (_, sessions) = store();
    let mut value = row(vec![session(0, "build", "/srv/api", 1)]);
    value.sessions[0].session.windows[0].id = Some(7);
    sessions.put(&saved(), &value, 1).await.unwrap();
    let read = sessions.get(&saved()).await.unwrap();
    assert_eq!(read.sessions[0].session.windows[0].index, 0);
    assert_eq!(read.sessions[0].session.windows[0].id, Some(7));
    assert_eq!(read, value);
}

#[tokio::test]
async fn a_row_without_a_window_id_reads_it_as_none() {
    let payload = r#"{"version":1,"binding":null,"scanned_ms":null,"runtimes":[],"sessions":[{"instance":"tmux:4242:1700000000","id":"$0","name":"build","os":"posix","witness":1,"attached":0,"windows":[{"index":0,"name":"editor","start_dir":null,"current_dir":null}],"panes":[]}],"skipped":0,"failure":null}"#;
    let read = decode(&saved(), payload).unwrap();
    assert_eq!(read.sessions[0].session.windows[0].id, None);
}

#[tokio::test]
async fn the_row_size_limit_is_the_session_row_limit_and_not_the_preflight_one() {
    let (_, sessions) = store();
    // 100 sessions of two panes is well over the 32 KiB of a preflight row.
    let big = row((0..100)
        .map(|i| session(i, "s", "/srv/project", 2))
        .collect());
    assert!(encode(&big).unwrap().len() > 32 * 1024);
    assert!(encode(&big).unwrap().len() < MAX_SESSION_ROW_BYTES);
    sessions.put(&saved(), &big, 1).await.unwrap();
    assert_eq!(sessions.get(&saved()).await.unwrap(), big);
}

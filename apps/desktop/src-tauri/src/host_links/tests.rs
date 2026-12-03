// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use serde_json::json;
use tauminus_domain::Label;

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

    let (previous, original, next) = tauri::async_runtime::block_on(async {
        let previous = with_ssh_host(&hosts, removed.as_str(), |id| Ok(links.disable(&id, true)))
            .await
            .unwrap();
        let original = book.snapshot().await;
        let mut next = original.clone();
        next.remove_host(&removed).unwrap();
        let mut edit = next.host(&retained).unwrap().clone();
        edit.label = Label::parse("new label").unwrap();
        next.put_host(edit).unwrap();
        assert!(book.replace_if(&original, next.clone()).await.unwrap());
        (previous, original, next)
    });
    assert!(!has_stream(&removed));
    assert!(has_stream(&retained));
    assert!(retained_status.has_changed().is_ok());
    assert_eq!(subscribe(&removed).unwrap_err()["code"], "not_found");

    assert!(tauri::async_runtime::block_on(book.replace_if(&next, original)).unwrap());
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
fn a_disabled_host_refuses_new_shell_and_tmux_opens_before_sign_in() {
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
    for (kind, command) in [("shell", "host_connect"), ("tmux", "tmux_open")] {
        let attempt = call(&app, "host_open_begin", json!({"hostId": id, "kind": kind})).unwrap();
        let error = call(
            &app,
            command,
            json!({
                "id": id, "attempt": attempt, "size": {"cols": 80, "rows": 24},
                "onTopology": "__CHANNEL__:1", "onPrompt": "__CHANNEL__:2",
                "onOutput": "__CHANNEL__:3", "onExit": "__CHANNEL__:4"
            }),
        )
        .unwrap_err();
        assert_eq!(error["code"], "not_allowed", "{command}: {error}");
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

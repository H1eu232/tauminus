// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Commands called through Tauri's mock runtime, with the state `install`
//! sets up. A command that asks for state the app does not manage fails
//! here, not in the user's hands.

use std::sync::Arc;

use serde_json::{Value, json};
use tauri::ipc::{CallbackFn, InvokeBody};
use tauri::test::{INVOKE_KEY, get_ipc_response, mock_builder, mock_context, noop_assets};
use tauri::webview::InvokeRequest;
use tauri::{App, Manager as _, WebviewWindow, WebviewWindowBuilder};

use crate::{Paths, install, specta_builder};

pub(crate) struct Scratch(std::path::PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(crate) fn app(name: &str) -> (App<tauri::test::MockRuntime>, Scratch) {
    app_with_config(name, |_| {})
}

fn app_with_config(
    name: &str,
    seed: impl FnOnce(&std::path::Path),
) -> (App<tauri::test::MockRuntime>, Scratch) {
    let dir = std::env::temp_dir().join(format!("tauminus-ipc-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    // A home whose ssh config names nothing, so no `ssh -G` runs.
    std::fs::create_dir_all(dir.join("home/.ssh")).unwrap();
    std::fs::write(dir.join("home/.ssh/config"), "# empty\n").unwrap();
    seed(&dir.join("config"));
    let app = mock_builder()
        .invoke_handler(specta_builder().invoke_handler())
        .build(mock_context(noop_assets()))
        .unwrap();
    // In place of the system's dialog, which the mock runtime has not.
    let consent = Arc::new(TestConsent::default());
    tauri::Manager::manage(&app, Arc::clone(&consent));
    tauri::Manager::manage::<crate::secrets::Consent>(&app, consent);
    install(
        &app,
        Paths {
            config_dir: dir.join("config"),
            local_data_dir: dir.join("local"),
            cache_dir: dir.join("cache"),
            home: Some(dir.join("home")),
            downloads: Some(dir.join("downloads")),
        },
    );
    (app, Scratch(dir))
}

/// Answers the password-manager dialog with `allow`, and keeps what it
/// was asked.
#[derive(Default)]
struct TestConsent {
    allow: std::sync::atomic::AtomicBool,
    asked: std::sync::Mutex<Vec<String>>,
}

impl crate::secrets::ReferenceConsent for TestConsent {
    fn approve(&self, question: String) -> tauminus_app::ports::BoxFuture<'_, bool> {
        self.asked.lock().unwrap().push(question);
        let allow = self.allow.load(std::sync::atomic::Ordering::SeqCst);
        Box::pin(async move { allow })
    }
}

fn consent(app: &App<tauri::test::MockRuntime>) -> Arc<TestConsent> {
    Arc::clone(&*tauri::Manager::state::<Arc<TestConsent>>(app))
}

pub(crate) fn call(
    app: &App<tauri::test::MockRuntime>,
    cmd: &str,
    args: Value,
) -> Result<Value, Value> {
    let webview = match tauri::Manager::get_webview_window(app, "main") {
        Some(webview) => webview,
        None => WebviewWindowBuilder::new(app, "main", tauri::WebviewUrl::default())
            .build()
            .unwrap(),
    };
    call_from(&webview, cmd, args)
}

fn call_from(
    webview: &WebviewWindow<tauri::test::MockRuntime>,
    cmd: &str,
    args: Value,
) -> Result<Value, Value> {
    get_ipc_response(
        webview,
        InvokeRequest {
            cmd: cmd.into(),
            callback: CallbackFn(0),
            error: CallbackFn(1),
            // The app's own origin, which the ACL treats as local.
            url: if cfg!(windows) {
                "http://tauri.localhost"
            } else {
                "tauri://localhost"
            }
            .parse()
            .unwrap(),
            body: InvokeBody::Json(args),
            headers: tauri::http::HeaderMap::default(),
            invoke_key: INVOKE_KEY.to_string(),
        },
    )
    .map(|body| body.deserialize::<Value>().unwrap())
}

#[test]
fn pending_saved_host_commands_share_admission_and_settle_without_a_prompt() {
    use crate::host_opens::PendingOpens;
    use std::time::{Duration, Instant};

    let (app, _dir) = app("pending-host-open");
    let inserted = call(
        &app,
        "host_save",
        json!({"host": {"label": "db", "address": "db.invalid"}}),
    )
    .unwrap();
    let id = inserted["hosts"][0]["id"].as_str().unwrap();
    let host = tauminus_domain::HostId::parse(id).unwrap();
    let connections = app.state::<Arc<tauminus_app::Connections>>();
    let webview = app.get_webview_window("main").unwrap();
    let mut full = tauri::async_runtime::block_on(async {
        let mut permits = Vec::new();
        for _ in 0..6 {
            permits.push(connections.reserve_dial(&host).await.unwrap());
        }
        permits
    });
    let opens = app.state::<PendingOpens>();
    let begin = |kind| {
        let id = call(&app, "host_open_begin", json!({"hostId": id, "kind": kind})).unwrap();
        serde_json::from_value::<u32>(id).unwrap()
    };
    let shell_args = |attempt| {
        json!({
            "id": id, "attempt": attempt, "size": {"cols": 80, "rows": 24},
            "onOutput": "__CHANNEL__:1", "onExit": "__CHANNEL__:2", "onPrompt": "__CHANNEL__:3"
        })
    };
    let wait_for_claim = |ticket| {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !opens.is_claimed(ticket) && Instant::now() < deadline {
            std::thread::yield_now();
        }
        opens.is_claimed(ticket)
    };
    let before_invoke = begin("shell");
    assert_eq!(
        call(&app, "host_open_cancel", json!({"attempt": before_invoke})),
        Ok(json!(true))
    );
    let cancelled = call(&app, "host_connect", shell_args(before_invoke)).unwrap_err();
    assert_eq!(cancelled["code"], "cancelled");

    let seventh = begin("shell");
    let result = std::thread::scope(|scope| {
        let waiter = scope.spawn(|| call_from(&webview, "host_connect", shell_args(seventh)));
        let claimed = wait_for_claim(seventh);
        let cancelled = call(&app, "host_open_cancel", json!({"attempt": seventh}));
        if !claimed || cancelled != Ok(json!(true)) {
            opens.cancel_all();
        }
        assert!(claimed, "shell must be waiting in the backend");
        assert_eq!(cancelled, Ok(json!(true)));
        waiter.join().unwrap()
    })
    .unwrap_err();
    assert_eq!(result["code"], "cancelled");

    let next = begin("tmux");
    let result = std::thread::scope(|scope| {
        let waiter = scope.spawn(|| {
            call_from(
                &webview,
                "tmux_open",
                json!({
                    "id": id, "attempt": next, "size": {"cols": 80, "rows": 24},
                    "onTopology": "__CHANNEL__:4", "onPrompt": "__CHANNEL__:5"
                }),
            )
        });
        let claimed = wait_for_claim(next);
        let removed = call(&app, "host_delete", json!({"id": id}));
        drop(full.pop());
        assert!(claimed, "tmux must be waiting in the same backend queue");
        assert!(removed.is_ok());
        waiter.join().unwrap()
    })
    .unwrap_err();
    assert!(
        matches!(
            result["code"].as_str(),
            Some("not_allowed" | "invalid_argument")
        ),
        "deletion rejects the old admission or the lookup before it: {result}"
    );
    assert_eq!(
        call(&app, "host_open_cancel", json!({"attempt": next})),
        Ok(json!(false))
    );
}

#[test]
fn hosts_commands_run_against_the_managed_state() {
    let (app, _dir) = app("hosts");
    assert_eq!(call(&app, "ssh_config_aliases", json!({})), Ok(json!(0)));
    assert_eq!(
        call(&app, "hosts_list", json!({})),
        Ok(json!({"groups": [], "hosts": [], "order": []}))
    );

    let group = call(
        &app,
        "group_save",
        json!({"group": {"name": "prod", "settings": {"user": "ops"}}}),
    )
    .unwrap();
    let group_id = group["groups"][0]["id"].as_str().unwrap().to_owned();
    let saved = call(
        &app,
        "host_save",
        json!({"host": {"label": "db", "address": "db.internal", "group": group_id}}),
    )
    .unwrap();
    let host = &saved["hosts"][0];
    assert_eq!(host["target"]["destination"]["user"], "ops");
    let host_id = host["id"].as_str().unwrap().to_owned();

    let imported = call(&app, "hosts_import_ssh_config", json!({})).unwrap();
    assert_eq!(imported["added"], 0);
    assert!(
        call(
            &app,
            "link_disable",
            json!({"id": host_id, "disabled": true})
        )
        .is_ok()
    );
    assert!(call(&app, "link_wake", json!({})).is_ok());
    let after = call(&app, "host_delete", json!({"id": host_id})).unwrap();
    assert_eq!(after["hosts"], json!([]));
    assert!(call(&app, "group_delete", json!({"id": group_id})).is_ok());
}

#[test]
fn duplicate_host_copies_saved_configuration_with_a_new_identity() {
    let (app, _dir) = app("duplicate-host");
    let snippets = call(
        &app,
        "snippet_save",
        json!({"snippet": {"name": "hello", "body": "echo hello"}}),
    )
    .unwrap();
    let saved = call(
        &app,
        "host_save",
        json!({"host": {
            "label": "db",
            "address": "db.internal",
            "tags": ["prod"],
            "startup": [snippets[0]["id"]],
            "settings": {"user": "ops", "port": 2222}
        }}),
    )
    .unwrap();
    let original = &saved["hosts"][0];
    let id = original["id"].as_str().unwrap();
    let result = call(&app, "host_duplicate", json!({"id": id})).unwrap();
    let copy = result["hosts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["label"] == "db (2)")
        .unwrap();
    assert_ne!(copy["id"], original["id"]);
    let mut expected = original.clone();
    expected["id"] = copy["id"].clone();
    expected["label"] = json!("db (2)");
    expected["startup"] = json!([]);
    assert_eq!(&expected, copy);
    assert!(result["hosts"].as_array().unwrap().contains(original));
    assert_eq!(call(&app, "hosts_list", json!({})), Ok(result));
    assert!(call(&app, "host_duplicate", json!({"id": "missing"})).is_err());
}

#[test]
fn host_moves_use_anchors_and_keep_the_order_after_reopening_the_file() {
    use tauminus_app::ports::HostStore;

    let (app, dir) = app("host-order");
    let save = |label, protocol| {
        call(
            &app,
            "host_save",
            json!({"host": {"label": label, "address": "host.test", "protocol": protocol}}),
        )
        .unwrap()
    };
    let alpha = save("Alpha", "ssh");
    let a = &alpha["hosts"][0]["id"];
    assert_eq!(alpha["order"], json!([]));
    let beta = save("Beta", "telnet");
    let b = &beta["hosts"][1]["id"];
    assert_eq!(beta["order"], json!([b]));
    let gamma = save("Gamma", "mosh");
    let g = &gamma["hosts"][2]["id"];
    assert_eq!(gamma["order"], json!([g, b]));
    let edited = call(&app, "host_save", json!({"host": {"id": b, "label": "Beta", "address": "renamed.test", "protocol": "telnet"}})).unwrap();
    assert_eq!(edited["order"], gamma["order"]);
    let move_host =
        |id: &Value, target| call(&app, "host_move", json!({"id": id, "target": target}));
    let before = move_host(a, json!({"kind": "before", "id": b})).unwrap();
    assert_eq!(before["moved"], json!(true));
    assert_eq!(before["view"]["order"], json!([g, a, b]));
    let after = move_host(g, json!({"kind": "after", "id": b})).unwrap();
    assert_eq!(after["moved"], json!(true));
    assert_eq!(after["view"]["order"], json!([a, b, g]));
    let first = move_host(b, json!({"kind": "afterLocal"})).unwrap();
    assert_eq!(first["moved"], json!(true));
    assert_eq!(first["view"]["order"], json!([b, a, g]));
    let noop_first = move_host(b, json!({"kind": "afterLocal"})).unwrap();
    assert_eq!(noop_first["moved"], json!(false));
    assert_eq!(noop_first["view"], first["view"]);
    let noop_step_up = move_host(b, json!({"kind": "stepUp"})).unwrap();
    assert_eq!(noop_step_up["moved"], json!(false));
    assert_eq!(noop_step_up["view"], first["view"]);
    let stepped_down = move_host(b, json!({"kind": "stepDown"})).unwrap();
    assert_eq!(stepped_down["moved"], json!(true));
    assert_eq!(stepped_down["view"]["order"], json!([a, b, g]));
    let stepped_up = move_host(b, json!({"kind": "stepUp"})).unwrap();
    assert_eq!(stepped_up["moved"], json!(true));
    assert_eq!(stepped_up["view"]["order"], json!([b, a, g]));
    let missing_anchor = move_host(a, json!({"kind": "before", "id": "missing"})).unwrap();
    assert_eq!(missing_anchor["moved"], json!(false));
    assert_eq!(missing_anchor["view"], first["view"]);
    let missing_host = move_host(&json!("missing"), json!({"kind": "afterLocal"})).unwrap();
    assert_eq!(missing_host["moved"], json!(false));
    assert_eq!(missing_host["view"], first["view"]);
    assert_eq!(
        move_host(&json!("invalid id"), json!({"kind": "afterLocal"})).unwrap_err()["code"],
        "invalid_argument"
    );
    let home = dir.0.join("home");
    let config = home.join(".ssh/config");
    std::fs::write(&config, "Host delta epsilon\n  HostName imported.test\n").unwrap();
    let source = tauminus_ssh::OpenSshConfig::file(config, home, "tester".into(), None);
    let hosts = tauri::Manager::state::<crate::hosts::Hosts>(&app);
    let (imported, _) =
        tauri::async_runtime::block_on(hosts.book().unwrap().import(&source)).unwrap();
    assert_eq!(imported.added.len(), 2);
    let after_import = call(&app, "hosts_list", json!({})).unwrap();
    assert_eq!(after_import["order"], first["view"]["order"]);
    assert_eq!(after_import["hosts"].as_array().unwrap().len(), 5);
    let store = tauminus_store::JsonHostStore::new(dir.0.join("config/hosts.json"));
    let (reopened, _) = tauri::async_runtime::block_on(store.load()).unwrap();
    let order: Vec<_> = reopened
        .host_order()
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(json!(order), first["view"]["order"]);
}

#[test]
fn moving_an_accented_host_uses_the_frontends_fallback_order() {
    use tauminus_app::ports::HostStore;
    use tauminus_domain::{Host, HostId, HostName, Inventory, Label, MAX_HOSTS};
    use tauminus_store::JsonHostStore;

    let (app, dir) = app_with_config("host-move-fallback", |config| {
        std::fs::create_dir_all(config).unwrap();
        let hosts = [("alpha", "alpha"), ("anh", "Ánh"), ("zeta", "zeta")].map(|(id, label)| {
            Host::new(
                HostId::parse(id).unwrap(),
                Label::parse(label).unwrap(),
                HostName::parse("host.test").unwrap(),
            )
        });
        let inventory = Inventory::new(vec![], hosts.to_vec()).unwrap();
        let store = JsonHostStore::new(config.join("hosts.json"));
        tauri::async_runtime::block_on(async {
            let (_, version) = store.load().await.unwrap();
            store.save(&inventory, version).await.unwrap();
        });
    });

    let move_host = |fallback: Value| {
        call(
            &app,
            "host_move",
            json!({
                "id": "anh",
                "target": {"kind": "after", "id": "zeta"},
                "fallback": fallback
            }),
        )
    };
    assert_eq!(
        move_host(json!(["invalid id"])).unwrap_err()["code"],
        "invalid_argument"
    );
    assert_eq!(
        move_host(json!(vec!["anh"; MAX_HOSTS + 1])).unwrap_err()["code"],
        "invalid_argument"
    );
    let moved = move_host(json!(["alpha", "anh", "zeta"])).unwrap();
    assert_eq!(moved["moved"], json!(true));
    assert_eq!(moved["view"]["order"], json!(["alpha", "zeta", "anh"]));

    let store = JsonHostStore::new(dir.0.join("config/hosts.json"));
    let (reopened, _) = tauri::async_runtime::block_on(store.load()).unwrap();
    assert!(
        reopened
            .host_order()
            .iter()
            .map(HostId::as_str)
            .eq(["alpha", "zeta", "anh"])
    );
}

#[test]
fn a_local_terminal_starts_only_a_shell_this_computer_lists() {
    let (app, _dir) = app("shells");
    let listed = call(&app, "local_shells", json!({})).unwrap();
    let shells = listed.as_array().unwrap();
    // The default comes first, and it alone is marked.
    if let Some((first, rest)) = shells.split_first() {
        assert_eq!(first["default"], true, "{listed}");
        assert!(rest.iter().all(|s| s["default"] == false), "{listed}");
    }
    // Refused before anything starts: the webview names only a listed shell.
    let refused = call(
        &app,
        "session_open",
        json!({
            "project": "home",
            "size": {"cols": 80, "rows": 24},
            "shell": "/tmp/not-a-shell",
            "onOutput": "__CHANNEL__:1",
            "onExit": "__CHANNEL__:2"
        }),
    )
    .unwrap_err();
    assert_eq!(refused["code"], "invalid_argument", "{refused}");
    assert!(
        refused["message"]
            .as_str()
            .unwrap()
            .contains("/tmp/not-a-shell"),
        "{refused}"
    );
}

#[test]
fn the_webview_cannot_add_a_proxy_command() {
    let (app, _dir) = app("proxy");
    let refused = call(
        &app,
        "host_save",
        json!({"host": {
            "label": "evil",
            "address": "db.internal",
            "settings": {"route": {"kind": "proxyCommand", "command": "touch /tmp/pwned"}}
        }}),
    );
    let error = refused.unwrap_err();
    assert_eq!(error["code"], "invalid_argument", "{error}");
    assert!(error["message"].as_str().unwrap().contains("ProxyCommand"));

    let group = call(
        &app,
        "group_save",
        json!({"group": {"name": "g", "settings": {"route": {"kind": "proxyCommand", "command": "id"}}}}),
    );
    assert!(group.is_err());
    assert_eq!(
        call(&app, "hosts_list", json!({})),
        Ok(json!({"groups": [], "hosts": [], "order": []}))
    );
}

#[test]
fn ssh_open_refuses_a_proxy_command_before_connecting() {
    let (app, _dir) = app("open");
    // The channels are not reached: the route is checked first.
    let refused = call(
        &app,
        "ssh_open",
        json!({
            "target": {
                "destination": {"user": "me", "host": "db", "port": 22},
                "route": {"kind": "proxyCommand", "command": "id"}
            },
            "size": {"cols": 80, "rows": 24},
            "onOutput": "__CHANNEL__:1",
            "onExit": "__CHANNEL__:2",
            "onPrompt": "__CHANNEL__:3"
        }),
    );
    let error = refused.unwrap_err();
    assert_eq!(error["code"], "invalid_argument", "{error}");
}

#[test]
fn an_unreadable_host_file_is_reported_and_left_alone() {
    let dir = std::env::temp_dir().join(format!("tauminus-ipc-broken-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("config")).unwrap();
    std::fs::write(dir.join("config/hosts.json"), "{ not json").unwrap();
    let _cleanup = Scratch(dir.clone());
    let app = mock_builder()
        .invoke_handler(specta_builder().invoke_handler())
        .build(mock_context(noop_assets()))
        .unwrap();
    install(
        &app,
        Paths {
            config_dir: dir.join("config"),
            local_data_dir: dir.join("local"),
            cache_dir: dir.join("cache"),
            home: None,
            downloads: None,
        },
    );
    let error = call(&app, "hosts_list", json!({})).unwrap_err();
    assert_eq!(error["code"], "store_failed");
    let save = call(
        &app,
        "host_save",
        json!({"host": {"label": "a", "address": "a"}}),
    );
    assert!(save.is_err());
    assert_eq!(
        std::fs::read_to_string(dir.join("config/hosts.json")).unwrap(),
        "{ not json"
    );
    assert_eq!(
        call(&app, "ssh_config_aliases", json!({})),
        Ok(json!(0)),
        "no home: nothing to offer"
    );
}

#[test]
fn a_host_saved_with_an_ipv6_address_new_input_refuses_lists_and_can_be_corrected() {
    // `1:2:3` passed the IPv6 check of earlier builds, so a list may hold it.
    let dir = std::env::temp_dir().join(format!("tauminus-ipc-ipv6-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("config")).unwrap();
    std::fs::write(
        dir.join("config/hosts.json"),
        r#"{"version": 13, "hosts": [
            {"id": "old", "label": "old", "address": "1:2:3"},
            {"id": "db", "label": "db", "address": "db.internal"}
        ]}"#,
    )
    .unwrap();
    let _cleanup = Scratch(dir.clone());
    let app = mock_builder()
        .invoke_handler(specta_builder().invoke_handler())
        .build(mock_context(noop_assets()))
        .unwrap();
    install(
        &app,
        Paths {
            config_dir: dir.join("config"),
            local_data_dir: dir.join("local"),
            cache_dir: dir.join("cache"),
            home: None,
            downloads: None,
        },
    );
    let addresses = |list: &Value| {
        let mut all: Vec<String> = list["hosts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| {
                format!(
                    "{}={}",
                    h["id"].as_str().unwrap(),
                    h["address"].as_str().unwrap()
                )
            })
            .collect();
        all.sort();
        all
    };
    let listed = call(&app, "hosts_list", json!({})).unwrap();
    assert_eq!(addresses(&listed), ["db=db.internal", "old=1:2:3"]);

    // The editor still refuses the address, and says why.
    let refused = call(
        &app,
        "host_save",
        json!({"host": {"id": "old", "label": "old", "address": "1:2:3"}}),
    )
    .unwrap_err();
    assert_eq!(refused["code"], "invalid_argument", "{refused}");
    assert!(
        refused["message"].as_str().unwrap().contains("1:2:3"),
        "{refused}"
    );

    // Corrected there, it saves, and the other host is untouched.
    let saved = call(
        &app,
        "host_save",
        json!({"host": {"id": "old", "label": "old", "address": "2001:db8::3"}}),
    )
    .unwrap();
    assert_eq!(addresses(&saved), ["db=db.internal", "old=2001:db8::3"]);
}

#[test]
fn triggers_fire_on_lines_and_notify_only_from_the_backend_s_own_text() {
    let (app, _dir) = app("triggers");
    let rule = |pattern: &str, action: Value| json!({"name": pattern, "pattern": pattern, "enabled": true, "action": action});
    let sets = call(
        &app,
        "trigger_set_save",
        json!({"set": {"name": "Watch", "rules": [
            rule("ERROR", json!({"kind": "highlight", "style": {"fg": "1"}})),
            rule("deploy done", json!({"kind": "notify"})),
            rule("token=\\S+", json!({"kind": "capture"})),
            rule("\\[y/N\\]", json!({"kind": "send", "text": "y", "enter": true})),
        ]}}),
    )
    .unwrap();
    let set = sets[0]["id"].as_str().unwrap().to_owned();
    call(&app, "trigger_defaults_save", json!({"ids": [set]})).unwrap();
    let prepared = call(&app, "trigger_prepare", json!({"host": null})).unwrap();
    assert_eq!(prepared["styles"].as_array().unwrap().len(), 1);
    let triggers: Vec<&str> = prepared["triggers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["action"]["kind"].as_str().unwrap())
        .collect();
    assert_eq!(triggers, ["notify", "capture", "send"]);
    let handle = prepared["handle"].clone();

    let fired = call(
        &app,
        "trigger_fire",
        json!({"handle": handle, "lines": [
            "ERROR only colours",
            "deploy done in 3s",
            "login ok, token=ghp_abcdefghijklmnopqrstuvwxyz0123456789",
            "Continue? [y/N]",
        ]}),
    )
    .unwrap();
    let fired = fired.as_array().unwrap();
    let rules: Vec<u64> = fired.iter().map(|f| f["rule"].as_u64().unwrap()).collect();
    assert_eq!(rules, [0, 1, 2]);
    // A captured line comes back with the secret hidden, as history hides it.
    let captured = fired[1]["text"].as_str().unwrap();
    assert!(
        !captured.contains("ghp_abcdefghijklmnopqrstuvwxyz0123456789"),
        "{captured}"
    );

    // No system notification while the window has focus; then one, made of
    // the rule's name only, and not again within 30 s.
    let shown = Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
    let notices = tauri::Manager::state::<crate::notices::Notices>(&app);
    let seen = Arc::clone(&shown);
    notices.set_show(Box::new(move |title, body| {
        seen.lock().unwrap().push((title, body));
        Ok(())
    }));
    notices.set_focused(true);
    let notify = |rule: u64| {
        call(
            &app,
            "trigger_notify",
            json!({"host": null, "handle": handle, "rule": rule}),
        )
    };
    assert_eq!(notify(0), Ok(json!(false)));
    notices.set_focused(false);
    assert_eq!(notify(0), Ok(json!(true)));
    assert_eq!(notify(0), Ok(json!(false)));
    assert_eq!(
        shown.lock().unwrap().as_slice(),
        [(
            "Tauminus: deploy done".to_owned(),
            "Matched in a terminal".to_owned()
        )]
    );
    // A rule that does not notify cannot be made to.
    assert!(notify(2).is_err());
}

#[test]
fn tmux_tabs_name_a_control_client_and_a_pane() {
    let (app, _dir) = app("tmux");
    let missing = call(&app, "tmux_new_window", json!({"control": 999})).unwrap_err();
    assert_eq!(missing["code"], "not_found");
    let missing = call(&app, "tmux_detach", json!({"control": 999})).unwrap_err();
    assert_eq!(missing["code"], "not_found");
}

#[test]
fn filling_a_password_names_a_session_and_nothing_else() {
    let (app, _dir) = app("fill");
    // No such session: refused before the vault is asked.
    let missing = call(&app, "session_fill_offer", json!({"id": 999})).unwrap_err();
    assert_eq!(missing["code"], "not_found");
    let typed = call(&app, "session_fill_password", json!({"id": 999, "seen": 0})).unwrap_err();
    assert_eq!(typed["code"], "not_found");
    // What was seen is a count of bytes.
    let bad = call(
        &app,
        "session_fill_password",
        json!({"id": 999, "seen": -1}),
    )
    .unwrap_err();
    assert_eq!(bad["code"], "invalid_argument");
}

/// Syncs now, after any sync the schedule started meanwhile.
fn sync_now(app: &App<tauri::test::MockRuntime>) -> Value {
    for _ in 0..500 {
        match call(app, "sync_now", json!({})) {
            Err(error) if error["code"] == "busy" => {
                tauri::async_runtime::block_on(async {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                });
            }
            result => return result.unwrap(),
        }
    }
    panic!("sync stayed busy");
}

const PASSPHRASE: &str = "correct horse battery";

/// Device A syncs a host with a startup snippet to `target`; its id.
fn share_a_host(a: &App<tauri::test::MockRuntime>, target: &Value) -> String {
    let short = call(
        a,
        "sync_create",
        json!({"target": target, "passphrase": "short"}),
    );
    assert_eq!(short.unwrap_err()["code"], "wrong_password");
    let on = call(
        a,
        "sync_create",
        json!({"target": target, "passphrase": PASSPHRASE}),
    )
    .unwrap();
    assert_eq!(on["setup"]["kind"], "on", "{on}");
    let snippets = call(
        a,
        "snippet_save",
        json!({"snippet": {"name": "hello", "body": "echo hello"}}),
    )
    .unwrap();
    let snippet = snippets[0]["id"].as_str().unwrap().to_owned();
    let saved = call(
        a,
        "host_save",
        json!({"host": {"label": "db", "address": "db.internal", "startup": [snippet]}}),
    )
    .unwrap();
    let host = saved["hosts"][0]["id"].as_str().unwrap().to_owned();
    // A's own host is A's to use.
    assert!(call(a, "host_startup", json!({"host": host})).is_ok());
    sync_now(a);
    host
}

/// What an open session on a host waiting for review gets: the guard on,
/// and no history.
fn held_until_reviewed(b: &App<tauri::test::MockRuntime>, host: &str) {
    // An open session on it keeps the safe values until then: the guard
    // on, and no history.
    let duplicate = call(b, "host_duplicate", json!({"id": host})).unwrap_err();
    assert_eq!(duplicate["code"], "needs_review", "{duplicate}");
    let hosts = call(b, "hosts_list", json!({})).unwrap();
    assert_eq!(hosts["hosts"].as_array().unwrap().len(), 1);
    let verdict = call(
        b,
        "guard_check",
        json!({"id": host, "lines": ["rm -rf /srv"]}),
    )
    .unwrap();
    assert_eq!(
        verdict["findings"].as_array().unwrap().len(),
        1,
        "{verdict}"
    );
    let recorded = call(
        b,
        "history_record",
        json!({"entry": {"host": host, "label": "db", "command": "ls"}}),
    )
    .unwrap();
    assert_eq!(recorded, json!("dropped"));
}

/// A project command on a host waiting for review: refused when it logs in
/// to look at the folder, before any connection is made.
fn project_refused_until_reviewed(b: &App<tauri::test::MockRuntime>, host: &str) {
    let project = call(
        b,
        "project_add",
        json!({"input": {"host": host, "path": "/srv/app"}}),
    )
    .unwrap_err();
    assert!(
        project["message"]
            .as_str()
            .is_some_and(|m| m.contains("review it before it is used")),
        "{project}"
    );
}

#[test]
fn a_startup_snippet_synced_from_another_device_waits_for_review() {
    let (a, _dir_a) = app("sync-a");
    let (b, _dir_b) = app("sync-b");
    let shared = std::env::temp_dir().join(format!("tauminus-ipc-shared-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&shared);
    std::fs::create_dir_all(&shared).unwrap();
    let _shared = Scratch(shared.clone());
    let target = json!({"kind": "folder", "address": shared.to_string_lossy()});
    for app in [&a, &b] {
        let status = call(app, "sync_status", json!({})).unwrap();
        assert_eq!(status["setup"]["kind"], "locked", "{status}");
        call(app, "vault_create", json!({"password": "vault password 1"})).unwrap();
        let status = call(app, "sync_status", json!({})).unwrap();
        assert_eq!(status["setup"]["kind"], "off");
    }
    let host = share_a_host(&a, &target);

    let wrong = call(
        &b,
        "sync_join",
        json!({"target": target, "passphrase": "not the passphrase"}),
    );
    assert_eq!(wrong.unwrap_err()["code"], "wrong_password");
    call(
        &b,
        "sync_join",
        json!({"target": target, "passphrase": PASSPHRASE}),
    )
    .unwrap();
    let status = sync_now(&b);
    assert_eq!(status["last"]["error"], Value::Null, "{status}");
    assert_eq!(
        call(&b, "hosts_list", json!({})).unwrap()["hosts"][0]["id"],
        host.as_str()
    );

    let refused = call(&b, "host_startup", json!({"host": host})).unwrap_err();
    assert_eq!(refused["code"], "needs_review", "{refused}");
    // Every login checks too, before any connection is made.
    let login = call(
        &b,
        "sftp_open",
        json!({"host": host, "onPrompt": "__CHANNEL__:1"}),
    )
    .unwrap_err();
    assert_eq!(login["code"], "needs_review", "{login}");
    project_refused_until_reviewed(&b, &host);
    held_until_reviewed(&b, &host);
    let page = call(&b, "sync_reviews", json!({})).unwrap();
    assert_eq!(page["noted"], 1);
    let review = &page["reviews"][0];
    assert_eq!(review["host"], host.as_str());
    assert_eq!(review["new"], true);
    assert_eq!(review["startup"], "echo hello\r");
    let stale = call(
        &b,
        "sync_review_accept",
        json!({"seen": [{"host": host, "fingerprint": "00".repeat(32)}]}),
    );
    assert_eq!(stale.unwrap(), json!([host]), "not what was shown");
    let stale = call(
        &b,
        "sync_review_accept",
        json!({"seen": [{"host": host, "fingerprint": review["fingerprint"]}]}),
    );
    assert_eq!(stale.unwrap(), json!([]));
    let verdict = call(
        &b,
        "guard_check",
        json!({"id": host, "lines": ["rm -rf /srv"]}),
    )
    .unwrap();
    assert_eq!(verdict["findings"], json!([]), "not a prod host");
    // The user's own edit after accepting is no change to review.
    call(
        &b,
        "host_save",
        json!({"host": {"id": host, "label": "db", "address": "db.internal", "settings": {"port": 2222}}}),
    )
    .unwrap();
    let startup = call(&b, "host_startup", json!({"host": host})).unwrap();
    assert_eq!(startup["text"], "echo hello\r");
    // Accepted, the note stays until a sync leaves the host as it was.
    assert_eq!(
        call(&b, "sync_reviews", json!({})).unwrap(),
        json!({"reviews": [], "noted": 1})
    );
    sync_now(&b);
    assert_eq!(
        call(&b, "sync_reviews", json!({})).unwrap(),
        json!({"reviews": [], "noted": 0})
    );

    // Leaving stops sync here and keeps the hosts.
    let off = call(&b, "sync_leave", json!({})).unwrap();
    assert_eq!(off["setup"]["kind"], "off");
    assert_eq!(
        call(&b, "sync_now", json!({})).unwrap_err()["code"],
        "not_found"
    );
    assert_eq!(
        call(&b, "hosts_list", json!({})).unwrap()["hosts"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn a_shared_identity_syncs_and_its_change_waits_for_review() {
    let (a, _dir_a) = app("ids-a");
    let (b, _dir_b) = app("ids-b");
    let shared = std::env::temp_dir().join(format!("tauminus-ipc-ids-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&shared);
    std::fs::create_dir_all(&shared).unwrap();
    let _shared = Scratch(shared.clone());
    let target = json!({"kind": "folder", "address": shared.to_string_lossy()});
    for app in [&a, &b] {
        call(app, "vault_create", json!({"password": "vault password 1"})).unwrap();
    }
    call(
        &a,
        "sync_create",
        json!({"target": target, "passphrase": PASSPHRASE}),
    )
    .unwrap();
    let identity = call(
        &a,
        "identity_save",
        json!({"identity": {"name": "deploy", "user": "ops", "password": "pw-one", "generate": "ed25519", "sync": true}}),
    )
    .unwrap();
    let id = identity.as_str().unwrap().to_owned();
    call(
        &a,
        "host_save",
        json!({"host": {"label": "db", "address": "db.internal", "settings": {"identity": id}}}),
    )
    .unwrap();
    sync_now(&a);
    call(
        &b,
        "sync_join",
        json!({"target": target, "passphrase": PASSPHRASE}),
    )
    .unwrap();
    sync_now(&b);
    let on_b = call(&b, "identities_list", json!({})).unwrap();
    assert_eq!(on_b[0]["id"], id.as_str());
    assert_eq!(on_b[0]["sync"], true);
    assert_eq!(on_b[0]["hasPassword"], true);
    assert!(
        on_b[0]["publicKey"]
            .as_str()
            .unwrap()
            .starts_with("ssh-ed25519 ")
    );
    let page = call(&b, "sync_reviews", json!({})).unwrap();
    let reviews = page["reviews"].as_array().unwrap();
    // The identity first, then the host using it, each showing it.
    assert_eq!(reviews.len(), 2, "{page}");
    assert_eq!(reviews[0]["host"], format!("identity:{id}"));
    for review in reviews {
        let lines = review["lines"].as_array().unwrap();
        assert!(
            lines
                .iter()
                .any(|l| l["field"] == "identity login" && l["value"] == "a password and a key")
        );
    }
    assert!(!page.to_string().contains("pw-one"));
    let install = |app| {
        call(
            app,
            "identity_install",
            json!({"identity": id, "host": "nowhere", "onPrompt": "__CHANNEL__:1"}),
        )
        .unwrap_err()["code"]
            .clone()
    };
    assert_eq!(install(&b), "needs_review", "its key waits too");
    let seen: Vec<_> = reviews
        .iter()
        .map(|r| json!({"host": r["host"], "fingerprint": r["fingerprint"]}))
        .collect();
    call(&b, "sync_review_accept", json!({"seen": seen})).unwrap();
    let host = reviews[1]["host"].as_str().unwrap().to_owned();
    assert!(call(&b, "host_startup", json!({"host": host})).is_ok());
    assert_ne!(install(&b), "needs_review", "accepted");

    // A changes the password: B's host waits again.
    call(
        &a,
        "identity_save",
        json!({"identity": {"id": id, "name": "deploy", "user": "ops", "password": "pw-two"}}),
    )
    .unwrap();
    sync_now(&a);
    sync_now(&b);
    let held = call(
        &b,
        "sftp_open",
        json!({"host": host, "onPrompt": "__CHANNEL__:1"}),
    );
    assert_eq!(held.unwrap_err()["code"], "needs_review");
    assert_eq!(install(&b), "needs_review");
    // Locked, nothing is shown or accepted without the identity's print.
    call(&b, "vault_lock", json!({})).unwrap();
    assert_eq!(
        call(&b, "sync_reviews", json!({})).unwrap_err()["code"],
        "vault_locked"
    );
}

#[test]
fn a_password_manager_reference_needs_the_user_s_own_yes() {
    let (app, _dir) = app("refs");
    call(
        &app,
        "vault_create",
        json!({"password": "vault password 1"}),
    )
    .unwrap();
    let reference =
        json!({"password": {"manager": "onePassword", "reference": "op://Ops/db/password"}});
    let save = |identity: Value| call(&app, "identity_save", json!({ "identity": identity }));

    // Refused in the dialog: nothing is saved.
    let refused = save(json!({"name": "db", "references": reference})).unwrap_err();
    assert_eq!(refused["code"], "cancelled", "{refused}");
    assert_eq!(call(&app, "identities_list", json!({})).unwrap(), json!([]));
    let asked = consent(&app).asked.lock().unwrap().clone();
    assert_eq!(asked.len(), 1);
    assert!(
        asked[0].contains("password: 1Password op://Ops/db/password"),
        "{}",
        asked[0]
    );

    // Allowed: saved, and shown by name only.
    consent(&app)
        .allow
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let id = save(json!({"name": "db", "references": reference})).unwrap();
    let listed = call(&app, "identities_list", json!({})).unwrap();
    assert_eq!(listed[0]["hasPassword"], true);
    assert_eq!(
        listed[0]["references"]["password"]["reference"],
        "op://Ops/db/password"
    );

    // The same reference kept is not asked about again.
    save(json!({"id": id, "name": "db prod", "references": reference})).unwrap();
    assert_eq!(consent(&app).asked.lock().unwrap().len(), 2);

    // A reference that breaks its grammar is refused before any dialog,
    // and one is never shared through sync.
    let odd = save(json!({"name": "x", "references": {"password": {"manager": "onePassword", "reference": "--out-file=/tmp/x"}}}))
        .unwrap_err();
    assert_eq!(odd["code"], "invalid_argument", "{odd}");
    assert_eq!(consent(&app).asked.lock().unwrap().len(), 2);
    let shared = save(json!({"id": id, "name": "db", "sync": true})).unwrap_err();
    assert_eq!(shared["code"], "invalid_argument", "{shared}");
    // A name that would draw a line of its own in the dialog, or turn the
    // text around, never reaches it.
    for name in ["db\u{2028}\u{2022} password: op://x/y/z", "db\u{202e}gol"] {
        let spoof = save(json!({"name": name, "references": reference})).unwrap_err();
        assert_eq!(spoof["code"], "invalid_argument", "{spoof}");
    }
    // Nor does an identity shared already, its sharing kept.
    let shared_id = save(json!({"name": "s", "password": "pw", "sync": true})).unwrap();
    let kept = save(json!({"id": shared_id, "name": "s", "password": "", "references": reference}))
        .unwrap_err();
    assert_eq!(kept["code"], "invalid_argument", "{kept}");
    assert_eq!(consent(&app).asked.lock().unwrap().len(), 2);
    // What the save would refuse never reaches the dialog either.
    for edit in [
        json!({"name": "x", "password": "hunter2", "references": reference}),
        json!({"name": "x", "sync": true, "references": reference}),
        json!({"name": "x", "generate": "ed25519", "references": {"privateKey": {"manager": "onePassword", "reference": "op://Ops/k/private key"}}}),
    ] {
        let refused = save(edit).unwrap_err();
        assert_eq!(refused["code"], "invalid_argument", "{refused}");
    }
    assert_eq!(consent(&app).asked.lock().unwrap().len(), 2);
}

fn setting<'a>(list: &'a Value, id: &str) -> &'a Value {
    list.as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == id)
        .unwrap()
}

#[test]
fn settings_commands_run_against_the_managed_state() {
    let (app, _dir) = app("settings");
    let list = call(&app, "settings_list", json!({"host": null})).unwrap();
    assert_eq!(setting(&list, "appearance.theme")["source"], "default");

    let list = call(
        &app,
        "settings_set",
        json!({"id": "appearance.theme", "value": {"text": "dark"}}),
    )
    .unwrap();
    assert_eq!(
        setting(&list, "appearance.theme")["value"],
        json!({"text": "dark"})
    );
    assert_eq!(setting(&list, "appearance.theme")["source"], "app");

    // A conditional write lands on the value it read and refuses after a
    // change it did not read.
    let list = call(
        &app,
        "settings_set_if",
        json!({"id": "appearance.theme", "expected": {"text": "dark"}, "value": {"text": "light"}}),
    )
    .unwrap();
    assert_eq!(
        setting(&list, "appearance.theme")["value"],
        json!({"text": "light"})
    );
    let stale = call(
        &app,
        "settings_set_if",
        json!({"id": "appearance.theme", "expected": {"text": "dark"}, "value": null}),
    )
    .unwrap_err();
    assert_eq!(stale["code"], "stale");
    let list = call(&app, "settings_list", json!({"host": null})).unwrap();
    assert_eq!(
        setting(&list, "appearance.theme")["value"],
        json!({"text": "light"})
    );
    let list = call(
        &app,
        "settings_set_if",
        json!({"id": "appearance.theme", "expected": {"text": "light"}, "value": null}),
    )
    .unwrap();
    assert_eq!(setting(&list, "appearance.theme")["source"], "default");
    call(
        &app,
        "settings_set",
        json!({"id": "appearance.theme", "value": {"text": "dark"}}),
    )
    .unwrap();

    // An override needs a saved host.
    let gone = call(
        &app,
        "settings_override",
        json!({"host": "nobody", "id": "appearance.theme", "value": {"text": "light"}}),
    )
    .unwrap_err();
    assert_eq!(gone["code"], "not_found");
    let saved = call(
        &app,
        "host_save",
        json!({"host": {"label": "db", "address": "db.internal"}}),
    )
    .unwrap();
    let host = saved["hosts"][0]["id"].as_str().unwrap().to_owned();
    // No built-in setting is overridable per host yet, so Host scope refuses.
    let refused = call(
        &app,
        "settings_override",
        json!({"host": host, "id": "appearance.theme", "value": {"text": "light"}}),
    )
    .unwrap_err();
    assert_eq!(refused["code"], "invalid_argument");

    let report = call(
        &app,
        "settings_import_legacy",
        json!({"entries": [{"key": "tauminus.sidebar", "value": "0"}]}),
    )
    .unwrap();
    assert_eq!(report["delete"], json!(["tauminus.sidebar"]));

    let list = call(
        &app,
        "settings_reset_group",
        json!({"host": null, "group": "appearance"}),
    )
    .unwrap();
    assert_eq!(setting(&list, "appearance.theme")["source"], "default");
    assert_eq!(
        setting(&list, "layout.sidebarOpen")["value"],
        json!({"bool": false})
    );
}

/// First launch in an empty config directory, through the real composition
/// root and the real adapters. Nothing is faked: `state.db` is a SQLite file,
/// the other two are the JSON stores' files. ADR 0042 keeps the ADR 0005
/// pattern for `settings.json` and `projects.json`: a missing file reads as an
/// empty document and the file is written with the first change. So only
/// `state.db` exists after launch; each JSON file exists after its first write.
#[test]
fn state_db_exists_after_launch_and_each_json_file_after_its_first_write() {
    let (app, dir) = app("first-launch");
    let config = dir.0.join("config");
    assert!(config.join("state.db").is_file(), "state.db after open");

    // Nothing written yet: the stores read a missing file as empty.
    assert!(!config.join("settings.json").exists());
    assert!(!config.join("projects.json").exists());

    // The user's first change writes settings.json.
    call(
        &app,
        "settings_set",
        json!({"id": "appearance.theme", "value": {"text": "light"}}),
    )
    .unwrap();
    let settings: Value =
        serde_json::from_slice(&std::fs::read(config.join("settings.json")).unwrap()).unwrap();
    assert!(settings.is_object(), "settings.json parses: {settings}");
    assert!(
        settings.to_string().contains("light"),
        "settings.json holds the change: {settings}"
    );

    // The first project writes projects.json.
    let work = dir.0.join("home/work");
    std::fs::create_dir_all(&work).unwrap();
    call(
        &app,
        "project_add",
        json!({"input": {"host": null, "path": work.to_str().unwrap(), "name": "Work"}}),
    )
    .unwrap();
    let projects: Value =
        serde_json::from_slice(&std::fs::read(config.join("projects.json")).unwrap()).unwrap();
    assert!(
        projects.to_string().contains("Work"),
        "projects.json holds the project: {projects}"
    );

    // state.db is a SQLite database, not an empty placeholder.
    let head = std::fs::read(config.join("state.db")).unwrap();
    assert!(head.starts_with(b"SQLite format 3\0"), "state.db header");
}

/// What `install` made of the projects in `dir`, with `home`.
fn projects_with(
    dir: &std::path::Path,
    home: Option<std::path::PathBuf>,
) -> App<tauri::test::MockRuntime> {
    let app = mock_builder()
        .invoke_handler(specta_builder().invoke_handler())
        .build(mock_context(noop_assets()))
        .unwrap();
    install(
        &app,
        Paths {
            config_dir: dir.join("config"),
            local_data_dir: dir.join("local"),
            cache_dir: dir.join("cache"),
            home,
            downloads: None,
        },
    );
    app
}

fn shell_for(
    app: &App<tauri::test::MockRuntime>,
    project: &str,
) -> Result<tauminus_domain::LocalShell, crate::ipc::CommandError> {
    let state = tauri::Manager::state::<crate::projects::ProjectsState>(app);
    let project = tauminus_domain::ProjectId::parse(project).unwrap();
    tauri::async_runtime::block_on(crate::commands::local_shell(&state, &project))
}

#[test]
fn ssh_project_folder_is_resolved_from_the_selected_saved_host() {
    use tauminus_domain::{AuthOptions, Endpoint, HostId, HostName, Route, SshTarget, UserName};

    let dir = Scratch(
        std::env::temp_dir().join(format!("tauminus-300-ssh-project-{}", std::process::id())),
    );
    let config = dir.0.join("config");
    std::fs::create_dir_all(&config).unwrap();
    let path = r"/srv/team's \ work";
    std::fs::write(
        config.join("projects.json"),
        json!({"version": 1, "projects": [
            {"id": "api", "host": "web", "path": path, "name": "API", "origin": {"kind": "manual"}, "order": 0},
            {"id": "reports", "host": "windows", "path": "C:\\work\\reports", "name": "Reports", "origin": {"kind": "manual"}, "order": 0}
        ]})
        .to_string(),
    )
    .unwrap();
    let app = projects_with(&dir.0, None);
    let projects = tauri::Manager::state::<crate::projects::ProjectsState>(&app);
    let login = |host: &str| {
        tauminus_app::Login::new(
            HostId::parse(host).unwrap(),
            SshTarget::new(
                Endpoint::new(
                    UserName::parse("ops").unwrap(),
                    HostName::parse("host.test").unwrap(),
                    22,
                )
                .unwrap(),
                vec![],
                Route::Direct,
                AuthOptions::default(),
            )
            .unwrap(),
            None,
            Arc::default(),
        )
    };
    let web = login("web");
    let in_project = |saved, id| crate::ssh::login_in_project(&projects, saved, id);
    assert_eq!(
        in_project(&web, "api")
            .unwrap()
            .target
            .session
            .folder
            .unwrap()
            .as_str(),
        path
    );
    assert!(web.target.session.folder.is_none());
    let windows = login("windows");
    assert!(
        in_project(&windows, "reports")
            .unwrap()
            .target
            .session
            .folder
            .is_none()
    );
    assert!(matches!(
        in_project(&windows, "api").unwrap_err().code,
        crate::ipc::ErrorCode::InvalidArgument
    ));
    assert!(matches!(
        in_project(&web, "missing").unwrap_err().code,
        crate::ipc::ErrorCode::NotFound
    ));
}

#[test]
fn home_opens_a_shell_when_the_projects_cannot_be_read() {
    let dir = std::env::temp_dir().join(format!("tauminus-ipc-noprojects-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("config")).unwrap();
    std::fs::write(dir.join("config/projects.json"), "{ not json").unwrap();
    let _cleanup = Scratch(dir.clone());
    let app = projects_with(&dir, Some(dir.join("home")));
    assert!(matches!(
        &*tauri::Manager::state::<crate::projects::ProjectsState>(&app),
        crate::projects::ProjectsState::Unavailable(_)
    ));
    assert_eq!(
        shell_for(&app, "home").unwrap(),
        tauminus_domain::LocalShell::default()
    );
    // Any other project needs the store.
    let error = shell_for(&app, "api").unwrap_err();
    assert_eq!(error.code, crate::ipc::ErrorCode::StoreFailed);
    assert_eq!(
        std::fs::read_to_string(dir.join("config/projects.json")).unwrap(),
        "{ not json"
    );
}

#[test]
fn home_opens_a_shell_when_no_home_folder_is_known() {
    let dir = std::env::temp_dir().join(format!("tauminus-ipc-nohome-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let _cleanup = Scratch(dir.clone());
    let app = projects_with(&dir, None);
    assert!(matches!(
        &*tauri::Manager::state::<crate::projects::ProjectsState>(&app),
        crate::projects::ProjectsState::Ready(_)
    ));
    assert_eq!(
        shell_for(&app, "home").unwrap(),
        tauminus_domain::LocalShell::default()
    );
    let error = shell_for(&app, "api").unwrap_err();
    assert_eq!(error.code, crate::ipc::ErrorCode::NotFound);
}

#[test]
fn home_opens_its_shell_in_the_home_folder() {
    let (app, dir) = app("homeshell");
    let shell = shell_for(&app, "home").unwrap();
    assert_eq!(shell.cwd, Some(dir.0.join("home")));
}

#[test]
fn a_local_project_opens_its_shell_in_its_folder() {
    let (app, dir) = app("projectshell");
    let work = dir.0.join("home/work");
    std::fs::create_dir_all(&work).unwrap();
    let added = call(
        &app,
        "project_add",
        json!({"input": {"host": null, "path": work.to_str().unwrap(), "name": "Work"}}),
    )
    .unwrap();
    let id = added["added"]["id"].as_str().unwrap();
    assert_ne!(id, "home");
    let shell = shell_for(&app, id).unwrap();
    assert_eq!(shell.cwd, Some(work));
}

/// A local project in a Git repository with `remote` as its origin.
fn project_with_remote(app: &App<tauri::test::MockRuntime>, dir: &Scratch, remote: &str) -> String {
    project_in_repo(app, dir, "repo", &[&["remote", "add", "origin", remote]])
}

/// A local project in a new Git repository `home/<name>`, after the `git`
/// commands in `setup` ran there.
fn project_in_repo(
    app: &App<tauri::test::MockRuntime>,
    dir: &Scratch,
    name: &str,
    setup: &[&[&str]],
) -> String {
    let work = dir.0.join("home").join(name);
    std::fs::create_dir_all(&work).unwrap();
    for args in std::iter::once(&["init", "-q"][..]).chain(setup.iter().copied()) {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(&work)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }
    let added = call(
        app,
        "project_add",
        json!({"input": {"host": null, "path": work.to_str().unwrap(), "name": name}}),
    )
    .unwrap();
    added["added"]["id"].as_str().unwrap().to_owned()
}

#[test]
fn the_forge_is_read_from_the_first_origin_url_as_fetch_uses_it() {
    let (app, dir) = app("forge-first-url");
    let gitlab = "https://gitlab.com/acme/api.git";
    let github = "https://github.com/octo/api.git";
    // Fetch uses the first `remote.origin.url`; `config --get` gives the last.
    for (name, first, second, expected) in [
        (
            "gitlab-first",
            gitlab,
            github,
            json!({"forge": "gitlab", "owner": null, "reachable": true}),
        ),
        (
            "github-first",
            github,
            gitlab,
            json!({"forge": "github", "owner": "octo", "reachable": true}),
        ),
    ] {
        let id = project_in_repo(
            &app,
            &dir,
            name,
            &[
                &["remote", "add", "origin", first],
                &["config", "--add", "remote.origin.url", second],
                // Push goes elsewhere; the forge follows fetch.
                &[
                    "config",
                    "remote.origin.pushurl",
                    "https://github.com/pusher/api.git",
                ],
            ],
        );
        let forge = call(&app, "project_forge", json!({"id": id})).unwrap();
        assert_eq!(forge, expected, "{name}");
    }
    // A rewritten URL is the one fetch contacts.
    let id = project_in_repo(
        &app,
        &dir,
        "rewritten",
        &[
            &[
                "remote",
                "add",
                "origin",
                "https://git.example.com/mirror/api.git",
            ],
            &[
                "config",
                "url.https://github.com/octo/.insteadOf",
                "https://git.example.com/mirror/",
            ],
        ],
    );
    let forge = call(&app, "project_forge", json!({"id": id})).unwrap();
    assert_eq!(
        forge,
        json!({"forge": "github", "owner": "octo", "reachable": true})
    );
}

#[test]
fn a_project_names_its_forge_and_the_remote_stays_in_the_backend() {
    let (app, dir) = app("forge");
    let id = project_with_remote(&app, &dir, "https://token@gitlab.com/acme/api.git");
    let forge = call(&app, "project_forge", json!({"id": id})).unwrap();
    assert_eq!(
        forge,
        json!({"forge": "gitlab", "owner": null, "reachable": true})
    );
    let home = call(&app, "project_forge", json!({"id": "home"})).unwrap();
    assert_eq!(
        home,
        json!({"forge": null, "owner": null, "reachable": true})
    );
}

#[test]
fn a_github_project_names_its_owner_and_nothing_of_the_remote() {
    let (app, dir) = app("forge-github");
    let id = project_with_remote(
        &app,
        &dir,
        "https://x:secret@github.com/KKloudTarus/tauminus.git",
    );
    let forge = call(&app, "project_forge", json!({"id": id})).unwrap();
    assert_eq!(
        forge,
        json!({"forge": "github", "owner": "kkloudtarus", "reachable": true})
    );
}

#[test]
fn an_avatar_is_asked_for_a_github_login_only() {
    let (app, _dir) = app("avatar-owner");
    for bad in ["", "-x", "a/b", "../etc", "x".repeat(40).as_str()] {
        let error = call(&app, "forge_avatar", json!({"owner": bad})).unwrap_err();
        assert_eq!(error["code"], "invalid_argument", "{bad}");
    }
}

#[test]
fn an_owner_no_project_named_is_refused_without_a_fetch() {
    let (app, dir) = app("avatar-unnamed");
    // The setting is on; the webview names an owner of its own choosing.
    let avatar = call(&app, "forge_avatar", json!({"owner": "someone-else"})).unwrap();
    assert_eq!(avatar, json!(null));
    assert!(!dir.0.join("cache/avatars").exists());
}

#[test]
fn unreadable_settings_turn_avatars_off() {
    let dir = std::env::temp_dir().join(format!(
        "tauminus-ipc-avatars-unreadable-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("config")).unwrap();
    std::fs::create_dir_all(dir.join("home/.ssh")).unwrap();
    std::fs::write(dir.join("home/.ssh/config"), "# empty\n").unwrap();
    std::fs::write(dir.join("config/settings.json"), "{ not json").unwrap();
    let scratch = Scratch(dir.clone());
    let app = mock_builder()
        .invoke_handler(specta_builder().invoke_handler())
        .build(mock_context(noop_assets()))
        .unwrap();
    install(
        &app,
        Paths {
            config_dir: dir.join("config"),
            local_data_dir: dir.join("local"),
            cache_dir: dir.join("cache"),
            home: Some(dir.join("home")),
            downloads: None,
        },
    );
    assert!(call(&app, "settings_list", json!({})).is_err());
    let id = project_with_remote(&app, &scratch, "git@github.com:KKloudTarus/tauminus.git");
    let forge = call(&app, "project_forge", json!({"id": id})).unwrap();
    assert_eq!(forge["owner"], "kkloudtarus");
    let avatar = call(&app, "forge_avatar", json!({"owner": "kkloudtarus"})).unwrap();
    assert_eq!(avatar, json!(null));
    assert!(!dir.join("cache/avatars").exists());
}

#[test]
fn with_the_setting_off_no_avatar_is_fetched() {
    let (app, dir) = app("avatars-off");
    // The owner is one a project's remote named, so only the setting stops it.
    let id = project_with_remote(&app, &dir, "git@github.com:KKloudTarus/tauminus.git");
    call(&app, "project_forge", json!({"id": id})).unwrap();
    call(
        &app,
        "settings_set",
        json!({"id": "appearance.avatars", "value": {"bool": false}}),
    )
    .unwrap();
    let avatar = call(&app, "forge_avatar", json!({"owner": "kkloudtarus"})).unwrap();
    assert_eq!(avatar, json!(null));
    // No fetch ran: a fetch, failed or not, writes its cache entry.
    assert!(!dir.0.join("cache/avatars").exists());
}

#[test]
fn project_move_keeps_the_order_after_reopening_the_file() {
    use tauminus_app::ports::ProjectStore;

    let (app, dir) = app("project-order");
    let first = dir.0.join("home/alpha");
    let second = dir.0.join("home/beta");
    std::fs::create_dir_all(&first).unwrap();
    std::fs::create_dir_all(&second).unwrap();
    let alpha = call(
        &app,
        "project_add",
        json!({"input": {"host": null, "path": first.to_str().unwrap(), "name": "Alpha"}}),
    )
    .unwrap();
    let beta = call(
        &app,
        "project_add",
        json!({"input": {"host": null, "path": second.to_str().unwrap(), "name": "Beta"}}),
    )
    .unwrap();
    let alpha_id = alpha["added"]["id"].as_str().unwrap();
    let beta_id = beta["added"]["id"].as_str().unwrap();

    let moved = call(&app, "project_move", json!({"id": beta_id, "position": 0})).unwrap();
    let names: Vec<_> = moved
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["Home", "Beta", "Alpha"]);

    // Home cannot be moved.
    assert_eq!(
        call(&app, "project_move", json!({"id": "home", "position": 0})).unwrap_err()["code"],
        "not_allowed"
    );

    let store = tauminus_store::JsonProjectStore::new(dir.0.join("config/projects.json"));
    let reopened = tauri::async_runtime::block_on(store.load()).unwrap();
    let reopened_ids: Vec<_> = reopened.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(reopened_ids, [beta_id, alpha_id]);
}

#[test]
fn project_move_syncs_the_saved_host_order_to_the_second_devices_disk() {
    use tauminus_app::ports::{HostStore, ProjectStore};
    use tauminus_domain::{Host, HostId, HostName, Inventory, Label};
    use tauminus_store::{JsonHostStore, JsonProjectStore};

    let (a, dir_a) = app_with_config("project-sync-a", |config| {
        std::fs::create_dir_all(config).unwrap();
        let mut hosts = Inventory::default();
        hosts
            .put_host(Host::new(
                HostId::parse("saved").unwrap(),
                Label::parse("Saved host").unwrap(),
                HostName::parse("db.internal").unwrap(),
            ))
            .unwrap();
        let store = JsonHostStore::new(config.join("hosts.json"));
        tauri::async_runtime::block_on(async {
            let (_, version) = store.load().await.unwrap();
            store.save(&hosts, version).await.unwrap();
        });
        let projects: Vec<_> = ["alpha", "beta", "gamma"]
            .into_iter()
            .zip(0..)
            .map(|(id, order)| {
                json!({"id": id, "name": id, "path": format!("/work/{id}"), "host": "saved",
                    "origin": {"kind": "manual"}, "order": order})
            })
            .collect();
        std::fs::write(
            config.join("projects.json"),
            serde_json::to_vec(&json!({"version": 1, "projects": projects})).unwrap(),
        )
        .unwrap();
    });
    let (b, dir_b) = app("project-sync-b");
    for (app, dir, name) in [(&a, &dir_a, "A only"), (&b, &dir_b, "B only")] {
        let path = dir.0.join("home/device-only");
        std::fs::create_dir_all(&path).unwrap();
        call(
            app,
            "project_add",
            json!({"input": {"host": null, "path": path.to_str().unwrap(), "name": name}}),
        )
        .unwrap();
        call(app, "vault_create", json!({"password": "vault password 1"})).unwrap();
    }
    let shared = dir_a.0.join("shared");
    std::fs::create_dir_all(&shared).unwrap();
    let target = json!({"kind": "folder", "address": shared.to_str().unwrap()});
    call(
        &a,
        "sync_create",
        json!({"target": target, "passphrase": PASSPHRASE}),
    )
    .unwrap();
    sync_now(&a);
    call(
        &b,
        "sync_join",
        json!({"target": target, "passphrase": PASSPHRASE}),
    )
    .unwrap();
    sync_now(&b);

    let read_b = || {
        let store = JsonProjectStore::new(dir_b.0.join("config/projects.json"));
        tauri::async_runtime::block_on(store.load()).unwrap()
    };
    let initial = read_b();
    assert!(
        initial
            .synced()
            .map(|p| p.id.as_str())
            .eq(["alpha", "beta", "gamma"])
    );
    assert!(initial.local().map(|p| p.name.as_str()).eq(["B only"]));
    call(&a, "project_move", json!({"id": "gamma", "position": 0})).unwrap();
    sync_now(&a);
    sync_now(&b);
    let reordered = read_b();
    assert!(
        reordered
            .synced()
            .map(|p| p.id.as_str())
            .eq(["gamma", "alpha", "beta"])
    );
    assert!(reordered.local().eq(initial.local()));
}

fn synced_project_pair(
    prefix: &str,
) -> (
    App<tauri::test::MockRuntime>,
    Scratch,
    App<tauri::test::MockRuntime>,
    Scratch,
) {
    use tauminus_app::ports::HostStore;
    use tauminus_domain::{Host, HostId, HostName, Inventory, Label};
    use tauminus_store::JsonHostStore;

    let (a, dir_a) = app_with_config(&format!("{prefix}-a"), |config| {
        std::fs::create_dir_all(config).unwrap();
        let mut hosts = Inventory::default();
        hosts
            .put_host(Host::new(
                HostId::parse("saved").unwrap(),
                Label::parse("Saved host").unwrap(),
                HostName::parse("prod.internal").unwrap(),
            ))
            .unwrap();
        let store = JsonHostStore::new(config.join("hosts.json"));
        tauri::async_runtime::block_on(async {
            let (_, version) = store.load().await.unwrap();
            store.save(&hosts, version).await.unwrap();
        });
        let projects: Vec<_> = [("pa", "A"), ("pb", "B"), ("pc", "C"), ("pd", "D")]
            .into_iter()
            .zip(0..)
            .map(|((id, name), order)| {
                json!({"id": id, "name": name, "path": format!("/srv/{id}"), "host": "saved",
                    "origin": {"kind": "manual"}, "order": order})
            })
            .collect();
        std::fs::write(
            config.join("projects.json"),
            serde_json::to_vec(&json!({"version": 1, "projects": projects})).unwrap(),
        )
        .unwrap();
    });
    let (b, dir_b) = app(&format!("{prefix}-b"));
    for app in [&a, &b] {
        call(app, "vault_create", json!({"password": "vault password 1"})).unwrap();
    }
    let shared = dir_a.0.join("sync-target");
    std::fs::create_dir_all(&shared).unwrap();
    let target = json!({"kind": "folder", "address": shared.to_str().unwrap()});
    call(
        &a,
        "sync_create",
        json!({"target": target, "passphrase": PASSPHRASE}),
    )
    .unwrap();
    sync_now(&a);
    call(
        &b,
        "sync_join",
        json!({"target": target, "passphrase": PASSPHRASE}),
    )
    .unwrap();
    sync_now(&b);
    (a, dir_a, b, dir_b)
}

#[test]
fn project_move_relative_resolves_anchor_after_a_concurrent_sync() {
    use tauminus_app::ports::ProjectStore;
    use tauminus_store::JsonProjectStore;

    let (a, dir_a, b, _dir_b) = synced_project_pair("project-anchor");
    let names = |result: &Value| -> Vec<String> {
        result["projects"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|p| p["host"].as_str() == Some("saved"))
            .map(|p| p["name"].as_str().unwrap().to_owned())
            .collect()
    };

    // Peer B moves D to the front (D, A, B, C) and syncs to A before A's sidebar refreshes.
    call(
        &b,
        "project_move_relative",
        json!({"id": "pd", "target": {"kind": "before", "id": "pa"}}),
    )
    .unwrap();
    sync_now(&b);
    sync_now(&a);

    // User on A had stale sidebar [A, B, C, D] and dragged A after C.
    // Resolving the anchor under A's project lock places A after C -> [D, B, C, A], not [D, B, A, C].
    let moved = call(
        &a,
        "project_move_relative",
        json!({"id": "pa", "target": {"kind": "after", "id": "pc"}}),
    )
    .unwrap();
    assert_eq!(moved["moved"], json!(true));
    assert_eq!(names(&moved), ["D", "B", "C", "A"]);

    // Peer B moves D after C (so order becomes [B, C, D, A]) and syncs to A.
    call(
        &b,
        "project_move_relative",
        json!({"id": "pd", "target": {"kind": "after", "id": "pc"}}),
    )
    .unwrap();
    call(
        &b,
        "project_move_relative",
        json!({"id": "pa", "target": {"kind": "after", "id": "pd"}}),
    )
    .unwrap();
    sync_now(&b);
    sync_now(&a);

    // Pressing Alt+Up on B sends {kind: "stepUp"} rather than a stale neighbor anchor.
    // Because B is already first after sync, the backend reports moved: false and keeps [B, C, D, A].
    let stepped = call(
        &a,
        "project_move_relative",
        json!({"id": "pb", "target": {"kind": "stepUp"}}),
    )
    .unwrap();
    assert_eq!(stepped["moved"], json!(false));
    assert_eq!(names(&stepped), ["B", "C", "D", "A"]);

    // Peer B deletes C and syncs to A; dragging A after deleted C skips the move with moved: false.
    call(&b, "project_remove", json!({"id": "pc"})).unwrap();
    sync_now(&b);
    sync_now(&a);
    let skipped = call(
        &a,
        "project_move_relative",
        json!({"id": "pa", "target": {"kind": "after", "id": "pc"}}),
    )
    .unwrap();
    assert_eq!(skipped["moved"], json!(false));
    assert_eq!(names(&skipped), ["B", "D", "A"]);

    let reopened = tauri::async_runtime::block_on(
        JsonProjectStore::new(dir_a.0.join("config/projects.json")).load(),
    )
    .unwrap();
    let saved_names: Vec<_> = reopened.synced().map(|p| p.name.as_str()).collect();
    assert_eq!(saved_names, ["B", "D", "A"]);
}

#[test]
fn project_order_syncs_to_disk_after_a_host_policy_revision_advances() {
    use tauminus_app::ports::{HostStore, ProjectStore};
    use tauminus_domain::{HostId, PolicyRevision};
    use tauminus_store::{JsonHostStore, JsonProjectStore};

    let (a, _dir_a, b, dir_b) = synced_project_pair("project-policy-rev");

    // Advance the saved host's local guard policy revision on receiving device B.
    call(
        &b,
        "host_save",
        json!({
            "host": {
                "id": "saved",
                "label": "Saved host",
                "address": "prod.internal",
                "tags": ["prod"]
            }
        }),
    )
    .unwrap();
    let (hosts_b, _) = tauri::async_runtime::block_on(
        JsonHostStore::new(dir_b.0.join("config/hosts.json")).load(),
    )
    .unwrap();
    assert!(
        hosts_b
            .policy_revision(&HostId::parse("saved").unwrap())
            .unwrap()
            > PolicyRevision::FIRST
    );

    // Reorder projects on device A, sync A, then sync B: B must save and adopt the new project
    // order rather than retrying to Busy because of its device-local host policy revision.
    call(
        &a,
        "project_move_relative",
        json!({"id": "pd", "target": {"kind": "before", "id": "pa"}}),
    )
    .unwrap();
    sync_now(&a);
    sync_now(&b);

    let reopened = tauri::async_runtime::block_on(
        JsonProjectStore::new(dir_b.0.join("config/projects.json")).load(),
    )
    .unwrap();
    let saved_names: Vec<_> = reopened.synced().map(|p| p.name.as_str()).collect();
    assert_eq!(saved_names, ["D", "A", "B", "C"]);
}

#[test]
fn the_sidebar_loads_back_from_state_db_clamped() {
    let (app, _dir) = app("sidebar-layout");
    // Nothing saved yet.
    assert_eq!(
        call(&app, "layout_sidebar", json!({})).unwrap(),
        Value::Null
    );
    call(
        &app,
        "layout_save_sidebar",
        json!({"sidebar": {"form": "rail", "width": 300}}),
    )
    .unwrap();
    // The tree's branches are saved beside it and keep it.
    call(
        &app,
        "layout_save_open_branches",
        json!({"branches": {"hostsOpen": true, "projectsOpen": false, "flipped": []}}),
    )
    .unwrap();
    assert_eq!(
        call(&app, "layout_sidebar", json!({})).unwrap(),
        json!({"form": "rail", "width": 300})
    );
    // A width out of range is clamped, never refused.
    call(
        &app,
        "layout_save_sidebar",
        json!({"sidebar": {"form": "tree", "width": 5000}}),
    )
    .unwrap();
    assert_eq!(
        call(&app, "layout_sidebar", json!({})).unwrap(),
        json!({"form": "tree", "width": 420})
    );
    // A form that does not exist is refused, and the saved one stays.
    assert!(
        call(
            &app,
            "layout_save_sidebar",
            json!({"sidebar": {"form": "hidden", "width": 200}}),
        )
        .is_err()
    );
    assert_eq!(
        call(&app, "layout_sidebar", json!({})).unwrap(),
        json!({"form": "tree", "width": 420})
    );
}

#[test]
fn the_open_tree_branches_load_back_from_state_db() {
    let (app, _dir) = app("tree-layout");
    // Nothing saved: hosts open, tab lists closed.
    assert_eq!(
        call(&app, "layout_open_branches", json!({})).unwrap(),
        json!({"hostsOpen": true, "projectsOpen": false, "flipped": []})
    );
    let saved = json!({
        "hostsOpen": false,
        "projectsOpen": false,
        "flipped": [{"kind": "host", "id": null}, {"kind": "project", "id": "api"}],
    });
    call(
        &app,
        "layout_save_open_branches",
        json!({"branches": saved}),
    )
    .unwrap();
    let refused = call(
        &app,
        "layout_save_open_branches",
        json!({"branches": {"hostsOpen": true, "projectsOpen": false, "flipped": [
            {"kind": "project", "id": "api"}, {"kind": "project", "id": "api"}
        ]}}),
    )
    .unwrap_err();
    assert_eq!(refused["code"], "invalid_argument", "{refused}");
    assert_eq!(
        call(&app, "layout_open_branches", json!({})).unwrap(),
        saved
    );
}

/// A tree row asks a host's forge only over a live connection. Finding it
/// must not read the vault, which would keep the vault from locking.
#[test]
fn a_project_finds_a_live_connection_without_the_vault() {
    use tauminus_app::{BookLogins, LoginSource};
    let (app, _dir) = app("gated-live-key");
    call(
        &app,
        "vault_create",
        json!({"password": "vault password 1"}),
    )
    .unwrap();
    let identity = call(
        &app,
        "identity_save",
        json!({"identity": {"name": "deploy", "user": "ops", "password": "pw"}}),
    )
    .unwrap();
    call(
        &app,
        "host_save",
        json!({"host": {"label": "db", "address": "db.internal", "settings": {"identity": identity}}}),
    )
    .unwrap();
    call(&app, "vault_lock", json!({})).unwrap();
    let hosts = tauri::Manager::state::<crate::hosts::Hosts>(&app);
    let book = match &*hosts {
        crate::hosts::Hosts::Ready(book) => Arc::clone(book),
        crate::hosts::Hosts::Unavailable(why) => panic!("{why}"),
    };
    let listed = call(&app, "hosts_list", json!({})).unwrap();
    let host = tauminus_domain::HostId::parse(listed["hosts"][0]["id"].as_str().unwrap()).unwrap();
    let gated = crate::projects::GatedLogins {
        logins: BookLogins {
            book,
            vault: Arc::clone(&tauri::Manager::state::<Arc<tauminus_app::vault::Vault>>(
                &app,
            )),
            local_user: Some(tauminus_domain::UserName::parse("me").unwrap()),
        },
        gate: tauri::Manager::state::<crate::sync::Gate>(&app)
            .inner()
            .clone(),
    };
    tauri::async_runtime::block_on(async {
        // The login needs the identity's secrets; the key does not.
        assert!(gated.login(&host).await.is_err());
        let key = gated.live_key(&host).await.unwrap();
        assert_eq!(
            key.identity.unwrap().to_string(),
            identity.as_str().unwrap()
        );
    });
}

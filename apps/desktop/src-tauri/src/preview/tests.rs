// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The isolation tests of ADR 0046 that run without a display: the
//! capability scan, the denial of every command to the preview's webview
//! under the real access rules, and the view's configuration. A page in a
//! real engine (cookies, redirects, popups) is the part these cannot show.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tauminus_app::{Bounds, PreviewEvent, PreviewHost};
use tauri::ipc::{CallbackFn, InvokeBody};
use tauri::test::{INVOKE_KEY, get_ipc_response, mock_builder};
use tauri::webview::InvokeRequest;
use tauri::{App, Manager, WebviewWindowBuilder};

use super::*;
use crate::{Paths, install, specta_builder};

include!("../command_names.rs");

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Capabilities in one parsed file: a single object, a list, or an object
/// with a `capabilities` list, as tauri-build accepts them.
fn flatten(value: Value) -> Vec<Value> {
    match value {
        Value::Array(list) => list.into_iter().flat_map(flatten).collect(),
        Value::Object(mut map) if map.contains_key("capabilities") => {
            flatten(map.remove("capabilities").unwrap_or_default())
        }
        Value::Object(map) => vec![Value::Object(map)],
        _ => Vec::new(),
    }
}

/// Every capability under `dir`, subdirectories included. A file that is
/// not JSON cannot be read here and fails the scan, so none hides.
fn capabilities_in(dir: &Path, out: &mut Vec<(String, Value)>) {
    let mut paths: Vec<_> = std::fs::read_dir(dir)
        .expect("capabilities directory")
        .map(|entry| entry.unwrap().path())
        .collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            capabilities_in(&path, out);
            continue;
        }
        let name = path.display().to_string();
        match path.extension().and_then(|e| e.to_str()) {
            Some("json") => {
                let text = std::fs::read_to_string(&path).unwrap();
                let value = serde_json::from_str(&text)
                    .unwrap_or_else(|e| panic!("{name} is not valid capability JSON: {e}"));
                out.extend(flatten(value).into_iter().map(|c| (name.clone(), c)));
            }
            Some("json5" | "toml") => {
                panic!("{name}: this scan reads JSON only, so it cannot vouch for it")
            }
            _ => {}
        }
    }
}

/// Inline capabilities of `tauri.conf.json` (`app.security.capabilities`).
fn inline_capabilities(config: &Value, out: &mut Vec<(String, Value)>) {
    if let Some(list) = config["app"]["security"]["capabilities"].as_array() {
        // Strings only name a file capability.
        for (i, entry) in list.iter().enumerate().filter(|(_, e)| e.is_object()) {
            out.extend(
                flatten(entry.clone())
                    .into_iter()
                    .map(|c| (format!("tauri.conf.json capability {i}"), c)),
            );
        }
    }
}

/// The capabilities as the runtime reads them.
fn capabilities() -> Vec<(String, Value)> {
    let mut out = Vec::new();
    capabilities_in(&manifest_dir().join("capabilities"), &mut out);
    let config = std::fs::read_to_string(manifest_dir().join("tauri.conf.json")).unwrap();
    inline_capabilities(&serde_json::from_str(&config).unwrap(), &mut out);
    out
}

fn patterns(capability: &Value, key: &str) -> Vec<glob::Pattern> {
    capability[key]
        .as_array()
        .map(|list| {
            list.iter()
                .map(|p| glob::Pattern::new(p.as_str().expect("a pattern")).expect("a glob"))
                .collect()
        })
        .unwrap_or_default()
}

/// The runtime's rule (`RuntimeAuthority::resolve_access`): a capability
/// matches a webview when one of its `webviews` patterns matches the
/// webview's label or one of its `windows` patterns matches the label of the
/// window that holds it.
fn matches(capability: &Value, window: &str, webview: &str) -> bool {
    patterns(capability, "webviews")
        .iter()
        .any(|p| p.matches(webview))
        || patterns(capability, "windows")
            .iter()
            .any(|p| p.matches(window))
}

#[test]
fn no_capability_matches_a_preview_webview_by_either_label() {
    let files = capabilities();
    assert_ne!(files.len(), 0);
    for (name, capability) in &files {
        assert!(
            capability.get("remote").is_none(),
            "{name} names remote URLs, which a preview page could use"
        );
        for n in 1..=8 {
            let webview = format!("preview-{n}");
            assert!(
                !matches(capability, "main", &webview),
                "{name} matches (window main, webview {webview})"
            );
        }
        assert!(
            patterns(capability, "windows")
                .iter()
                .all(|p| !p.matches("main")),
            "{name} is scoped to the main window, which its child webviews inherit"
        );
    }
    // The control: a scan that matched nothing would pass anyway.
    let main = &files
        .iter()
        .find(|(name, _)| name.ends_with("main.json"))
        .unwrap()
        .1;
    assert!(
        matches(main, "main", "main"),
        "main.json no longer matches the main webview"
    );
    assert!(!matches(main, "other", "other"));
}

fn app_with_real_access(name: &str) -> (App<tauri::test::MockRuntime>, PathBuf) {
    let dir = std::env::temp_dir().join(format!("tauminus-preview-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("home/.ssh")).unwrap();
    std::fs::write(dir.join("home/.ssh/config"), "# empty\n").unwrap();
    // The context the app ships with: its capabilities, not an empty set.
    // `test = true` leaves out the Info.plist that `run` already embeds on
    // macOS; embedding it twice in one binary does not compile there.
    let app = mock_builder()
        .invoke_handler(specta_builder().invoke_handler())
        .build(tauri::generate_context!(test = true))
        .unwrap();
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
    (app, dir)
}

/// The main window, which the mock runtime does not create from the
/// configuration, and its webview.
fn main_window(
    app: &App<tauri::test::MockRuntime>,
) -> (
    tauri::Window<tauri::test::MockRuntime>,
    tauri::Webview<tauri::test::MockRuntime>,
) {
    let built = WebviewWindowBuilder::new(app, "main", WebviewUrl::default())
        .build()
        .unwrap();
    (built.as_ref().window(), built.as_ref().clone())
}

/// A webview as `get_ipc_response` takes it.
struct Wrapped(tauri::Webview<tauri::test::MockRuntime>);

impl AsRef<tauri::Webview<tauri::test::MockRuntime>> for Wrapped {
    fn as_ref(&self) -> &tauri::Webview<tauri::test::MockRuntime> {
        &self.0
    }
}

fn invoke(
    webview: &tauri::Webview<tauri::test::MockRuntime>,
    cmd: &str,
    args: Value,
    url: &str,
) -> Result<Value, Value> {
    get_ipc_response(
        &Wrapped(webview.clone()),
        InvokeRequest {
            cmd: cmd.into(),
            callback: CallbackFn(0),
            error: CallbackFn(1),
            url: url.parse().unwrap(),
            body: InvokeBody::Json(args),
            headers: tauri::http::HeaderMap::default(),
            invoke_key: INVOKE_KEY.to_string(),
        },
    )
    .map(|body| body.deserialize::<Value>().unwrap())
}

fn local_origin() -> &'static str {
    if cfg!(windows) {
        "http://tauri.localhost"
    } else {
        "tauri://localhost"
    }
}

#[test]
fn a_preview_webview_can_call_no_command_and_no_plugin_while_the_main_webview_can() {
    let (app, dir) = app_with_real_access("acl");
    let (window, main) = main_window(&app);

    // The view as the host builds it, through the same code path.
    let host = TauriPreviewHost::new(app.handle().clone(), dir.join("local/preview"));
    let events: tauminus_app::PreviewEvents = Arc::new(|_| {});
    host.create(
        "preview-1",
        41_000,
        Bounds {
            x: 10.0,
            y: 10.0,
            width: 200.0,
            height: 100.0,
        },
        events,
    )
    .expect("the child webview is created");
    let preview = app.get_webview("preview-1").expect("the preview webview");
    assert_eq!(preview.window().label(), window.label());

    // The positive control: the same call from the main webview works.
    assert!(invoke(&main, "hosts_list", json!({}), local_origin()).is_ok());
    assert_eq!(
        invoke(&main, "preview_close", json!({"id": "9"}), local_origin()),
        Ok(json!(false)),
        "the preview commands are reachable from the main webview"
    );

    // A webview label is not an id: the label stays private.
    let by_label = invoke(
        &main,
        "preview_close",
        json!({"id": "preview-1"}),
        local_origin(),
    )
    .unwrap_err();
    assert_eq!(by_label["code"], "invalid_argument");

    let mut names: Vec<&str> = COMMANDS.to_vec();
    names.extend([
        "plugin:event|listen",
        "plugin:event|emit",
        "plugin:event|unlisten",
        "plugin:webview|webview_close",
        "plugin:webview|create_webview",
        "plugin:window|close",
        "plugin:window|destroy",
        "plugin:path|resolve_directory",
        "plugin:app|version",
        "plugin:resources|close",
        "plugin:dialog|open",
        "plugin:notification|notify",
        "plugin:updater|check",
    ]);
    // From a local origin, so only the label rule can deny it, and from the
    // preview's own origin.
    for origin in [local_origin(), "http://127.0.0.1:41000"] {
        for name in &names {
            let denied = invoke(&preview, name, json!({}), origin)
                .expect_err(&format!("{name} ran in the preview from {origin}"));
            let text = denied.to_string();
            assert!(
                text.contains("not allowed") || text.contains("Not allowed"),
                "{name} from {origin} failed for another reason: {text}"
            );
        }
    }
    // A channel call and a raw IPC message change nothing: no command ran,
    // so nothing was opened.
    assert_eq!(
        app.state::<Arc<Previews>>().list().len(),
        0,
        "a call from the preview opened a preview"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn the_global_tauri_object_is_off_and_no_script_of_ours_runs_in_the_page() {
    let config: Value = serde_json::from_str(
        &std::fs::read_to_string(manifest_dir().join("tauri.conf.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(config["app"]["withGlobalTauri"], json!(false));
    // The view is built from `view_config` and the handlers above, with no
    // initialisation script and no URL from the frontend.
    let source = include_str!("../preview.rs");
    assert!(!source.contains("initialization_script"));
    assert!(
        !source.contains(".emit("),
        "an app-wide event reaches every webview"
    );
}

#[test]
fn no_code_in_the_app_emits_an_app_wide_event() {
    fn scan(dir: &Path, hits: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                scan(&path, hits);
            } else if path.extension().is_some_and(|e| e == "rs")
                && !path.ends_with("tests.rs")
                && !path.ends_with("ipc_tests.rs")
            {
                let text = std::fs::read_to_string(&path).unwrap();
                for token in [".emit(", ".emit_to(", ".emit_filter(", ".emit_str("] {
                    if text.contains(token) {
                        hits.push(format!("{} uses {token}", path.display()));
                    }
                }
            }
        }
    }
    let mut hits = Vec::new();
    scan(&manifest_dir().join("src"), &mut hits);
    assert_eq!(hits, Vec::<String>::new());
}

#[test]
fn the_view_is_incognito_with_a_private_directory_of_its_own_and_no_devtools() {
    let root = std::env::temp_dir().join("tauminus-preview-config");
    let one = view_config("preview-1", &root, &unique_name());
    let two = view_config("preview-1", &root, &unique_name());
    for config in [&one, &two] {
        assert!(config.incognito);
        assert!(!config.devtools, "devtools stay off in debug builds too");
        assert!(!config.drag_drop_handler, "a drop reaches no transfer code");
        assert!(config.data_directory.starts_with(&root));
    }
    assert_ne!(one.data_directory, two.data_directory, "one jar per open");
    assert_ne!(
        view_config("preview-1", &root, "x").data_directory,
        view_config("preview-2", &root, "x").data_directory
    );
}

#[cfg(unix)]
#[test]
fn a_data_directory_is_private_and_a_restart_removes_all_of_them() {
    use std::os::unix::fs::PermissionsExt;
    let root = std::env::temp_dir().join(format!("tauminus-preview-dirs-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let dir = root.join("preview-1-a");
    create_private_dir(&root).unwrap();
    create_private_dir(&dir).unwrap();
    assert_eq!(
        std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    create_private_dir(&root.join("preview-2-b")).unwrap();
    assert_eq!(
        std::fs::metadata(&root).unwrap().permissions().mode() & 0o777,
        0o700,
        "the root is private too"
    );
    clear_previews(&root);
    assert!(!root.exists());
    // Nothing to remove is not an error.
    clear_previews(&root);
}

#[test]
fn a_view_is_clamped_to_the_window() {
    let window = (1000.0, 700.0);
    let at = |x, y, width, height| {
        clamp(
            Bounds {
                x,
                y,
                width,
                height,
            },
            window.0,
            window.1,
        )
    };
    assert_eq!(
        at(10.0, 20.0, 300.0, 200.0),
        Bounds {
            x: 10.0,
            y: 20.0,
            width: 300.0,
            height: 200.0
        }
    );
    let spill = at(900.0, 600.0, 500.0, 500.0);
    assert_eq!(
        (spill.x, spill.y, spill.width, spill.height),
        (900.0, 600.0, 100.0, 100.0)
    );
    let negative = at(-50.0, -5.0, -3.0, 0.0);
    assert_eq!(
        (negative.x, negative.y, negative.width, negative.height),
        (0.0, 0.0, 1.0, 1.0)
    );
    let wild = at(f64::NAN, f64::INFINITY, f64::NAN, f64::NEG_INFINITY);
    assert!(wild.x == 0.0 && wild.y == 0.0 && wild.width >= 1.0 && wild.height >= 1.0);
    let outside = at(5000.0, 5000.0, 10.0, 10.0);
    assert!(outside.x <= 999.0 && outside.y <= 699.0 && outside.width >= 1.0);
}

#[test]
fn closing_the_host_view_frees_the_webview_and_its_data_directory() {
    let (app, dir) = app_with_real_access("close");
    main_window(&app);
    let root = dir.join("local/preview");
    let host = TauriPreviewHost::new(app.handle().clone(), root.clone());
    let seen: Arc<Mutex<Vec<PreviewEvent>>> = Arc::default();
    let sink = Arc::clone(&seen);
    host.create(
        "preview-2",
        41_001,
        Bounds {
            x: 0.0,
            y: 0.0,
            width: 100.0,
            height: 100.0,
        },
        Arc::new(move |event| sink.lock().unwrap().push(event)),
    )
    .unwrap();
    assert!(app.get_webview("preview-2").is_some());
    let dirs: BTreeSet<_> = std::fs::read_dir(&root)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(dirs.len(), 1);
    // A URL off the preview's origin is refused before the engine sees it.
    assert!(
        host.navigate("preview-2", "http://internal.example/")
            .is_err()
    );
    assert!(
        host.navigate("preview-2", "http://127.0.0.1:41000/")
            .is_err()
    );
    host.close("preview-2").unwrap();
    assert!(
        app.get_webview("preview-2").is_none(),
        "the webview is gone"
    );
    assert_eq!(
        std::fs::read_dir(&root).unwrap().count(),
        0,
        "its data is gone"
    );
    host.close("preview-2").unwrap();
    let _ = std::fs::remove_dir_all(dir);
}

/// What the scan reports for a capability in `value`'s shape, or `None`.
fn caught(files: &[(String, Value)]) -> bool {
    files.iter().any(|(_, c)| matches(c, "main", "preview-1"))
}

#[test]
fn a_capability_for_preview_webviews_is_caught_in_every_shape() {
    let bad = json!({"identifier": "x", "webviews": ["preview-*"], "permissions": []});
    let dir = std::env::temp_dir().join(format!("tauminus-capscan-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("nested/deeper")).unwrap();
    let write = |path: &str, value: &Value| {
        std::fs::write(dir.join(path), value.to_string()).unwrap();
    };
    write("single.json", &bad);
    write("nested/list.json", &json!([bad.clone()]));
    write(
        "nested/deeper/wrapped.json",
        &json!({"capabilities": [bad.clone()]}),
    );
    let mut found = Vec::new();
    capabilities_in(&dir, &mut found);
    assert_eq!(found.len(), 3);
    assert_eq!(
        found
            .iter()
            .filter(|(_, c)| matches(c, "main", "preview-1"))
            .count(),
        3
    );
    for (name, c) in &found {
        assert!(caught(&[(name.clone(), c.clone())]), "{name}");
    }
    // Inline in tauri.conf.json, among named files.
    let config = json!({"app": {"security": {"capabilities": ["main", bad.clone()]}}});
    let mut inline = Vec::new();
    inline_capabilities(&config, &mut inline);
    assert_eq!(inline.len(), 1);
    assert!(caught(&inline));
    // A window-scoped capability is caught as well.
    assert!(caught(
        &flatten(json!({"identifier": "w", "windows": ["main"]}))
            .into_iter()
            .map(|c| ("w".into(), c))
            .collect::<Vec<_>>()
    ));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
#[should_panic(expected = "cannot vouch")]
fn a_capability_file_the_scan_cannot_read_fails_it() {
    let dir = std::env::temp_dir().join(format!("tauminus-capscan5-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("hidden.json5"), "{}").unwrap();
    capabilities_in(&dir, &mut Vec::new());
}

#[test]
fn removing_a_data_directory_is_quiet_when_it_is_gone_and_removes_it_otherwise() {
    let root = std::env::temp_dir().join(format!("tauminus-preview-rm-{}", std::process::id()));
    std::fs::create_dir_all(root.join("a/b")).unwrap();
    std::fs::write(root.join("a/b/f"), "x").unwrap();
    remove_data_dir(&root.join("a"));
    assert!(!root.join("a").exists());
    remove_data_dir(&root.join("a"));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_rule_id_on_two_hosts_resolves_by_project_and_ambiguity_is_refused() {
    let host = |id: &str| HostId::parse(id).unwrap();
    let project = |id: &str| ProjectId::parse(id).unwrap();
    let (p1, p2) = (project("p1"), project("p2"));
    // The same rule id runs on two hosts, for two projects.
    let both = vec![(host("a"), Some(p2.clone())), (host("b"), Some(p1.clone()))];
    assert_eq!(pick_host(both.clone(), &p1).unwrap(), host("b"));
    assert_eq!(pick_host(both, &p2).unwrap(), host("a"));
    // Another project's rule is not found, whichever host answers first.
    let other = vec![(host("a"), Some(p2.clone())), (host("b"), None)];
    assert!(pick_host(other, &p1).is_err());
    assert!(pick_host(Vec::new(), &p1).is_err());
    // The same id for the same project on two hosts is ambiguous.
    let twice = vec![(host("a"), Some(p1.clone())), (host("b"), Some(p1.clone()))];
    let error = pick_host(twice, &p1).unwrap_err();
    assert!(
        error.message.contains("more than one host"),
        "{}",
        error.message
    );
}

#[test]
fn the_preview_is_refused_while_the_native_checks_are_not_done() {
    // False on every platform until someone runs the engine checks.
    let checked = std::hint::black_box(NATIVE_CHECKED);
    let gate = require_native_checks(checked);
    let availability = preview_available();
    assert_eq!(gate.is_ok(), checked);
    assert_eq!(availability.available, checked);
    if !checked {
        let error = gate.unwrap_err();
        assert_eq!(
            serde_json::to_value(error.code).unwrap(),
            json!("unsupported_platform")
        );
        assert!(error.message.contains("isolation checks"));
        assert!(availability.reason.is_some());
    }
    // A platform whose checks are done passes, and one whose are not is refused.
    assert!(require_native_checks(true).is_ok());
    assert!(require_native_checks(false).is_err());
}

#[test]
fn the_tab_hears_dns_for_a_local_name_and_unknown_cause_over_ssh() {
    let class = |failure| match PreviewEventSpec::from(PreviewEvent::Failed(failure)) {
        PreviewEventSpec::Failed { class, message } => (class, message),
        other @ PreviewEventSpec::Blocked { .. } => panic!("{other:?}"),
    };
    assert_eq!(
        class(PreviewFailure::from_connect("Name or service not known")).0,
        PreviewFailureClass::DnsError
    );
    let (kind, message) = class(PreviewFailure::RemoteUnknown);
    assert_eq!(kind, PreviewFailureClass::RemoteUnknown);
    assert_eq!(
        message,
        "The remote host did not answer; the cause is not known over SSH, so a DNS failure cannot be told from a stopped service."
    );
}

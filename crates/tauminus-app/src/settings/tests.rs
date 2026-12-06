// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use tauminus_domain::settings::{
    ApplyMode, DefaultValue, Definition, Kind, MAX_VALUE_BYTES, Registry, Scope, SettingsDoc,
    SettingsError, Value, ValueSource,
};

use std::time::Duration;

use super::*;
use crate::state::MemoryStateStore;

const DEFS: &[Definition] = &[
    Definition {
        id: "term.bell",
        group: "term",
        kind: Kind::Bool,
        default: DefaultValue::Bool(false),
        apply: ApplyMode::Now,
        host: true,
        device: false,
    },
    Definition {
        id: "term.font",
        group: "term",
        kind: Kind::Int { min: 8, max: 40 },
        default: DefaultValue::Int(13),
        apply: ApplyMode::NewSessions,
        host: true,
        device: false,
    },
    Definition {
        id: "files.depth",
        group: "files",
        kind: Kind::Int { min: 1, max: 8 },
        default: DefaultValue::Int(3),
        apply: ApplyMode::Apply,
        host: false,
        device: false,
    },
    Definition {
        id: "files.cache",
        group: "files",
        kind: Kind::Bool,
        default: DefaultValue::Bool(true),
        apply: ApplyMode::Restart,
        host: false,
        device: true,
    },
];
const READERS: &[&str] = &["term.bell", "term.font", "files.depth", "files.cache"];

struct Rig {
    book: SettingsBook,
    file: Arc<MemorySettingsStore>,
    state: Arc<MemoryStateStore>,
}

async fn rig_with(registry: Registry) -> Rig {
    let file = Arc::new(MemorySettingsStore::new());
    let state = Arc::new(MemoryStateStore::new());
    let book = SettingsBook::open(registry, file.clone(), state.clone())
        .await
        .unwrap();
    Rig { book, file, state }
}

async fn rig() -> Rig {
    rig_with(Registry::new(DEFS, READERS).unwrap()).await
}

fn host(id: &str) -> HostId {
    HostId::parse(id).unwrap()
}

fn host_scope(id: &str) -> Scope {
    Scope::Host(host(id))
}

fn value(r: &Rig, id: &str, h: Option<&str>) -> (Value, ValueSource) {
    let h = h.map(host);
    r.book.get(id, h.as_ref()).unwrap()
}

#[tokio::test]
async fn resolution_runs_host_then_app_then_default() {
    let r = rig().await;
    assert_eq!(
        value(&r, "term.font", Some("a")),
        (Value::Int(13), ValueSource::Default)
    );
    r.book
        .write(&Scope::App, "term.font", Value::Int(16))
        .await
        .unwrap();
    assert_eq!(
        value(&r, "term.font", Some("a")),
        (Value::Int(16), ValueSource::App)
    );
    r.book
        .write(&host_scope("a"), "term.font", Value::Int(20))
        .await
        .unwrap();
    assert_eq!(
        value(&r, "term.font", Some("a")),
        (Value::Int(20), ValueSource::Host)
    );
    assert_eq!(
        value(&r, "term.font", Some("b")),
        (Value::Int(16), ValueSource::App)
    );
    assert_eq!(
        value(&r, "term.font", None),
        (Value::Int(16), ValueSource::App)
    );
}

#[tokio::test]
async fn clearing_an_override_brings_the_app_value_back() {
    let r = rig().await;
    r.book
        .write(&Scope::App, "term.font", Value::Int(16))
        .await
        .unwrap();
    r.book
        .write(&host_scope("a"), "term.font", Value::Int(20))
        .await
        .unwrap();
    r.book
        .clear_override(&host("a"), "term.font")
        .await
        .unwrap();
    assert_eq!(
        value(&r, "term.font", Some("a")),
        (Value::Int(16), ValueSource::App)
    );
    assert!(
        r.file.contents().hosts.is_empty(),
        "an empty record is dropped"
    );
}

#[tokio::test]
async fn a_host_write_never_changes_the_app_value() {
    let r = rig().await;
    r.book
        .write(&Scope::App, "term.bell", Value::Bool(true))
        .await
        .unwrap();
    r.book
        .write(&host_scope("a"), "term.bell", Value::Bool(false))
        .await
        .unwrap();
    assert_eq!(
        value(&r, "term.bell", None),
        (Value::Bool(true), ValueSource::App)
    );
    assert_eq!(
        r.file.contents().app.get("term.bell"),
        Some(&Value::Bool(true))
    );
}

#[tokio::test]
async fn a_setting_without_the_host_flag_is_refused_in_host_scope() {
    let r = rig().await;
    for (id, v) in [
        ("files.depth", Value::Int(2)),
        ("files.cache", Value::Bool(true)),
    ] {
        let err = r.book.write(&host_scope("a"), id, v).await.unwrap_err();
        assert!(
            matches!(
                err,
                SettingsBookError::Settings(SettingsError::NotPerHost(_))
            ),
            "{id}"
        );
        let err = r.book.clear_override(&host("a"), id).await.unwrap_err();
        assert!(matches!(
            err,
            SettingsBookError::Settings(SettingsError::NotPerHost(_))
        ));
    }
    assert_eq!(r.file.saves(), 0);
}

#[tokio::test]
async fn reset_of_a_group_in_one_scope_leaves_the_rest() {
    let r = rig().await;
    let w = |scope: Scope, id: &'static str, v: Value| {
        let r = &r;
        async move { r.book.write(&scope, id, v).await.unwrap() }
    };
    w(Scope::App, "term.font", Value::Int(16)).await;
    w(Scope::App, "term.bell", Value::Bool(true)).await;
    w(Scope::App, "files.depth", Value::Int(5)).await;
    w(Scope::App, "files.cache", Value::Bool(false)).await;
    w(host_scope("a"), "term.font", Value::Int(20)).await;
    w(host_scope("b"), "term.font", Value::Int(22)).await;

    // Host scope: only host a's overrides of the group.
    r.book.reset_group(&host_scope("a"), "term").await.unwrap();
    assert_eq!(value(&r, "term.font", Some("a")).0, Value::Int(16));
    assert_eq!(value(&r, "term.font", Some("b")).0, Value::Int(22));
    assert_eq!(value(&r, "term.bell", None).0, Value::Bool(true));

    // App scope: the group's App and device values, not other groups, not hosts.
    r.book.reset_group(&Scope::App, "term").await.unwrap();
    assert_eq!(
        value(&r, "term.font", None),
        (Value::Int(13), ValueSource::Default)
    );
    assert_eq!(value(&r, "term.font", Some("b")).0, Value::Int(22));
    assert_eq!(value(&r, "files.depth", None).0, Value::Int(5));
    assert_eq!(value(&r, "files.cache", None).0, Value::Bool(false));

    r.book.reset_group(&Scope::App, "files").await.unwrap();
    assert_eq!(value(&r, "files.depth", None).0, Value::Int(3));
    assert_eq!(
        value(&r, "files.cache", None),
        (Value::Bool(true), ValueSource::Default)
    );
    assert_eq!(r.state.setting("files.cache".into()).await.unwrap(), None);
    assert_eq!(value(&r, "term.font", Some("b")).0, Value::Int(22));
    assert!(matches!(
        r.book.reset_group(&Scope::App, "nope").await,
        Err(SettingsBookError::Settings(SettingsError::UnknownGroup(_)))
    ));
}

#[tokio::test]
async fn device_values_go_to_state_db_and_shared_values_to_the_file() {
    let r = rig().await;
    r.book
        .write(&Scope::App, "files.cache", Value::Bool(false))
        .await
        .unwrap();
    r.book
        .write(&Scope::App, "files.depth", Value::Int(4))
        .await
        .unwrap();
    assert_eq!(
        r.state
            .setting("files.cache".into())
            .await
            .unwrap()
            .as_deref(),
        Some("false")
    );
    assert!(r.file.contents().app.contains_key("files.depth"));
    assert!(!r.file.contents().app.contains_key("files.cache"));
    // A new book over the same stores reads both back.
    let again = SettingsBook::open(
        Registry::new(DEFS, READERS).unwrap(),
        r.file.clone(),
        r.state.clone(),
    )
    .await
    .unwrap();
    assert_eq!(
        again.get("files.cache", None).unwrap().0,
        Value::Bool(false)
    );
    assert_eq!(again.get("files.depth", None).unwrap().0, Value::Int(4));
}

#[tokio::test]
async fn values_are_checked_before_anything_is_written() {
    let r = rig().await;
    for (id, v) in [
        ("term.font", Value::Int(99)),
        ("term.font", Value::Bool(true)),
        ("term.bell", Value::Opaque("[1]".into())),
        ("nope", Value::Bool(true)),
    ] {
        assert!(r.book.write(&Scope::App, id, v).await.is_err(), "{id}");
    }
    assert_eq!(r.file.saves(), 0);
}

#[tokio::test]
async fn an_unknown_id_survives_a_rewrite() {
    let file = Arc::new(MemorySettingsStore::new());
    let mut doc = SettingsDoc::default();
    doc.app
        .insert("future.thing".into(), Value::Opaque("{\"a\":[1,2]}".into()));
    doc.hosts
        .entry(host("a"))
        .or_default()
        .insert("future.other".into(), Value::Text("x".into()));
    file.change_elsewhere(doc);
    let state = Arc::new(MemoryStateStore::new());
    let book = SettingsBook::open(Registry::new(DEFS, READERS).unwrap(), file.clone(), state)
        .await
        .unwrap();
    book.write(&Scope::App, "term.font", Value::Int(14))
        .await
        .unwrap();
    book.write(&host_scope("a"), "term.bell", Value::Bool(true))
        .await
        .unwrap();
    book.reset_group(&Scope::App, "term").await.unwrap();
    let kept = file.contents();
    assert_eq!(
        kept.app.get("future.thing"),
        Some(&Value::Opaque("{\"a\":[1,2]}".into()))
    );
    assert_eq!(
        kept.hosts[&host("a")].get("future.other"),
        Some(&Value::Text("x".into()))
    );
}

#[tokio::test]
async fn a_stored_value_of_the_wrong_type_falls_back() {
    let file = Arc::new(MemorySettingsStore::new());
    let mut doc = SettingsDoc::default();
    doc.app
        .insert("term.font".into(), Value::Text("big".into()));
    file.change_elsewhere(doc);
    let book = SettingsBook::open(
        Registry::new(DEFS, READERS).unwrap(),
        file,
        Arc::new(MemoryStateStore::new()),
    )
    .await
    .unwrap();
    assert_eq!(
        book.get("term.font", None).unwrap(),
        (Value::Int(13), ValueSource::Default)
    );
}

#[tokio::test]
async fn a_conflicting_write_is_refused_and_the_file_is_reloaded() {
    let r = rig().await;
    r.book
        .write(&Scope::App, "term.font", Value::Int(14))
        .await
        .unwrap();
    let mut other = r.file.contents();
    other.app.insert("term.bell".into(), Value::Bool(true));
    r.file.change_elsewhere(other);
    let err = r
        .book
        .write(&Scope::App, "term.font", Value::Int(15))
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        SettingsBookError::Store(StoreError::Conflict)
    ));
    assert_eq!(
        r.file.contents().app.get("term.font"),
        Some(&Value::Int(14))
    );
    // The book now holds the other window's file, and the retry works.
    assert_eq!(value(&r, "term.bell", None).0, Value::Bool(true));
    r.book
        .write(&Scope::App, "term.font", Value::Int(15))
        .await
        .unwrap();
    assert_eq!(
        r.file.contents().app.get("term.bell"),
        Some(&Value::Bool(true))
    );
}

#[tokio::test]
async fn the_builtin_registry_opens() {
    let r = rig_with(Registry::builtin()).await;
    let entries = r.book.entries(None);
    assert_eq!(entries.len(), Registry::builtin().definitions().count());
    assert!(entries.iter().all(|e| e.source == ValueSource::Default));
}

fn legacy(key: &str, value: &str) -> LegacyEntry {
    LegacyEntry {
        key: key.into(),
        value: value.into(),
    }
}

fn all_legacy() -> Vec<LegacyEntry> {
    vec![
        legacy("tauminus.theme", "dark"),
        legacy("tauminus.keymap", "{\"tab.new\":\"Ctrl+T\"}"),
        legacy("tauminus.sidebar", "0"),
        legacy("tauminus.updates.auto", "0"),
        legacy("tauminus.updates.last", "1700000000000"),
        legacy("tauminus.vault.idleMinutes", "30"),
    ]
}

#[tokio::test]
async fn migration_keeps_every_value_and_lists_every_key_for_deletion() {
    let r = rig_with(Registry::builtin()).await;
    let entries = all_legacy();
    let report = r.book.import_legacy(&entries).await.unwrap();
    assert!(report.kept.is_empty(), "{:?}", report.kept);
    let mut keys: Vec<_> = entries.iter().map(|e| e.key.clone()).collect();
    keys.sort();
    assert_eq!(report.delete, keys);
    let book = &r.book;
    let get = |id| book.get(id, None).unwrap().0;
    assert_eq!(get("appearance.theme"), Value::Text("dark".into()));
    assert_eq!(
        get("input.keymap"),
        Value::Text("{\"tab.new\":\"Ctrl+T\"}".into())
    );
    assert_eq!(get("layout.sidebarOpen"), Value::Bool(false));
    assert_eq!(get("updates.auto"), Value::Bool(false));
    assert_eq!(get("updates.lastCheck"), Value::Int(1_700_000_000_000));
    assert_eq!(get("vault.idleMinutes"), Value::Int(30));
}

#[tokio::test]
async fn migration_is_idempotent_after_a_stop_between_commit_and_key_deletion() {
    let r = rig_with(Registry::builtin()).await;
    let entries = all_legacy();
    let first = r.book.import_legacy(&entries).await.unwrap();
    // The webview stopped before it deleted the keys, and the user changed a
    // setting in the meantime. A new run reads the same keys.
    r.book
        .write(&Scope::App, "appearance.theme", Value::Text("light".into()))
        .await
        .unwrap();
    let saves = r.file.saves();
    let second = r.book.import_legacy(&entries).await.unwrap();
    assert_eq!(second, first);
    assert_eq!(r.file.saves(), saves, "nothing is written twice");
    assert_eq!(
        r.book.get("appearance.theme", None).unwrap().0,
        Value::Text("light".into()),
        "the user's later value survives"
    );
    // A fresh book over the same stores (a restart) agrees.
    let again = SettingsBook::open(Registry::builtin(), r.file.clone(), r.state.clone())
        .await
        .unwrap();
    assert_eq!(again.import_legacy(&entries).await.unwrap(), first);
}

#[tokio::test]
async fn a_changed_legacy_value_is_kept_and_reported() {
    let r = rig_with(Registry::builtin()).await;
    r.book.import_legacy(&all_legacy()).await.unwrap();
    let mut changed = all_legacy();
    changed[0] = legacy("tauminus.theme", "light");
    let report = r.book.import_legacy(&changed).await.unwrap();
    assert_eq!(report.kept.len(), 1);
    assert_eq!(report.kept[0].key, "tauminus.theme");
    assert!(!report.delete.contains(&"tauminus.theme".to_owned()));
    assert_eq!(report.delete.len(), 5);
    assert_eq!(
        r.book.get("appearance.theme", None).unwrap().0,
        Value::Text("dark".into()),
        "never overwritten"
    );
}

#[tokio::test]
async fn migration_does_not_overwrite_a_value_already_stored() {
    let r = rig_with(Registry::builtin()).await;
    r.book
        .write(&Scope::App, "appearance.theme", Value::Text("light".into()))
        .await
        .unwrap();
    r.book
        .write(&Scope::App, "layout.sidebarOpen", Value::Bool(true))
        .await
        .unwrap();
    let report = r.book.import_legacy(&all_legacy()).await.unwrap();
    let kept: Vec<_> = report.kept.iter().map(|k| k.key.as_str()).collect();
    assert_eq!(kept, ["tauminus.theme", "tauminus.sidebar"]);
    for k in &report.kept {
        assert!(
            k.why.ends_with("already holds a different value"),
            "{}",
            k.why
        );
    }
    assert_eq!(
        r.book.get("appearance.theme", None).unwrap().0,
        Value::Text("light".into())
    );
}

#[tokio::test]
async fn an_unreadable_legacy_value_is_kept_and_reported() {
    let r = rig_with(Registry::builtin()).await;
    let report = r
        .book
        .import_legacy(&[
            legacy("tauminus.theme", "purple"),
            legacy("tauminus.other", "x"),
        ])
        .await
        .unwrap();
    assert_eq!(report.delete.len(), 0);
    // A key that is not a legacy key is ignored, not reported.
    assert_eq!(report.kept.len(), 1);
    assert_eq!(r.file.saves(), 0);
}

#[tokio::test]
async fn a_failed_save_deletes_nothing() {
    let r = rig_with(Registry::builtin()).await;
    let mut other = r.file.contents();
    other.app.insert("future".into(), Value::Bool(true));
    r.file.change_elsewhere(other);
    let err = r.book.import_legacy(&all_legacy()).await.unwrap_err();
    assert!(matches!(
        err,
        SettingsBookError::Store(StoreError::Conflict)
    ));
    assert_eq!(
        r.state.setting("_import.legacy".into()).await.unwrap(),
        None
    );
    // The retry commits and keeps the other window's value.
    let report = r.book.import_legacy(&all_legacy()).await.unwrap();
    assert_eq!(report.delete.len(), 6);
    assert!(r.file.contents().app.contains_key("future"));
}

#[tokio::test]
async fn import_bounds_its_input() {
    let r = rig_with(Registry::builtin()).await;
    let too_many: Vec<_> = (0..7)
        .map(|i| legacy(&format!("tauminus.k{i}"), "x"))
        .collect();
    assert!(matches!(
        r.book.import_legacy(&too_many).await,
        Err(SettingsBookError::Settings(SettingsError::Limit(_)))
    ));
    let long = "k".repeat(MAX_VALUE_BYTES + 1);
    let report = r
        .book
        .import_legacy(&[
            legacy("tauminus.keymap", &long),
            legacy("tauminus.unknown", "x"),
        ])
        .await
        .unwrap();
    assert_eq!(report.delete.len(), 0);
    assert_eq!(report.kept.len(), 1);
    assert_eq!(report.kept[0].key, "tauminus.keymap");
    assert_eq!(
        r.state.setting("_import.legacy".into()).await.unwrap(),
        None
    );
}

#[tokio::test]
async fn a_read_does_not_wait_for_a_slow_write() {
    let r = rig().await;
    r.file.set_save_delay(Duration::from_millis(400));
    let book = Arc::new(r.book);
    let writer = {
        let book = Arc::clone(&book);
        tokio::spawn(async move { book.write(&Scope::App, "term.font", Value::Int(20)).await })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    let began = std::time::Instant::now();
    assert_eq!(
        book.get("files.cache", None).unwrap().1,
        ValueSource::Default
    );
    assert_eq!(book.entries(None).len(), DEFS.len());
    assert!(
        began.elapsed() < Duration::from_millis(100),
        "{:?}",
        began.elapsed()
    );
    // The old value is served until the write lands, then the new one.
    assert_eq!(book.get("term.font", None).unwrap().0, Value::Int(13));
    writer.await.unwrap().unwrap();
    assert_eq!(book.get("term.font", None).unwrap().0, Value::Int(20));
}

#[tokio::test]
async fn writers_take_turns_and_lose_nothing() {
    let r = rig().await;
    r.file.set_save_delay(Duration::from_millis(20));
    let book = Arc::new(r.book);
    let tasks: Vec<_> = (8..16)
        .map(|n| {
            let book = Arc::clone(&book);
            let id = if n % 2 == 0 {
                "term.font"
            } else {
                "files.depth"
            };
            tokio::spawn(async move { book.write(&Scope::App, id, Value::Int(n.min(8))).await })
        })
        .collect();
    for t in tasks {
        t.await.unwrap().unwrap();
    }
    assert_eq!(book.get("files.depth", None).unwrap().0, Value::Int(8));
    assert_eq!(r.file.contents().app.len(), 2);
}

#[tokio::test]
async fn a_store_that_hangs_times_out() {
    let file = Arc::new(MemorySettingsStore::new());
    file.set_save_delay(Duration::from_millis(500));
    let state = Arc::new(MemoryStateStore::new());
    let slow_open = SettingsBook::open_with_timeout(
        Registry::new(DEFS, READERS).unwrap(),
        file.clone(),
        Ok(state.clone()),
        Duration::from_millis(50),
    )
    .await;
    assert!(
        matches!(&slow_open, Err(SettingsBookError::Store(StoreError::Io(e))) if e.kind() == std::io::ErrorKind::TimedOut),
        "{slow_open:?}"
    );
    file.set_save_delay(Duration::ZERO);
    let book = SettingsBook::open_with_timeout(
        Registry::new(DEFS, READERS).unwrap(),
        file.clone(),
        Ok(state),
        Duration::from_millis(50),
    )
    .await
    .unwrap();
    file.set_save_delay(Duration::from_millis(500));
    let err = book
        .write(&Scope::App, "term.font", Value::Int(20))
        .await
        .unwrap_err();
    assert!(matches!(err, SettingsBookError::TimedOut(_)), "{err}");
    assert_eq!(book.get("term.font", None).unwrap().1, ValueSource::Default);
}

#[tokio::test]
async fn without_state_db_shared_settings_work_and_device_ones_fail_clearly() {
    let file = Arc::new(MemorySettingsStore::new());
    let book = SettingsBook::open_without_device(
        Registry::new(DEFS, READERS).unwrap(),
        file.clone(),
        "the workspace file is open in another window".to_owned(),
    )
    .await
    .unwrap();
    assert!(!book.device_available());
    book.write(&Scope::App, "files.depth", Value::Int(4))
        .await
        .unwrap();
    assert_eq!(book.get("files.depth", None).unwrap().0, Value::Int(4));
    assert_eq!(
        book.get("files.cache", None).unwrap(),
        (Value::Bool(true), ValueSource::Default)
    );
    let err = book
        .write(&Scope::App, "files.cache", Value::Bool(false))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, SettingsBookError::DeviceUnavailable(m) if m.contains("another window"))
    );
    assert!(
        err.to_string()
            .contains("this device's settings are unavailable")
    );
    assert!(matches!(
        book.import_legacy(&[legacy("tauminus.theme", "dark")])
            .await,
        Err(SettingsBookError::DeviceUnavailable(_))
    ));
    book.reset_group(&Scope::App, "files").await.unwrap();
}

#[tokio::test]
async fn an_unreadable_device_store_degrades_instead_of_failing_open() {
    let file = Arc::new(MemorySettingsStore::new());
    let state = Arc::new(MemoryStateStore::new());
    state.fail_settings_reads(true);
    let book = SettingsBook::open(Registry::new(DEFS, READERS).unwrap(), file, state)
        .await
        .unwrap();
    assert!(!book.device_available());
    book.write(&Scope::App, "term.bell", Value::Bool(true))
        .await
        .unwrap();
}

#[tokio::test]
async fn deleted_hosts_lose_their_overrides() {
    let r = rig().await;
    r.book
        .write(&host_scope("a"), "term.font", Value::Int(20))
        .await
        .unwrap();
    r.book
        .write(&host_scope("b"), "term.font", Value::Int(22))
        .await
        .unwrap();
    r.book
        .write(&host_scope("c"), "term.bell", Value::Bool(true))
        .await
        .unwrap();
    r.book.prune_host(&host("a")).await.unwrap();
    assert!(!r.file.contents().hosts.contains_key(&host("a")));
    assert_eq!(value(&r, "term.font", Some("b")).0, Value::Int(22));
    r.book.retain_hosts(|h| h.as_str() == "c").await.unwrap();
    let hosts: Vec<_> = r
        .file
        .contents()
        .hosts
        .keys()
        .map(ToString::to_string)
        .collect();
    assert_eq!(hosts, ["c"]);
    let saves = r.file.saves();
    r.book.retain_hosts(|_| true).await.unwrap();
    assert_eq!(r.file.saves(), saves, "nothing to drop, nothing written");
}

#[tokio::test]
async fn a_key_is_kept_when_the_store_does_not_read_back_what_was_written() {
    let r = rig_with(Registry::builtin()).await;
    r.file.forget_on_load(true);
    let report = r
        .book
        .import_legacy(&[
            legacy("tauminus.theme", "dark"),
            legacy("tauminus.sidebar", "0"),
        ])
        .await
        .unwrap();
    // The theme is shared and the file forgot it; the sidebar is a device
    // value and read back from state.db.
    assert_eq!(report.delete, ["tauminus.sidebar"]);
    assert_eq!(report.kept.len(), 1);
    assert_eq!(report.kept[0].key, "tauminus.theme");
    assert!(report.kept[0].why.contains("did not read back"));
}

#[tokio::test]
async fn a_failure_between_the_two_phases_of_a_group_reset_is_reported() {
    let r = rig().await;
    r.book
        .write(&Scope::App, "files.depth", Value::Int(5))
        .await
        .unwrap();
    r.book
        .write(&Scope::App, "files.cache", Value::Bool(false))
        .await
        .unwrap();
    r.state.fail_setting_deletes(true);
    let err = r.book.reset_group(&Scope::App, "files").await.unwrap_err();
    assert!(matches!(err, SettingsBookError::State(_)), "{err}");
    // The file phase committed; the device row is still there and read.
    assert!(!r.file.contents().app.contains_key("files.depth"));
    assert_eq!(
        r.state
            .setting("files.cache".into())
            .await
            .unwrap()
            .as_deref(),
        Some("false")
    );
    assert_eq!(value(&r, "files.cache", None).0, Value::Bool(false));
    // Retrying once the store works finishes the reset.
    r.state.fail_setting_deletes(false);
    r.book.reset_group(&Scope::App, "files").await.unwrap();
    assert_eq!(r.state.setting("files.cache".into()).await.unwrap(), None);
}

#[tokio::test]
async fn reset_removes_one_value_and_nothing_else() {
    let r = rig().await;
    r.book
        .write(&Scope::App, "term.font", Value::Int(16))
        .await
        .unwrap();
    r.book
        .write(&Scope::App, "term.bell", Value::Bool(true))
        .await
        .unwrap();
    r.book
        .write(&host_scope("a"), "term.font", Value::Int(20))
        .await
        .unwrap();
    r.book
        .write(&Scope::App, "files.cache", Value::Bool(false))
        .await
        .unwrap();
    r.book.reset("term.font").await.unwrap();
    r.book.reset("files.cache").await.unwrap();
    assert_eq!(
        value(&r, "term.font", None),
        (Value::Int(13), ValueSource::Default)
    );
    assert_eq!(value(&r, "term.font", Some("a")).0, Value::Int(20));
    assert_eq!(value(&r, "term.bell", None).0, Value::Bool(true));
    assert_eq!(r.state.setting("files.cache".into()).await.unwrap(), None);
    assert!(matches!(
        r.book.reset("nope").await,
        Err(SettingsBookError::Settings(SettingsError::Unknown(_)))
    ));
}

/// A shared store whose save commits `delay` after the call on a task that
/// nobody can cancel: what a slow disk does after the caller timed out.
struct LateStore {
    inner: Arc<MemorySettingsStore>,
    delay: Duration,
}

impl SettingsStore for LateStore {
    fn load(&self) -> BoxFuture<'_, Result<SettingsDoc, StoreError>> {
        self.inner.load()
    }

    fn save<'a>(&'a self, doc: &'a SettingsDoc) -> BoxFuture<'a, Result<(), StoreError>> {
        let inner = Arc::clone(&self.inner);
        let (doc, delay) = (doc.clone(), self.delay);
        let task = tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            inner.save(&doc).await
        });
        Box::pin(async move {
            task.await
                .map_err(|e| StoreError::Io(std::io::Error::other(e)))?
        })
    }
}

const SHORT: Duration = Duration::from_millis(40);
const LATE: Duration = Duration::from_millis(150);
const SETTLED: Duration = Duration::from_millis(350);

async fn late_rig() -> (
    SettingsBook,
    Arc<MemorySettingsStore>,
    Arc<MemoryStateStore>,
) {
    let file = Arc::new(MemorySettingsStore::new());
    let state = Arc::new(MemoryStateStore::new());
    let late = Arc::new(LateStore {
        inner: Arc::clone(&file),
        delay: LATE,
    });
    let book = SettingsBook::open_with_timeout(
        Registry::new(DEFS, READERS).unwrap(),
        late,
        Ok(state.clone()),
        SHORT,
    )
    .await
    .unwrap();
    (book, file, state)
}

#[tokio::test]
async fn a_shared_write_that_lands_after_the_timeout_is_not_lost_to_a_reset() {
    let (book, file, _) = late_rig().await;
    let err = book
        .write(&Scope::App, "files.depth", Value::Int(5))
        .await
        .unwrap_err();
    assert!(matches!(err, SettingsBookError::TimedOut(_)), "{err}");
    // The next change waits for the late one; it cannot get in yet.
    let early = book.reset("files.depth").await.unwrap_err();
    assert!(matches!(early, SettingsBookError::TimedOut(_)), "{early}");
    tokio::time::sleep(SETTLED).await;
    // The late write landed, and the book published it.
    assert_eq!(file.contents().app.get("files.depth"), Some(&Value::Int(5)));
    assert_eq!(book.get("files.depth", None).unwrap().0, Value::Int(5));
    // So a reset clears what is persisted, not just what the book saw.
    // The reset's own save is slow too, so its caller times out; it applies.
    let _ = book.reset("files.depth").await;
    tokio::time::sleep(SETTLED).await;
    assert!(!file.contents().app.contains_key("files.depth"));
    assert_eq!(
        book.get("files.depth", None).unwrap().1,
        ValueSource::Default
    );
}

#[tokio::test]
async fn a_shared_write_that_lands_after_the_timeout_is_not_overwritten_by_an_unrelated_write() {
    let (book, file, _) = late_rig().await;
    let err = book
        .write(&Scope::App, "files.depth", Value::Int(5))
        .await
        .unwrap_err();
    assert!(matches!(err, SettingsBookError::TimedOut(_)));
    tokio::time::sleep(SETTLED).await;
    // The unrelated write itself is slow too; give the caller room for it.
    let _ = book.write(&Scope::App, "term.font", Value::Int(20)).await;
    tokio::time::sleep(SETTLED).await;
    let saved = file.contents();
    assert_eq!(saved.app.get("files.depth"), Some(&Value::Int(5)));
    assert_eq!(saved.app.get("term.font"), Some(&Value::Int(20)));
}

#[tokio::test]
async fn a_device_write_that_lands_after_the_timeout_is_not_lost_to_a_reset() {
    let (book, _, state) = late_rig().await;
    state.set_put_setting_delay(LATE);
    let err = book
        .write(&Scope::App, "files.cache", Value::Bool(false))
        .await
        .unwrap_err();
    assert!(matches!(err, SettingsBookError::TimedOut(_)), "{err}");
    tokio::time::sleep(SETTLED).await;
    assert_eq!(
        state
            .setting("files.cache".into())
            .await
            .unwrap()
            .as_deref(),
        Some("false")
    );
    assert_eq!(book.get("files.cache", None).unwrap().0, Value::Bool(false));
    book.reset("files.cache").await.unwrap();
    assert_eq!(state.setting("files.cache".into()).await.unwrap(), None);
    assert_eq!(
        book.get("files.cache", None).unwrap().1,
        ValueSource::Default
    );
}

#[tokio::test]
async fn a_device_write_that_lands_after_the_timeout_survives_an_unrelated_write() {
    let (book, file, state) = late_rig().await;
    state.set_put_setting_delay(LATE);
    let err = book
        .write(&Scope::App, "files.cache", Value::Bool(false))
        .await
        .unwrap_err();
    assert!(matches!(err, SettingsBookError::TimedOut(_)));
    tokio::time::sleep(SETTLED).await;
    let _ = book.write(&Scope::App, "term.font", Value::Int(20)).await;
    tokio::time::sleep(SETTLED).await;
    assert_eq!(
        state
            .setting("files.cache".into())
            .await
            .unwrap()
            .as_deref(),
        Some("false")
    );
    assert_eq!(book.get("files.cache", None).unwrap().0, Value::Bool(false));
    assert_eq!(file.contents().app.get("term.font"), Some(&Value::Int(20)));
}

#[tokio::test]
async fn a_failed_late_write_leaves_the_snapshot_alone() {
    let (book, file, _) = late_rig().await;
    // Another window changes the file, so the late save is refused.
    let mut other = file.contents();
    other.app.insert("term.bell".into(), Value::Bool(true));
    file.change_elsewhere(other);
    let err = book
        .write(&Scope::App, "files.depth", Value::Int(5))
        .await
        .unwrap_err();
    assert!(matches!(err, SettingsBookError::TimedOut(_)));
    tokio::time::sleep(SETTLED).await;
    assert!(!file.contents().app.contains_key("files.depth"));
    assert_eq!(
        book.get("files.depth", None).unwrap().1,
        ValueSource::Default
    );
    // The conflict reloaded the other window's file.
    assert_eq!(book.get("term.bell", None).unwrap().0, Value::Bool(true));
}

#[tokio::test]
async fn a_retry_does_not_trust_an_import_that_never_read_back() {
    let r = rig_with(Registry::builtin()).await;
    let entry = [legacy("tauminus.theme", "dark")];
    r.file.forget_on_load(true);
    let first = r.book.import_legacy(&entry).await.unwrap();
    assert_eq!(first.delete.len(), 0);
    assert_eq!(first.kept.len(), 1);
    // No digest was written for a value that did not read back.
    assert_eq!(
        r.state.setting("_import.legacy".into()).await.unwrap(),
        None
    );
    // The store still does not read it back: the same import keeps the key.
    let second = r.book.import_legacy(&entry).await.unwrap();
    assert_eq!(second.delete.len(), 0);
    assert_eq!(second.kept.len(), 1);
    assert_eq!(
        r.state.setting("_import.legacy".into()).await.unwrap(),
        None
    );
    // Once it reads back, the key is listed and the digest recorded.
    r.file.forget_on_load(false);
    let third = r.book.import_legacy(&entry).await.unwrap();
    assert_eq!(third.delete, ["tauminus.theme"]);
    assert_eq!(third.kept.len(), 0);
    let marker = r
        .state
        .setting("_import.legacy".into())
        .await
        .unwrap()
        .unwrap();
    assert!(marker.starts_with("tauminus.theme\t"), "{marker}");
}

#[tokio::test]
async fn only_the_keys_that_read_back_are_recorded() {
    let r = rig_with(Registry::builtin()).await;
    r.file.forget_on_load(true);
    let report = r
        .book
        .import_legacy(&[
            legacy("tauminus.theme", "dark"),
            legacy("tauminus.sidebar", "0"),
        ])
        .await
        .unwrap();
    assert_eq!(report.delete, ["tauminus.sidebar"]);
    let marker = r
        .state
        .setting("_import.legacy".into())
        .await
        .unwrap()
        .unwrap();
    assert!(
        marker.contains("tauminus.sidebar") && !marker.contains("tauminus.theme"),
        "{marker}"
    );
}

#[tokio::test]
async fn a_repeated_legacy_key_is_refused() {
    let r = rig_with(Registry::builtin()).await;
    let err = r
        .book
        .import_legacy(&[
            legacy("tauminus.theme", "dark"),
            legacy("tauminus.theme", "light"),
        ])
        .await
        .unwrap_err();
    assert!(
        matches!(&err, SettingsBookError::Settings(SettingsError::Invalid { id, why })
            if id == "tauminus.theme" && why.contains("twice")),
        "{err}"
    );
    assert_eq!(r.file.saves(), 0);
    assert_eq!(
        r.state.setting("_import.legacy".into()).await.unwrap(),
        None
    );
    // Two unknown keys with one name are not legacy keys and are ignored.
    r.book
        .import_legacy(&[legacy("tauminus.zz", "1"), legacy("tauminus.zz", "2")])
        .await
        .unwrap();
}

#[tokio::test]
async fn no_device_key_is_listed_while_the_barrier_fails() {
    let r = rig_with(Registry::builtin()).await;
    r.state.fail_make_durable(true);
    let entries = all_legacy();
    let report = r.book.import_legacy(&entries).await.unwrap();
    // The theme is a shared value, already synced to disk by the file write.
    assert_eq!(report.delete, ["tauminus.theme"]);
    let mut kept: Vec<_> = report.kept.iter().map(|k| k.key.as_str()).collect();
    kept.sort_unstable();
    assert_eq!(
        kept,
        [
            "tauminus.keymap",
            "tauminus.sidebar",
            "tauminus.updates.auto",
            "tauminus.updates.last",
            "tauminus.vault.idleMinutes",
        ]
    );
    assert!(report.kept[0].why.contains("durable"));
    // The marker holds the digests now, but a replay does not trust it
    // without the barrier either.
    let again = r.book.import_legacy(&entries).await.unwrap();
    assert_eq!(again.delete, ["tauminus.theme"]);
    assert_eq!(again.kept.len(), 5);
    // Once the barrier works, every key is listed.
    r.state.fail_make_durable(false);
    let done = r.book.import_legacy(&entries).await.unwrap();
    assert_eq!(done.delete.len(), 6);
    assert_eq!(done.kept.len(), 0);
}

#[tokio::test]
async fn the_barrier_runs_after_the_device_rows_and_the_marker() {
    let r = rig_with(Registry::builtin()).await;
    r.book.import_legacy(&all_legacy()).await.unwrap();
    let at = r.state.settings_at_barrier().expect("the barrier ran");
    assert_eq!(at.get("vault.idleMinutes").map(String::as_str), Some("30"));
    assert_eq!(
        at.get("layout.sidebarOpen").map(String::as_str),
        Some("false")
    );
    let marker = at
        .get("_import.legacy")
        .expect("the marker was written first");
    assert!(marker.contains("tauminus.vault.idleMinutes"));
}

#[tokio::test]
async fn a_shared_only_import_needs_no_barrier() {
    let r = rig_with(Registry::builtin()).await;
    r.state.fail_make_durable(true);
    let report = r
        .book
        .import_legacy(&[legacy("tauminus.theme", "dark")])
        .await
        .unwrap();
    assert_eq!(report.delete, ["tauminus.theme"]);
    assert!(r.state.settings_at_barrier().is_none());
}

#[tokio::test]
async fn settled_answers_when_the_pending_change_has_finished() {
    let (book, file, _) = late_rig().await;
    let err = book
        .write(&Scope::App, "files.depth", Value::Int(5))
        .await
        .unwrap_err();
    assert!(matches!(err, SettingsBookError::TimedOut(_)));
    // Still being saved: a short wait says so.
    assert!(!book.settled(Duration::from_millis(10)).await);
    assert_eq!(
        book.get("files.depth", None).unwrap().1,
        ValueSource::Default
    );
    // A longer wait returns when the store has committed, and the book
    // already shows the value.
    assert!(book.settled(Duration::from_secs(2)).await);
    assert_eq!(file.contents().app.get("files.depth"), Some(&Value::Int(5)));
    assert_eq!(book.get("files.depth", None).unwrap().0, Value::Int(5));
    // Nothing pending: it answers at once.
    assert!(book.settled(Duration::from_millis(10)).await);
}

#[tokio::test]
async fn settled_also_answers_when_the_change_failed() {
    let (book, file, _) = late_rig().await;
    let mut other = file.contents();
    other.app.insert("term.bell".into(), Value::Bool(true));
    file.change_elsewhere(other);
    let _ = book.write(&Scope::App, "files.depth", Value::Int(5)).await;
    assert!(book.settled(Duration::from_secs(2)).await);
    assert_eq!(
        book.get("files.depth", None).unwrap().1,
        ValueSource::Default
    );
}

#[tokio::test]
async fn a_conditional_write_applies_when_the_value_is_the_one_read() {
    let r = rig().await;
    // Nothing saved: the value read is the default.
    r.book
        .write_if("term.font", Value::Int(13), Some(Value::Int(16)))
        .await
        .unwrap();
    assert_eq!(
        value(&r, "term.font", None),
        (Value::Int(16), ValueSource::App)
    );
    assert_eq!(
        r.file.contents().app.get("term.font"),
        Some(&Value::Int(16))
    );
    // A device setting compares this device's value.
    r.book
        .write_if("files.cache", Value::Bool(true), Some(Value::Bool(false)))
        .await
        .unwrap();
    assert_eq!(
        value(&r, "files.cache", None),
        (Value::Bool(false), ValueSource::Device)
    );
    // `None` removes the App value.
    r.book
        .write_if("term.font", Value::Int(16), None)
        .await
        .unwrap();
    assert_eq!(
        value(&r, "term.font", None),
        (Value::Int(13), ValueSource::Default)
    );
    r.book
        .write_if("files.cache", Value::Bool(false), None)
        .await
        .unwrap();
    assert_eq!(
        value(&r, "files.cache", None),
        (Value::Bool(true), ValueSource::Default)
    );
    assert_eq!(r.state.setting("files.cache".into()).await.unwrap(), None);
}

#[tokio::test]
async fn a_conditional_write_after_a_change_it_did_not_read_changes_nothing() {
    let r = rig().await;
    // Read 13, then another writer saves 20 before the conditional write.
    let read = value(&r, "term.font", None).0;
    r.book
        .write(&Scope::App, "term.font", Value::Int(20))
        .await
        .unwrap();
    let err = r
        .book
        .write_if("term.font", read.clone(), Some(Value::Int(16)))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, SettingsBookError::Changed(id) if id == "term.font"),
        "{err:?}"
    );
    assert_eq!(
        r.file.contents().app.get("term.font"),
        Some(&Value::Int(20))
    );
    let err = r.book.write_if("term.font", read, None).await.unwrap_err();
    assert!(matches!(err, SettingsBookError::Changed(_)), "{err:?}");
    assert_eq!(
        value(&r, "term.font", None),
        (Value::Int(20), ValueSource::App)
    );

    // The same for a device value.
    r.book
        .write(&Scope::App, "files.cache", Value::Bool(false))
        .await
        .unwrap();
    let err = r
        .book
        .write_if("files.cache", Value::Bool(true), Some(Value::Bool(true)))
        .await
        .unwrap_err();
    assert!(matches!(err, SettingsBookError::Changed(_)), "{err:?}");
    assert_eq!(
        r.state
            .setting("files.cache".into())
            .await
            .unwrap()
            .as_deref(),
        Some("false")
    );
}

#[tokio::test]
async fn of_two_conditional_writes_from_the_same_read_only_one_lands() {
    let r = rig().await;
    let read = value(&r, "term.font", None).0;
    let (a, b) = tokio::join!(
        r.book
            .write_if("term.font", read.clone(), Some(Value::Int(16))),
        r.book.write_if("term.font", read, Some(Value::Int(18))),
    );
    let landed: Vec<i64> = [(a, 16), (b, 18)]
        .into_iter()
        .filter_map(|(outcome, v)| match outcome {
            Ok(()) => Some(v),
            Err(SettingsBookError::Changed(_)) => None,
            Err(e) => panic!("unexpected error {e:?}"),
        })
        .collect();
    assert_eq!(landed.len(), 1, "exactly one write lands: {landed:?}");
    assert_eq!(
        r.file.contents().app.get("term.font"),
        Some(&Value::Int(landed[0]))
    );
}

#[tokio::test]
async fn a_conditional_write_checks_the_new_value_before_any_io() {
    let r = rig().await;
    let err = r
        .book
        .write_if("term.font", Value::Int(13), Some(Value::Int(99)))
        .await
        .unwrap_err();
    assert!(matches!(err, SettingsBookError::Settings(_)), "{err:?}");
    let err = r
        .book
        .write_if("no.such", Value::Int(13), None)
        .await
        .unwrap_err();
    assert!(
        matches!(err, SettingsBookError::Settings(SettingsError::Unknown(_))),
        "{err:?}"
    );
    assert!(r.file.contents().app.is_empty());
}

/// The built-in registry over memory stores: the settings M3-11 adds.
async fn builtin_rig() -> Rig {
    rig_with(Registry::builtin()).await
}

#[tokio::test]
async fn a_hostile_jump_or_identity_is_refused_and_leaves_the_stored_value_alone() {
    let r = builtin_rig().await;
    let good = Value::Text("ops@gate:2200".into());
    r.book
        .write(&Scope::App, "connections.jump", good.clone())
        .await
        .unwrap();
    let before = r.file.contents();
    let hostile = [
        "gate\u{0}",
        "\u{1b}[31mgate",
        "ga\u{202e}te",
        "user:hunter2@gate",
        "gate; rm -rf /",
        &"g".repeat(5000),
    ];
    for text in hostile {
        for scope in [Scope::App, host_scope("a")] {
            let err = r
                .book
                .write(&scope, "connections.jump", Value::Text(text.into()))
                .await
                .unwrap_err();
            let shown = err.to_string();
            assert!(shown.starts_with("connections.jump "), "{shown}");
            assert!(
                !shown.contains("hunter2") && !shown.contains('\u{1b}'),
                "{shown:?}"
            );
            assert!(shown.len() < 120, "{shown:?}");
        }
        let err = r
            .book
            .write(
                &Scope::App,
                "connections.identity",
                Value::Text(text.into()),
            )
            .await
            .unwrap_err();
        assert!(!err.to_string().contains("hunter2"), "{err}");
    }
    // Nothing was written, in memory or in the file.
    assert_eq!(r.file.contents(), before);
    assert_eq!(value(&r, "connections.jump", None).0, good);
}

#[tokio::test]
async fn a_stored_value_that_no_longer_fits_reads_as_the_default_and_keeps_its_place() {
    let file = Arc::new(MemorySettingsStore::new());
    let mut doc = SettingsDoc::default();
    doc.app.insert("terminal.size".into(), Value::Int(99));
    doc.app
        .insert("connections.jump".into(), Value::Text("not a host".into()));
    doc.app
        .insert("terminal.bell".into(), Value::Text("loud".into()));
    doc.app.insert("terminal.scrollback".into(), Value::Int(5));
    file.change_elsewhere(doc.clone());
    let state = Arc::new(MemoryStateStore::new());
    let book = SettingsBook::open(Registry::builtin(), file.clone(), state)
        .await
        .unwrap();
    for (id, default) in [
        ("terminal.size", Value::Int(13)),
        ("connections.jump", Value::Text(String::new())),
        ("terminal.bell", Value::Text("visual".into())),
        ("terminal.scrollback", Value::Int(10_000)),
    ] {
        assert_eq!(
            book.get(id, None).unwrap(),
            (default, ValueSource::Default),
            "{id}"
        );
    }
    // A later write of another setting keeps the unreadable values as they were.
    book.write(&Scope::App, "terminal.cursor", Value::Text("bar".into()))
        .await
        .unwrap();
    let kept = file.contents();
    for id in [
        "terminal.size",
        "connections.jump",
        "terminal.bell",
        "terminal.scrollback",
    ] {
        assert_eq!(kept.app.get(id), doc.app.get(id), "{id}");
    }
}

#[tokio::test]
async fn only_the_host_flagged_settings_take_an_override() {
    let r = builtin_rig().await;
    let overridable = [
        ("terminal.scrollback", Value::Int(2000)),
        ("terminal.bell", Value::Text("off".into())),
        ("terminal.shellIntegration", Value::Bool(false)),
        ("connections.autoReconnect", Value::Bool(false)),
        ("connections.timeout", Value::Int(30)),
        ("connections.keepalive", Value::Int(0)),
        ("connections.jump", Value::Text("gate".into())),
        ("connections.identity", Value::Text("work".into())),
    ];
    for (id, v) in &overridable {
        r.book.write(&host_scope("a"), id, v.clone()).await.unwrap();
        assert_eq!(
            value(&r, id, Some("a")),
            (v.clone(), ValueSource::Host),
            "{id}"
        );
        // Another host and the App scope still see the default.
        assert_eq!(value(&r, id, Some("b")).1, ValueSource::Default, "{id}");
        assert_eq!(value(&r, id, None).1, ValueSource::Default, "{id}");
    }
    let device_or_app_wide = [
        ("terminal.size", Value::Int(12)),
        ("terminal.font", Value::Text("Consolas".into())),
        ("terminal.ligatures", Value::Bool(true)),
        ("terminal.cursor", Value::Text("bar".into())),
        ("terminal.copyOnSelect", Value::Bool(true)),
    ];
    for (id, v) in device_or_app_wide {
        let err = r.book.write(&host_scope("a"), id, v).await.unwrap_err();
        assert!(
            matches!(
                err,
                SettingsBookError::Settings(SettingsError::NotPerHost(_))
            ),
            "{id}: {err}"
        );
    }
}

#[tokio::test]
async fn overrides_lists_each_host_override_that_reads_back_and_nothing_else() {
    let file = Arc::new(MemorySettingsStore::new());
    let mut doc = SettingsDoc::default();
    let mut a = BTreeMap::new();
    a.insert("terminal.bell".to_owned(), Value::Text("off".into()));
    a.insert("terminal.scrollback".to_owned(), Value::Int(2_000));
    // Too small, and a setting that takes no override: both stay in the
    // file but never show as an override.
    a.insert("connections.timeout".to_owned(), Value::Int(1));
    a.insert("terminal.size".to_owned(), Value::Int(12));
    a.insert("future.setting".to_owned(), Value::Bool(true));
    doc.hosts.insert(host("a"), a);
    doc.hosts.insert(
        host("empty"),
        std::iter::once(("terminal.size".to_owned(), Value::Int(12))).collect(),
    );
    file.change_elsewhere(doc);
    let state = Arc::new(MemoryStateStore::new());
    let book = SettingsBook::open(Registry::builtin(), file, state)
        .await
        .unwrap();
    let held = book.overrides();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].host, host("a"));
    assert_eq!(
        held[0].values,
        [
            ("terminal.bell", Value::Text("off".into())),
            ("terminal.scrollback", Value::Int(2_000)),
        ]
    );
}

#[test]
fn launch_arguments_preserve_literal_values_and_reject_invalid_settings() {
    let registry = Registry::builtin();
    for id in [
        "agents.claudeArgs",
        "agents.codexArgs",
        "agents.opencodeArgs",
        "agents.geminiArgs",
    ] {
        let def = registry.get(id).unwrap();
        assert!(def.host);
        for valid in ["", "[]", r#"["--model","a b",""]"#] {
            check_value(def, &Value::Text(valid.into())).unwrap();
        }
        for invalid in [r#"["--model",3]"#, r#"["\u0000"]"#, "{}", "unfinished"] {
            assert!(check_value(def, &Value::Text(invalid.into())).is_err());
        }
        let many = serde_json::to_string(&vec![""; 65]).unwrap();
        assert!(check_value(def, &Value::Text(many)).is_err());
    }
}

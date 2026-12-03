// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::fmt::Write as _;
use std::sync::atomic::{AtomicUsize, Ordering};

use tauminus_domain::settings::{MAX_VALUE_BYTES, MAX_VALUES_PER_RECORD, Registry, Scope};

use super::*;

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("tauminus-settings-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> PathBuf {
        self.0.join("settings.json")
    }

    fn store(&self) -> JsonSettingsStore {
        JsonSettingsStore::new(self.path())
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn host(id: &str) -> HostId {
    HostId::parse(id).unwrap()
}

fn sample() -> SettingsDoc {
    let mut doc = SettingsDoc::default();
    doc.app
        .insert("appearance.theme".into(), Value::Text("dark".into()));
    doc.app.insert("vault.idleMinutes".into(), Value::Int(30));
    doc.app.insert("a.flag".into(), Value::Bool(false));
    doc.hosts
        .entry(host("web-1"))
        .or_default()
        .insert("a.flag".into(), Value::Bool(true));
    doc
}

#[tokio::test]
async fn a_missing_file_is_empty_and_a_save_round_trips() {
    let dir = Dir::new();
    let store = dir.store();
    assert_eq!(store.load().await.unwrap(), SettingsDoc::default());
    store.save(&sample()).await.unwrap();
    assert_eq!(dir.store().load().await.unwrap(), sample());
}

#[tokio::test]
async fn an_unknown_id_of_any_json_type_round_trips_through_the_file() {
    let dir = Dir::new();
    std::fs::write(
        dir.path(),
        br#"{"version":1,
             "app":{"future.list":[1,"two",{"k":null}],"future.float":1.5,"future.null":null,
                    "future.big":18446744073709551615,"future.str":"s","future.bool":true,
                    "future.int":-4,"vault.idleMinutes":20},
             "hosts":{"web-1":{"future.host":{"a":[true]}}}}"#,
    )
    .unwrap();
    let store = dir.store();
    let mut doc = store.load().await.unwrap();
    assert_eq!(doc.app["future.int"], Value::Int(-4));
    assert_eq!(doc.app["future.str"], Value::Text("s".into()));
    // Rewrite after changing a known value, as the book does.
    doc.app.insert("vault.idleMinutes".into(), Value::Int(45));
    store.save(&doc).await.unwrap();
    let back: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.path()).unwrap()).unwrap();
    assert_eq!(
        back["app"]["future.list"],
        serde_json::json!([1, "two", {"k": null}])
    );
    assert_eq!(back["app"]["future.float"], serde_json::json!(1.5));
    assert_eq!(back["app"]["future.null"], serde_json::Value::Null);
    assert_eq!(
        back["app"]["future.big"].to_string(),
        "18446744073709551615"
    );
    assert_eq!(back["app"]["vault.idleMinutes"], 45);
    assert_eq!(
        back["hosts"]["web-1"]["future.host"],
        serde_json::json!({"a": [true]})
    );
}

#[tokio::test]
async fn a_book_rewrite_keeps_a_newer_devices_value() {
    use tauminus_app::settings::SettingsBook;
    use tauminus_app::state::MemoryStateStore;
    let dir = Dir::new();
    std::fs::write(
        dir.path(),
        br#"{"version":1,"app":{"future.thing":{"x":[1]}},"hosts":{}}"#,
    )
    .unwrap();
    let book = SettingsBook::open(
        Registry::builtin(),
        Arc::new(dir.store()),
        Arc::new(MemoryStateStore::new()),
    )
    .await
    .unwrap();
    book.write(&Scope::App, "appearance.theme", Value::Text("dark".into()))
        .await
        .unwrap();
    let text = std::fs::read_to_string(dir.path()).unwrap();
    assert!(
        text.contains("future.thing") && text.contains("dark"),
        "{text}"
    );
    book.reset_group(&Scope::App, "appearance").await.unwrap();
    let text = std::fs::read_to_string(dir.path()).unwrap();
    assert!(
        text.contains("future.thing") && !text.contains("dark"),
        "{text}"
    );
}

#[tokio::test]
async fn a_file_at_a_newer_version_is_refused_in_place() {
    let dir = Dir::new();
    let newer = br#"{"version":2,"app":{"x":1},"brandNew":{"fields":true}}"#;
    std::fs::write(dir.path(), newer).unwrap();
    let store = dir.store();
    let err = store.load().await.unwrap_err();
    assert!(
        matches!(&err, StoreError::Corrupt(m) if m.contains("version 2") && m.contains("update Tauminus")),
        "{err}"
    );
    // Neither a save through the same store nor one through a new store that
    // never loaded may replace it: the first is refused by the store, the
    // second by what it reads.
    assert!(store.save(&sample()).await.is_err());
    assert_eq!(std::fs::read(dir.path()).unwrap(), newer);
    let fresh = dir.store();
    assert!(fresh.load().await.is_err());
    assert!(fresh.save(&sample()).await.is_err());
    assert_eq!(std::fs::read(dir.path()).unwrap(), newer);
}

#[tokio::test]
async fn structure_is_strict() {
    for bad in [
        &br#"{"version":1,"extra":1}"#[..],
        br#"{"app":{}}"#,
        br#"{"version":1,"app":[]}"#,
        br#"{"version":1,"hosts":{"bad id":{}}}"#,
        br#"{"version":1,"hosts":{"a":[]}}"#,
        b"not json",
        b"",
    ] {
        assert!(from_json(bad).is_err(), "{}", String::from_utf8_lossy(bad));
    }
}

#[tokio::test]
async fn the_caps_are_enforced_on_read_and_write() {
    let mut many = SettingsDoc::default();
    for i in 0..=MAX_VALUES_PER_RECORD {
        many.app.insert(format!("k{i}"), Value::Bool(true));
    }
    assert!(to_json(&many).is_err());
    let mut text = String::from(r#"{"version":1,"app":{"#);
    for i in 0..=MAX_VALUES_PER_RECORD {
        let _ = write!(text, r#""k{i}":1,"#);
    }
    text.push_str(r#""z":1}}"#);
    assert!(from_json(text.as_bytes()).is_err());

    let mut big = SettingsDoc::default();
    big.app
        .insert("a".into(), Value::Text("x".repeat(MAX_VALUE_BYTES + 1)));
    assert!(to_json(&big).is_err());
    let long_id = format!(r#"{{"version":1,"app":{{"{}":1}}}}"#, "i".repeat(129));
    assert!(from_json(long_id.as_bytes()).is_err());

    // 100 hosts of 400 values of 16 KiB overshoot 1 MiB while each cap holds.
    let mut huge = SettingsDoc::default();
    for h in 0..100 {
        let r = huge.hosts.entry(host(&format!("h{h}"))).or_default();
        for i in 0..64 {
            r.insert(format!("k{i}"), Value::Text("y".repeat(MAX_VALUE_BYTES)));
        }
    }
    assert!(to_json(&huge).is_err());
    assert!(from_json(&vec![b' '; MAX_FILE_BYTES + 1]).is_err());
}

#[tokio::test]
async fn another_windows_change_makes_the_write_conflict() {
    let dir = Dir::new();
    let a = dir.store();
    let b = dir.store();
    a.load().await.unwrap();
    b.load().await.unwrap();
    let mut doc = SettingsDoc::default();
    doc.app.insert("a.flag".into(), Value::Bool(true));
    a.save(&doc).await.unwrap();
    // b still believes the file is absent.
    let mut other = SettingsDoc::default();
    other.app.insert("a.flag".into(), Value::Bool(false));
    assert!(matches!(b.save(&other).await, Err(StoreError::Conflict)));
    assert_eq!(dir.store().load().await.unwrap(), doc);
    // After a reload b may write.
    b.load().await.unwrap();
    b.save(&other).await.unwrap();
    assert_eq!(dir.store().load().await.unwrap(), other);
}

#[cfg(unix)]
#[tokio::test]
async fn the_file_is_private_and_no_temp_file_stays() {
    use std::os::unix::fs::PermissionsExt;
    let dir = Dir::new();
    let store = dir.store();
    store.load().await.unwrap();
    store.save(&sample()).await.unwrap();
    let mode = std::fs::metadata(dir.path()).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    // The file and the writers' lock beside it, private and empty.
    let lock = dir.path().with_extension("json.lock");
    let lock = std::fs::metadata(lock).unwrap();
    assert_eq!((lock.permissions().mode() & 0o777, lock.len()), (0o600, 0));
    assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 2);
}

#[tokio::test]
async fn the_book_runs_over_both_real_stores_and_survives_a_restart() {
    use tauminus_app::settings::{LegacyEntry, SettingsBook};
    let dir = Dir::new();
    let entries = [
        ("tauminus.theme", "dark"),
        ("tauminus.sidebar", "0"),
        ("tauminus.vault.idleMinutes", "30"),
    ]
    .map(|(key, value)| LegacyEntry {
        key: key.into(),
        value: value.into(),
    });
    let open = || async {
        let opened = crate::state::SqliteStateStore::open(&dir.0).unwrap();
        SettingsBook::open(
            Registry::builtin(),
            Arc::new(dir.store()),
            Arc::new(opened.store),
        )
        .await
        .unwrap()
    };
    let first = {
        let book = open().await;
        book.import_legacy(&entries).await.unwrap()
    };
    assert_eq!(first.delete.len(), 3);
    // Restart: the keys were never deleted, so the same entries come again.
    let book = open().await;
    assert_eq!(book.import_legacy(&entries).await.unwrap(), first);
    let theme = book.get("appearance.theme", None).unwrap().0;
    assert_eq!(theme, Value::Text("dark".into()));
    let side = book.get("layout.sidebarOpen", None).unwrap().0;
    assert_eq!(side, Value::Bool(false));
    // The vault idle time is a device setting: it is in state.db, never in
    // the synced file.
    assert!(
        !std::fs::read_to_string(dir.path())
            .unwrap()
            .contains("vault.idleMinutes")
    );
    assert_eq!(
        book.get("vault.idleMinutes", None).unwrap().0,
        Value::Int(30)
    );
}

#[tokio::test]
async fn opaque_numbers_come_back_as_written() {
    let dir = Dir::new();
    let text = r#"{"version":1,"app":{"n.big":123456789012345678901234567890,"n.exp":1e2,"n.dec":1.50,"n.negzero":-0,"n.neg":-5,"n.lead":0.10,"n.i64":9223372036854775807,"n.over":9223372036854775808}}"#;
    std::fs::write(dir.path(), text).unwrap();
    let store = dir.store();
    let mut doc = store.load().await.unwrap();
    assert_eq!(doc.app["n.neg"], Value::Int(-5));
    assert_eq!(doc.app["n.i64"], Value::Int(i64::MAX));
    for k in ["n.big", "n.exp", "n.dec", "n.negzero", "n.over"] {
        assert!(matches!(doc.app[k], Value::Opaque(_)), "{k}");
    }
    doc.app.insert("a.flag".into(), Value::Bool(true));
    store.save(&doc).await.unwrap();
    let written = std::fs::read_to_string(dir.path()).unwrap();
    for needle in [
        "123456789012345678901234567890",
        "\"n.exp\":1e2",
        "\"n.dec\":1.50",
        "\"n.negzero\":-0",
        "\"n.lead\":0.10",
        "9223372036854775808",
    ] {
        assert!(written.contains(needle), "{needle} in {written}");
    }
}

#[tokio::test]
async fn a_repeated_key_in_a_record_is_refused() {
    for bad in [
        &br#"{"version":1,"app":{"a.flag":true,"a.flag":false}}"#[..],
        br#"{"version":1,"hosts":{"h":{"a":1,"a":2}}}"#,
        br#"{"version":1,"hosts":{"h":{"a":1},"h":{"b":2}}}"#,
    ] {
        let err = from_json(bad).unwrap_err();
        assert!(err.contains("duplicate"), "{err}");
    }
}

#[tokio::test]
async fn a_file_that_loads_can_be_saved_again() {
    // 600 KiB compact, mostly opaque values written with generous spacing:
    // pretty printing would have doubled it.
    let mut text = String::from(r#"{"version":1,"app":{"#);
    for i in 0..40 {
        if i > 0 {
            text.push(',');
        }
        let body = vec!["1"; 7_000].join(",");
        let _ = write!(text, r#""k{i}":[{body}]"#);
    }
    text.push_str("}}");
    assert!(
        text.len() > 500_000 && text.len() < MAX_FILE_BYTES,
        "{}",
        text.len()
    );
    let doc = from_json(text.as_bytes()).unwrap();
    let bytes = to_json(&doc).unwrap();
    assert!(bytes.len() <= MAX_FILE_BYTES);
    assert_eq!(from_json(&bytes).unwrap(), doc);
}

#[tokio::test]
async fn a_symlink_or_a_fifo_at_the_path_is_refused_without_hanging() {
    let dir = Dir::new();
    let target = dir.0.join("elsewhere.json");
    std::fs::write(&target, br#"{"version":1,"app":{}}"#).unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&target, dir.path()).unwrap();
        let err = dir.store().load().await.unwrap_err();
        assert!(
            matches!(&err, StoreError::Corrupt(m) if m.contains("symbolic link")),
            "{err}"
        );
        assert!(!err.to_string().contains(dir.0.to_str().unwrap()));
        std::fs::remove_file(dir.path()).unwrap();
        let status = std::process::Command::new("mkfifo")
            .arg(dir.path())
            .status();
        if status.is_ok_and(|s| s.success()) {
            let err = tokio::time::timeout(std::time::Duration::from_secs(5), dir.store().load())
                .await
                .expect("a FIFO must not hang the read")
                .unwrap_err();
            assert!(
                matches!(&err, StoreError::Corrupt(m) if m.contains("regular")),
                "{err}"
            );
        }
    }
}

#[tokio::test]
async fn error_text_names_the_file_and_no_path() {
    let dir = Dir::new();
    std::fs::write(dir.path(), br#"{"version":1,"x":1}"#).unwrap();
    let err = dir.store().load().await.unwrap_err().to_string();
    assert!(err.contains("settings file"), "{err}");
    assert!(!err.contains("saved hosts"), "{err}");
    let conflict = StoreError::Conflict.to_string();
    assert!(!conflict.contains("hosts"), "{conflict}");
}

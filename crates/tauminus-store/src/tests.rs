// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::sync::atomic::{AtomicUsize, Ordering};

use tauminus_domain::{
    AuthMethod, Group, GroupId, GuardSettings, Hop, Host, HostId, HostName, IdentityAgent, Label,
    Pattern, Route, Settings, Tag, UserName,
};

use super::*;

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("tauminus-store-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Self(dir)
    }

    fn store(&self) -> Window {
        Window::new(JsonHostStore::new(self.0.join("hosts.json")))
    }

    fn store_with_clock(&self, clock: impl Fn() -> u64 + Send + Sync + 'static) -> Window {
        Window::new(JsonHostStore::new(self.0.join("hosts.json")).with_clock(clock))
    }
}

/// The host store as a window uses it: each save is checked against the
/// version this window last loaded or saved, as `HostBook` keeps it.
struct Window {
    store: JsonHostStore,
    version: Mutex<StoreVersion>,
}

impl Window {
    fn new(store: JsonHostStore) -> Self {
        Self {
            store,
            version: Mutex::new(StoreVersion(None)),
        }
    }

    async fn load(&self) -> Result<Inventory, StoreError> {
        let (inventory, version) = self.store.load().await?;
        *self.version.lock().unwrap() = version;
        Ok(inventory)
    }

    async fn save(&self, inventory: &Inventory) -> Result<(), StoreError> {
        let read = *self.version.lock().unwrap();
        let written = self.store.save(inventory, read).await?;
        *self.version.lock().unwrap() = written;
        Ok(())
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn host_order_survives_reopening_a_version_14_store() {
    let dir = Dir::new();
    std::fs::create_dir_all(&dir.0).unwrap();
    let path = dir.0.join("hosts.json");
    std::fs::write(&path, br#"{"version":14,"hosts":[{"id":"a","label":"Alpha","address":"a.test"},{"id":"b","label":"Beta","address":"b.test"}]}"#).unwrap();
    let store = dir.store();
    let mut inventory = store.load().await.unwrap();
    assert_eq!(inventory.host_order(), []);
    assert!(inventory.move_host(
        &HostId::parse("b").unwrap(),
        &tauminus_domain::HostMoveTarget::AfterLocal
    ));
    store.save(&inventory).await.unwrap();
    let json: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(json["version"], format::VERSION);
    assert_eq!(json["hostOrder"], serde_json::json!(["b", "a"]));
    let reopened = dir.store().load().await.unwrap();
    assert_eq!(reopened, inventory);
}

#[tokio::test]
async fn host_order_with_an_invalid_id_or_too_many_entries_is_refused() {
    for (order, error) in [
        (serde_json::json!(["bad id"]), "host order id"),
        (
            serde_json::json!(vec!["a"; tauminus_domain::MAX_HOSTS + 1]),
            "host order holds at most",
        ),
    ] {
        let dir = Dir::new();
        std::fs::create_dir_all(&dir.0).unwrap();
        let path = dir.0.join("hosts.json");
        let contents = serde_json::json!({"version": 16, "hostOrder": order}).to_string();
        std::fs::write(&path, &contents).unwrap();
        let issue = dir.store().load().await.unwrap_err();
        assert!(issue.to_string().contains(error), "{issue}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), contents);
    }
}

fn rich() -> Inventory {
    let mut prod = Group {
        id: GroupId::parse("prod").unwrap(),
        name: Label::parse("Production").unwrap(),
        parent: None,
        settings: Settings::default(),
    };
    prod.settings.user = Some(UserName::parse("ops").unwrap());
    prod.settings.jumps = Some(vec![Hop::parse("ops@[2001:db8::1]:2222").unwrap()]);
    prod.settings.methods = Some(vec![AuthMethod::Agent, AuthMethod::Password]);
    prod.settings.forward_agent = Some(false);
    prod.settings.env = tauminus_domain::env_list(vec![
        tauminus_domain::EnvVar::parse("LANG", "C.UTF-8").unwrap(),
        tauminus_domain::EnvVar::parse("TEAM", "ops\tdb").unwrap(),
    ])
    .unwrap();
    prod.settings.guard = GuardSettings::new(
        Some(true),
        vec![Pattern::parse("rm -rf /tmp/*").unwrap()],
        vec![Pattern::parse("systemctl stop *").unwrap()],
    )
    .unwrap();
    let eu = Group {
        id: GroupId::parse("eu").unwrap(),
        name: Label::parse("EU 🇪🇺").unwrap(),
        parent: Some(prod.id.clone()),
        settings: Settings {
            route: Some(Route::Socks5 {
                host: HostName::parse("proxy.eu").unwrap(),
                port: 1080,
            }),
            ..Settings::default()
        },
    };
    let mut db = Host::new(
        HostId::parse("db1").unwrap(),
        Label::parse("Máy chủ DB").unwrap(),
        HostName::parse("db1.eu.example.com").unwrap(),
    );
    db.group = Some(eu.id.clone());
    db.set_tags(vec![Tag::parse("db").unwrap(), Tag::parse("prod").unwrap()])
        .unwrap();
    db.settings.port = Some(2200);
    db.settings.identity_files = Some(vec!["~/.ssh/id_db".into()]);
    db.settings.identities_only = Some(true);
    db.settings.jumps = Some(vec![]);
    db.settings.history = Some(false);
    let mut legacy = Host::new(
        HostId::parse("legacy").unwrap(),
        Label::parse("legacy").unwrap(),
        HostName::parse("10.0.0.5").unwrap(),
    );
    legacy.settings.route = Some(Route::ProxyCommand("nc -X connect %h %p".into()));
    Inventory::new(vec![prod, eu], vec![db, legacy]).unwrap()
}

#[tokio::test]
async fn what_is_saved_loads_back_the_same() {
    let dir = Dir::new();
    let store = dir.store();
    let inventory = rich();
    store.save(&inventory).await.unwrap();
    assert_eq!(store.load().await.unwrap(), inventory);
    // And a second save of the loaded copy writes the same bytes.
    let first = std::fs::read(dir.0.join("hosts.json")).unwrap();
    let loaded = store.load().await.unwrap();
    store.save(&loaded).await.unwrap();
    assert_eq!(std::fs::read(dir.0.join("hosts.json")).unwrap(), first);
}

#[tokio::test]
async fn a_file_list_set_empty_loads_back_apart_from_one_left_unset() {
    // Add host's choice of a vault key alone sets the list empty; an
    // imported host given an identity later leaves it unset. Resolving
    // tells them apart, so the store must too.
    let dir = Dir::new();
    let store = dir.store();
    let host = |id: &str, files: Option<Vec<PathBuf>>| {
        let mut host = Host::new(
            HostId::parse(id).unwrap(),
            Label::parse(id).unwrap(),
            HostName::parse("db.internal").unwrap(),
        );
        host.settings.identity = Some(tauminus_domain::IdentityId::parse("ops").unwrap());
        host.settings.identities_only = Some(true);
        host.settings.identity_files = files;
        host
    };
    let inventory = Inventory::new(
        vec![],
        vec![host("chosen", Some(vec![])), host("adopted", None)],
    )
    .unwrap();
    store.save(&inventory).await.unwrap();
    let loaded = store.load().await.unwrap();
    assert_eq!(loaded, inventory);
    let files = |id: &str| {
        loaded
            .host(&HostId::parse(id).unwrap())
            .unwrap()
            .settings
            .identity_files
            .clone()
    };
    assert_eq!(files("chosen"), Some(vec![]));
    assert_eq!(files("adopted"), None);
}

#[tokio::test]
async fn forwarding_rules_load_back_and_the_file_is_written_at_the_current_version() {
    use tauminus_domain::{Bind, BindAddress, Destination, Forward, ForwardId, ForwardRule};
    let dir = Dir::new();
    let store = dir.store();
    let version = || {
        let bytes = std::fs::read(dir.0.join("hosts.json")).unwrap();
        serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["version"].clone()
    };
    let mut inventory = rich();
    store.save(&inventory).await.unwrap();
    assert_eq!(version(), u64::from(format::VERSION));
    let mut host = inventory
        .host(&HostId::parse("db1").unwrap())
        .unwrap()
        .clone();
    let bind = |address, port| Bind { address, port };
    let to = |host: &str, port| Destination::new(HostName::parse(host).unwrap(), port).unwrap();
    let rule = |id: &str, forward, auto_start| ForwardRule {
        id: ForwardId::parse(id).unwrap(),
        label: Label::parse(id).unwrap(),
        forward,
        auto_start,
        project: None,
    };
    host.forwards = vec![
        rule(
            "pg",
            Forward::Local {
                bind: bind(BindAddress::Loopback, 5432),
                to: to("db.internal", 5432),
            },
            true,
        ),
        rule(
            "web",
            Forward::Remote {
                bind: bind(BindAddress::Any, 0),
                to: to("::1", 8080),
            },
            false,
        ),
        rule(
            "socks",
            Forward::Dynamic {
                bind: bind(BindAddress::Ip("192.168.1.5".parse().unwrap()), 1080),
            },
            false,
        ),
    ];
    inventory.put_host(host).unwrap();
    store.save(&inventory).await.unwrap();
    assert_eq!(version(), u64::from(format::VERSION));
    assert_eq!(store.load().await.unwrap(), inventory);
}

#[tokio::test]
async fn startup_snippets_load_back_at_the_current_version() {
    use tauminus_domain::SnippetId;
    let dir = Dir::new();
    let store = dir.store();
    let mut inventory = rich();
    let mut host = inventory
        .host(&HostId::parse("db1").unwrap())
        .unwrap()
        .clone();
    host.startup = vec![
        SnippetId::parse("tmux").unwrap(),
        SnippetId::parse("env").unwrap(),
    ];
    inventory.put_host(host).unwrap();
    store.save(&inventory).await.unwrap();
    let bytes = std::fs::read(dir.0.join("hosts.json")).unwrap();
    let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(json["version"], format::VERSION);
    assert_eq!(store.load().await.unwrap(), inventory);
}

#[tokio::test]
async fn an_encoding_loads_back_at_the_current_version() {
    use tauminus_domain::Encoding;
    let dir = Dir::new();
    let store = dir.store();
    let mut inventory = rich();
    let mut host = inventory
        .host(&HostId::parse("db1").unwrap())
        .unwrap()
        .clone();
    host.settings.encoding = Some(Encoding::EucJp);
    inventory.put_host(host).unwrap();
    store.save(&inventory).await.unwrap();
    let bytes = std::fs::read(dir.0.join("hosts.json")).unwrap();
    let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(json["version"], format::VERSION);
    assert!(String::from_utf8_lossy(&bytes).contains("\"encoding\": \"EUC-JP\""));
    assert_eq!(store.load().await.unwrap(), inventory);
}

#[tokio::test]
async fn an_encoding_set_on_a_group_loads_back_at_the_current_version() {
    use tauminus_domain::Encoding;
    let dir = Dir::new();
    let store = dir.store();
    let mut inventory = rich();
    let mut prod = inventory
        .groups()
        .find(|g| g.id.as_str() == "prod")
        .unwrap()
        .clone();
    prod.settings.encoding = Some(Encoding::Koi8R);
    inventory.put_group(prod).unwrap();
    store.save(&inventory).await.unwrap();
    let bytes = std::fs::read(dir.0.join("hosts.json")).unwrap();
    let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(json["version"], format::VERSION);
    assert_eq!(store.load().await.unwrap(), inventory);
}

#[tokio::test]
async fn a_telnet_host_loads_back_at_the_current_version() {
    use tauminus_domain::Protocol;
    let dir = Dir::new();
    let store = dir.store();
    let mut inventory = rich();
    let mut host = inventory
        .host(&HostId::parse("db1").unwrap())
        .unwrap()
        .clone();
    host.protocol = Protocol::Telnet;
    inventory.put_host(host).unwrap();
    store.save(&inventory).await.unwrap();
    let bytes = std::fs::read(dir.0.join("hosts.json")).unwrap();
    let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(json["version"], format::VERSION);
    assert_eq!(store.load().await.unwrap(), inventory);
}

/// A file of `version` with a group `g` and a host `h`, each holding the given
/// raw settings JSON.
fn old_file(version: u32, group: &str, host: &str) -> String {
    format!(
        r#"{{"version": {version}, "groups": [{{"id": "g", "name": "g", "settings": {group}}}], "hosts": [{{"id": "h", "label": "h", "address": "h.test", "group": "g", "settings": {host}}}]}}"#
    )
}

fn leftover(
    owner: LeftoverOwner,
    id: &str,
    session: Option<&str>,
    tabs: Option<bool>,
) -> TmuxLeftover {
    TmuxLeftover {
        owner,
        id: id.to_owned(),
        session: session.map(str::to_owned),
        tabs,
    }
}

fn sidecar_path(dir: &Dir) -> PathBuf {
    dir.0.join("hosts.json.tmux-notice.json")
}

#[tokio::test]
#[cfg(unix)]
async fn the_sidecar_write_never_follows_a_link_planted_at_the_old_temp_name() {
    let dir = Dir::new();
    std::fs::create_dir_all(&dir.0).unwrap();
    let victim = dir.0.join("victim");
    std::fs::write(&victim, "keep").unwrap();
    std::os::unix::fs::symlink(&victim, dir.0.join("hosts.json.tmux-notice.json.tmp")).unwrap();
    std::fs::write(
        dir.0.join("hosts.json"),
        old_file(15, r#"{"tmux": "work"}"#, "{}"),
    )
    .unwrap();
    let store = dir.store();
    let loaded = store.load().await.unwrap();
    store.save(&loaded).await.unwrap();
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
    assert!(store.store.sidecar_generation().is_some());
    // 0600, and no temporary file is left behind.
    let mode = std::os::unix::fs::PermissionsExt::mode(
        &std::fs::metadata(sidecar_path(&dir)).unwrap().permissions(),
    );
    assert_eq!(mode & 0o777, 0o600);
}

#[test]
#[cfg(unix)]
fn a_fifo_at_the_sidecar_path_does_not_block_a_read() {
    let dir = Dir::new();
    std::fs::create_dir_all(&dir.0).unwrap();
    let made = std::process::Command::new("mkfifo")
        .arg(sidecar_path(&dir))
        .status()
        .unwrap();
    assert!(made.success());
    let store = JsonHostStore::new(dir.0.join("hosts.json"));
    let (done, wait) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(store.sidecar_generation());
    });
    let read = wait
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("the read returns");
    assert_eq!(read, None);
}

#[tokio::test]
async fn a_hostile_sidecar_is_cleaned_or_ignored() {
    let dir = Dir::new();
    std::fs::create_dir_all(&dir.0).unwrap();
    let clock = || 1_000_000_u64;
    let item = |id: &str, session: &str| serde_json::json!({"group": false, "id": id, "session": session, "tabs": null});
    // A generation far above the clock would hide every later report.
    std::fs::write(
        sidecar_path(&dir),
        serde_json::json!({"generation": u64::MAX, "items": [item("h", "work")]}).to_string(),
    )
    .unwrap();
    let store = JsonHostStore::new(dir.0.join("hosts.json")).with_clock(clock);
    assert_eq!(store.sidecar_generation(), None);
    // Text a person reads is cleaned as the hosts file's own is.
    let long = "x".repeat(500);
    std::fs::write(
        sidecar_path(&dir),
        serde_json::json!({"generation": 1_000, "items": [
            item("h\u{202e}\u{7}1", "a\u{202e}b"),
            item(&long, &"y".repeat(200)),
        ]})
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        dir.0.join("hosts.json"),
        r#"{"version": 17, "groups": [], "hosts": []}"#,
    )
    .unwrap();
    let window = Window::new(JsonHostStore::new(dir.0.join("hosts.json")).with_clock(clock));
    window.load().await.unwrap();
    let report = window.store.take_tmux_report().expect("the report");
    assert_eq!(report.items[0].id, "h1");
    assert_eq!(report.items[0].session.as_deref(), Some("invalid"));
    assert_eq!(report.items[1].id.chars().count(), 128);
    assert_eq!(report.items[1].session.as_deref(), Some("invalid"));
}

#[tokio::test]
async fn a_new_report_is_numbered_above_every_generation_seen_whatever_the_clock_says() {
    let dir = Dir::new();
    std::fs::create_dir_all(&dir.0).unwrap();
    let path = dir.0.join("hosts.json");
    // A clock that stands still, and then a row that holds a later one.
    let store = Window::new(JsonHostStore::new(path.clone()).with_clock(|| 1_000));
    std::fs::write(&path, old_file(15, r#"{"tmux": "a"}"#, "{}")).unwrap();
    store.load().await.unwrap();
    assert_eq!(store.store.take_tmux_report().unwrap().generation, 1_000);
    std::fs::write(&path, old_file(15, r#"{"tmux": "b"}"#, "{}")).unwrap();
    store.load().await.unwrap();
    assert_eq!(store.store.take_tmux_report().unwrap().generation, 1_001);
    store.store.observe_tmux_generation(5_000);
    std::fs::write(&path, old_file(15, r#"{"tmux": "c"}"#, "{}")).unwrap();
    store.load().await.unwrap();
    assert_eq!(store.store.take_tmux_report().unwrap().generation, 5_001);
    // A report beside the file from a later clock, read by a process whose
    // clock was set back.
    let behind = dir.store_with_clock(|| 10);
    std::fs::write(
        sidecar_path(&dir),
        serde_json::json!({"generation": 700, "items": [
            {"group": false, "id": "h", "session": "w", "tabs": null}]})
        .to_string(),
    )
    .unwrap();
    std::fs::write(&path, old_file(15, r#"{"tmux": "d"}"#, "{}")).unwrap();
    behind.load().await.unwrap();
    assert!(behind.store.take_tmux_report().unwrap().generation > 700);
}

#[tokio::test]
async fn a_report_has_an_identity_of_the_file_state_and_not_of_the_process_or_clock() {
    let dir = Dir::new();
    std::fs::create_dir_all(&dir.0).unwrap();
    let path = dir.0.join("hosts.json");
    let read = |clock: u64, text: String| {
        let path = path.clone();
        async move {
            std::fs::write(&path, text).unwrap();
            let window = Window::new(JsonHostStore::new(path).with_clock(move || clock));
            window.load().await.unwrap();
            window.store.take_tmux_report().expect("a report")
        }
    };
    let file = old_file(15, r#"{"tmux": "work"}"#, r#"{"tmux": "ops"}"#);
    // The same old file, in two processes started at different times.
    let first = read(1_000, file.clone()).await;
    let second = read(9_000_000, file.clone()).await;
    assert_ne!(first.generation, second.generation);
    assert_eq!(first.identity, second.identity);
    assert_eq!(first.identity.len(), 32);
    // Another host edited before the save: another state, another identity.
    let edited = read(
        20_000,
        old_file(15, r#"{"tmux": "work"}"#, r#"{"tmux": "other"}"#),
    )
    .await;
    assert_ne!(edited.identity, first.identity);
    // The same fields in a file of another version are another state.
    let versioned = read(
        30_000,
        old_file(16, r#"{"tmux": "work"}"#, r#"{"tmux": "ops"}"#),
    )
    .await;
    assert_ne!(versioned.identity, first.identity);
    // The identity travels beside the file and comes back as it was.
    let window = Window::new(JsonHostStore::new(path.clone()).with_clock(|| 40_000));
    std::fs::write(&path, &file).unwrap();
    let loaded = window.load().await.unwrap();
    window.save(&loaded).await.unwrap();
    let restarted = Window::new(JsonHostStore::new(path).with_clock(|| 50_000));
    restarted.load().await.unwrap();
    assert_eq!(
        restarted.store.take_tmux_report().expect("kept").identity,
        first.identity
    );
}

#[tokio::test]
async fn an_older_file_with_tmux_settings_loads_drops_them_and_reports_once() {
    let dir = Dir::new();
    std::fs::create_dir_all(&dir.0).unwrap();
    let path = dir.0.join("hosts.json");
    let text = old_file(
        15,
        r#"{"tmux": "work", "tmuxTabs": true}"#,
        r#"{"tmux": "", "user": "root"}"#,
    );
    std::fs::write(&path, &text).unwrap();
    let store = dir.store();
    let loaded = store.load().await.unwrap();
    assert_eq!(loaded.hosts().count(), 1);
    // The notice names each owner and what it held.
    let notice = store.store.take_tmux_notice();
    assert_eq!(
        notice,
        vec![
            leftover(LeftoverOwner::Group, "g", Some("work"), Some(true)),
            leftover(LeftoverOwner::Host, "h", Some(""), None),
        ]
    );
    // Once: taken, and reading the same bytes again reports nothing.
    assert_eq!(store.store.take_tmux_notice(), Vec::<TmuxLeftover>::new());
    store.load().await.unwrap();
    assert_eq!(store.store.take_tmux_notice(), Vec::<TmuxLeftover>::new());
    // The next save writes the current version without either field, and the
    // file reads back to the same inventory with nothing to report.
    store.save(&loaded).await.unwrap();
    let saved = std::fs::read_to_string(&path).unwrap();
    assert!(!saved.contains("tmux"), "{saved}");
    let json: serde_json::Value = serde_json::from_str(&saved).unwrap();
    assert_eq!(json["version"], format::VERSION);
    assert_eq!(store.load().await.unwrap(), loaded);
    assert_eq!(store.store.take_tmux_notice(), Vec::<TmuxLeftover>::new());
}

#[tokio::test]
async fn a_report_not_stored_survives_a_host_edit_and_a_restart_until_it_is_stored() {
    let dir = Dir::new();
    std::fs::create_dir_all(&dir.0).unwrap();
    let path = dir.0.join("hosts.json");
    std::fs::write(
        &path,
        old_file(
            15,
            r#"{"tmux": "work"}"#,
            r#"{"tmux": "ops", "user": "root"}"#,
        ),
    )
    .unwrap();
    let held = vec![
        leftover(LeftoverOwner::Group, "g", Some("work"), None),
        leftover(LeftoverOwner::Host, "h", Some("ops"), None),
    ];
    let store = dir.store();
    let loaded = store.load().await.unwrap();
    assert_eq!(store.store.take_tmux_notice(), held);
    // The write of the notice failed: nothing marks it stored. A host edit
    // then saves the current format, which has no legacy fields.
    store.save(&loaded).await.unwrap();
    assert!(!std::fs::read_to_string(&path).unwrap().contains("tmux"));
    // After a restart the report is still there, whole.
    let restarted = dir.store();
    restarted.load().await.unwrap();
    assert_eq!(restarted.store.take_tmux_notice(), held);
    // Stored for good: the copy goes, and a later restart finds nothing.
    restarted.store.mark_tmux_report_stored(u64::MAX);
    let again = dir.store();
    again.load().await.unwrap();
    assert_eq!(again.store.take_tmux_notice(), Vec::<TmuxLeftover>::new());
}

#[tokio::test]
async fn a_stale_writer_never_replaces_the_newer_report_beside_the_file() {
    let dir = Dir::new();
    std::fs::create_dir_all(&dir.0).unwrap();
    let path = dir.0.join("hosts.json");
    std::fs::write(&path, old_file(15, "{}", r#"{"tmux": "older"}"#)).unwrap();
    // Two app processes loaded the file while it held the older legacy values.
    let stale = dir.store();
    let stale_inventory = stale.load().await.unwrap();
    // Another process saw a newer legacy file and saved: its report goes
    // beside the file with the current version.
    std::fs::write(&path, old_file(16, "{}", r#"{"tmux": "newer"}"#)).unwrap();
    let newer = dir.store();
    let newer_inventory = newer.load().await.unwrap();
    assert_eq!(
        newer.store.take_tmux_notice(),
        vec![leftover(LeftoverOwner::Host, "h", Some("newer"), None)]
    );
    newer.save(&newer_inventory).await.unwrap();
    // The stale writer's save loses on the version check, and must not have
    // touched the report before it did.
    let lost = stale.save(&stale_inventory).await;
    assert!(matches!(lost, Err(StoreError::Conflict)), "{lost:?}");
    // A restart with nothing else to ask reports the newer values only.
    let restarted = dir.store();
    restarted.load().await.unwrap();
    assert_eq!(
        restarted.store.take_tmux_notice(),
        vec![leftover(LeftoverOwner::Host, "h", Some("newer"), None)]
    );
}

#[tokio::test]
async fn a_stale_process_that_reloads_carries_the_newer_report_forward_not_its_own() {
    let dir = Dir::new();
    std::fs::create_dir_all(&dir.0).unwrap();
    let path = dir.0.join("hosts.json");
    std::fs::write(&path, old_file(15, "{}", r#"{"tmux": "older"}"#)).unwrap();
    let stale = dir.store();
    let stale_inventory = stale.load().await.unwrap();
    std::fs::write(&path, old_file(16, "{}", r#"{"tmux": "newer"}"#)).unwrap();
    let newer = dir.store();
    let newer_inventory = newer.load().await.unwrap();
    assert_eq!(newer.store.take_tmux_notice().len(), 1);
    newer.save(&newer_inventory).await.unwrap();
    // The stale save loses on the version check, as before.
    assert!(matches!(
        stale.save(&stale_inventory).await,
        Err(StoreError::Conflict)
    ));
    // Conflict recovery: the stale process reloads the file the newer one
    // saved and adopts the report that belongs to it. Its next edit passes
    // the version check and must carry that report, not the older one.
    let reloaded = stale.load().await.unwrap();
    stale.save(&reloaded).await.unwrap();
    let newer_report = vec![leftover(LeftoverOwner::Host, "h", Some("newer"), None)];
    // A third process starting with nothing else to ask finds the newer values.
    let third = dir.store();
    third.load().await.unwrap();
    assert_eq!(third.store.take_tmux_notice(), newer_report);
    // And a longer chain keeps it: the newer process edits again, then the
    // stale one, each after reloading.
    let again = newer.load().await.unwrap();
    newer.save(&again).await.unwrap();
    let last = dir.store();
    last.load().await.unwrap();
    assert_eq!(last.store.take_tmux_notice(), newer_report);
}

#[tokio::test]
async fn a_changed_old_file_reports_again_and_a_clean_file_reports_nothing() {
    let dir = Dir::new();
    std::fs::create_dir_all(&dir.0).unwrap();
    let path = dir.0.join("hosts.json");
    let store = dir.store();
    std::fs::write(&path, old_file(10, "{}", r#"{"tmuxTabs": false}"#)).unwrap();
    store.load().await.unwrap();
    assert_eq!(
        store.store.take_tmux_notice(),
        vec![leftover(LeftoverOwner::Host, "h", None, Some(false))]
    );
    // Another window wrote another old file with other values.
    std::fs::write(&path, old_file(15, "{}", r#"{"tmux": "ops"}"#)).unwrap();
    store.load().await.unwrap();
    assert_eq!(
        store.store.take_tmux_notice(),
        vec![leftover(LeftoverOwner::Host, "h", Some("ops"), None)]
    );
    std::fs::write(&path, old_file(17, "{}", "{}")).unwrap();
    store.load().await.unwrap();
    assert_eq!(store.store.take_tmux_notice(), Vec::<TmuxLeftover>::new());
}

#[tokio::test]
async fn hostile_session_names_never_reach_the_notice_and_never_stop_the_load() {
    let dir = Dir::new();
    std::fs::create_dir_all(&dir.0).unwrap();
    let path = dir.0.join("hosts.json");
    let long = "x".repeat(65);
    for name in [
        "a b",
        "a;b",
        "é",
        r"a\u202eb",
        r"a\nb",
        "<b>",
        long.as_str(),
    ] {
        std::fs::write(
            &path,
            old_file(15, "{}", &format!(r#"{{"tmux": "{name}"}}"#)),
        )
        .unwrap();
        let store = dir.store();
        store.load().await.unwrap();
        assert_eq!(
            store.store.take_tmux_notice(),
            vec![leftover(LeftoverOwner::Host, "h", Some("invalid"), None)],
            "{name}"
        );
    }
}

#[tokio::test]
async fn every_combination_of_dropped_settings_loads_as_the_file_without_them() {
    // The model: the same file with the two fields removed. Whatever a file
    // holds in them, the inventory is the model's, the notice lists exactly
    // the owners that held a value, and a save never writes either field and
    // reads back equal.
    let names = [None, Some(""), Some("work"), Some("a.b_c-d")];
    let tabs = [None, Some(true), Some(false)];
    let versions = [6_u32, 10, 15, 16, 17];
    for version in versions {
        for group_name in names {
            for group_tabs in tabs {
                for host_name in names {
                    for host_tabs in tabs {
                        let raw = |name: Option<&str>, tabs: Option<bool>, extra: bool| {
                            let mut fields = Vec::new();
                            if let Some(name) = name {
                                fields.push(format!(r#""tmux": "{name}""#));
                            }
                            if let Some(tabs) = tabs {
                                fields.push(format!(r#""tmuxTabs": {tabs}"#));
                            }
                            if extra {
                                fields.push(r#""user": "root""#.to_owned());
                            }
                            format!("{{{}}}", fields.join(", "))
                        };
                        let dir = Dir::new();
                        std::fs::create_dir_all(&dir.0).unwrap();
                        let path = dir.0.join("hosts.json");
                        std::fs::write(
                            &path,
                            old_file(
                                version,
                                &raw(group_name, group_tabs, false),
                                &raw(host_name, host_tabs, true),
                            ),
                        )
                        .unwrap();
                        let store = dir.store();
                        let loaded = store.load().await.unwrap();
                        let model = JsonHostStore::new(dir.0.join("model.json"));
                        std::fs::write(
                            dir.0.join("model.json"),
                            old_file(version, &raw(None, None, false), &raw(None, None, true)),
                        )
                        .unwrap();
                        assert_eq!(loaded, model.load().await.unwrap().0);
                        let mut expected = Vec::new();
                        if group_name.is_some() || group_tabs.is_some() {
                            expected.push(leftover(
                                LeftoverOwner::Group,
                                "g",
                                group_name,
                                group_tabs,
                            ));
                        }
                        if host_name.is_some() || host_tabs.is_some() {
                            expected.push(leftover(LeftoverOwner::Host, "h", host_name, host_tabs));
                        }
                        assert_eq!(store.store.take_tmux_notice(), expected);
                        store.save(&loaded).await.unwrap();
                        let saved = std::fs::read_to_string(&path).unwrap();
                        assert!(!saved.contains("tmux"), "{saved}");
                        assert_eq!(store.load().await.unwrap(), loaded);
                        assert_eq!(store.store.take_tmux_notice(), Vec::<TmuxLeftover>::new());
                    }
                }
            }
        }
    }
}

#[test]
fn a_file_of_a_newer_version_is_still_refused() {
    let bytes = old_file(19, "{}", "{}");
    let error = format::from_json_reporting(bytes.as_bytes()).err().unwrap();
    assert!(error.contains("version 19"), "{error}");
}

#[tokio::test]
async fn highlight_sets_load_back_in_order_at_the_current_version() {
    use tauminus_domain::TriggerSetId;
    let dir = Dir::new();
    let store = dir.store();
    let mut inventory = rich();
    let mut prod = inventory
        .groups()
        .find(|g| g.id.as_str() == "prod")
        .unwrap()
        .clone();
    prod.settings.triggers = vec![
        TriggerSetId::parse("errors").unwrap(),
        TriggerSetId::parse("logs").unwrap(),
    ];
    inventory.put_group(prod).unwrap();
    store.save(&inventory).await.unwrap();
    let json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.0.join("hosts.json")).unwrap()).unwrap();
    assert_eq!(json["version"], format::VERSION);
    assert_eq!(store.load().await.unwrap(), inventory);
}

#[tokio::test]
async fn a_file_with_the_retired_leave_loads_and_saves_at_the_current_version_without_it() {
    let dir = Dir::new();
    std::fs::create_dir_all(&dir.0).unwrap();
    let path = dir.0.join("hosts.json");
    std::fs::write(
        &path,
        r#"{"version": 9, "groups": [{"id": "g", "name": "g", "settings": {"aiOutput": true}}], "hosts": [{"id": "a", "label": "a", "address": "a", "group": "g", "settings": {"aiOutput": false, "user": "root"}}]}"#,
    )
    .unwrap();
    let store = dir.store();
    let loaded = store.load().await.unwrap();
    assert_eq!(loaded.hosts().count(), 1);
    store.save(&loaded).await.unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(!text.contains("aiOutput"), "{text}");
    let json: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(json["version"], format::VERSION);
    assert_eq!(store.load().await.unwrap(), loaded);
}

#[tokio::test]
async fn a_host_s_origin_loads_back_at_the_current_version() {
    let dir = Dir::new();
    let store = dir.store();
    let mut inventory = rich();
    let mut host = inventory.hosts().next().unwrap().clone();
    host.origin =
        Some(tauminus_domain::Origin::parse("aws-ec2:123456789012:eu-west-1:i-0abc").unwrap());
    inventory.put_host(host).unwrap();
    store.save(&inventory).await.unwrap();
    let json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.0.join("hosts.json")).unwrap()).unwrap();
    assert_eq!(json["version"], format::VERSION);
    assert_eq!(store.load().await.unwrap(), inventory);
    // A file whose origin is not one is refused, not read without it.
    let text = std::fs::read_to_string(dir.0.join("hosts.json"))
        .unwrap()
        .replace("aws-ec2:123456789012:eu-west-1:i-0abc", "has space");
    std::fs::write(dir.0.join("hosts.json"), text).unwrap();
    assert!(store.load().await.is_err());
}

#[tokio::test]
async fn an_identity_agent_loads_back_at_the_current_version() {
    let dir = Dir::new();
    let store = dir.store();
    let mut inventory = rich();
    let mut prod = inventory
        .groups()
        .find(|g| g.id.as_str() == "prod")
        .unwrap()
        .clone();
    prod.settings.identity_agent = Some(IdentityAgent::Path("~/secretive.ssh".into()));
    inventory.put_group(prod).unwrap();
    store.save(&inventory).await.unwrap();
    let json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.0.join("hosts.json")).unwrap()).unwrap();
    assert_eq!(json["version"], format::VERSION);
    assert_eq!(store.load().await.unwrap(), inventory);
    // `none` and `SSH_AUTH_SOCK` keep their meaning.
    for agent in [IdentityAgent::None, IdentityAgent::Environment] {
        let mut inventory = rich();
        let mut prod = inventory
            .groups()
            .find(|g| g.id.as_str() == "prod")
            .unwrap()
            .clone();
        prod.settings.identity_agent = Some(agent);
        inventory.put_group(prod).unwrap();
        store.save(&inventory).await.unwrap();
        assert_eq!(store.load().await.unwrap(), inventory);
    }
}

#[tokio::test]
async fn policy_revisions_load_back_and_only_past_the_first_are_written() {
    use tauminus_domain::PolicyRevision;
    let dir = Dir::new();
    let store = dir.store();
    let mut inventory = rich();
    let db = HostId::parse("db1").unwrap();
    let revision = PolicyRevision::new(7).unwrap();
    inventory.set_policy_revision(&db, revision).unwrap();
    store.save(&inventory).await.unwrap();
    let bytes = std::fs::read(dir.0.join("hosts.json")).unwrap();
    let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(json["version"], format::VERSION);
    let written: Vec<_> = json["hosts"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|h| h.get("policyRevision"))
        .collect();
    assert_eq!(written, [&serde_json::json!(7)]);
    let loaded = store.load().await.unwrap();
    assert_eq!(loaded.policy_revision(&db).unwrap(), revision);
    assert_eq!(loaded, inventory);
    // The largest revision a file may hold reads back exactly.
    inventory
        .set_policy_revision(&db, PolicyRevision::MAX)
        .unwrap();
    store.save(&inventory).await.unwrap();
    assert_eq!(
        store.load().await.unwrap().policy_revision(&db).unwrap(),
        PolicyRevision::MAX
    );
}

/// A file one revision below the bound loads, a policy edit saves the
/// bound, and the file opens again; the edit after that is refused.
#[tokio::test]
async fn a_file_at_the_revision_bound_opens_again_after_an_edit() {
    use tauminus_domain::{HostsError, PolicyRevision};
    let dir = Dir::new();
    let db = HostId::parse("db1").unwrap();
    let mut inventory = rich();
    let below = PolicyRevision::new(PolicyRevision::MAX.get() - 1).unwrap();
    inventory.set_policy_revision(&db, below).unwrap();
    dir.store().save(&inventory).await.unwrap();
    let guard = |pattern: &str| {
        GuardSettings::new(Some(true), vec![], vec![Pattern::parse(pattern).unwrap()]).unwrap()
    };
    let edit = |before: &Inventory, pattern: &str| {
        let mut next = before.clone();
        let mut host = next.host(&db).unwrap().clone();
        host.settings.guard = guard(pattern);
        next.put_host(host).unwrap();
        next.carry_policy_revisions(before).map(|_| next)
    };
    let store = dir.store();
    let loaded = store.load().await.unwrap();
    let next = edit(&loaded, "reboot").unwrap();
    assert_eq!(next.policy_revision(&db).unwrap(), PolicyRevision::MAX);
    store.save(&next).await.unwrap();
    let reopened = dir.store().load().await.unwrap();
    assert_eq!(reopened, next);
    assert_eq!(
        edit(&reopened, "halt"),
        Err(HostsError::PolicyRevisions(db.clone()))
    );
}

/// A host removed and added again starts above every revision it had,
/// across a save and a load in between.
#[tokio::test]
async fn a_host_removed_and_added_again_after_a_load_takes_a_higher_revision() {
    use tauminus_domain::PolicyRevision;
    let dir = Dir::new();
    let store = dir.store();
    let mut inventory = rich();
    let db = HostId::parse("db1").unwrap();
    inventory
        .set_policy_revision(&db, PolicyRevision::new(7).unwrap())
        .unwrap();
    store.save(&inventory).await.unwrap();
    let host = inventory.host(&db).unwrap().clone();
    let before = inventory.clone();
    inventory.remove_host(&db).unwrap();
    inventory.carry_policy_revisions(&before).unwrap();
    store.save(&inventory).await.unwrap();
    let text = std::fs::read_to_string(dir.0.join("hosts.json")).unwrap();
    assert!(text.contains("\"policyHighWater\": 7"), "{text}");
    let loaded = store.load().await.unwrap();
    assert_eq!(loaded.policy_high_water(), PolicyRevision::new(7));
    let mut added = loaded.clone();
    added.put_host(host).unwrap();
    added.carry_policy_revisions(&loaded).unwrap();
    assert_eq!(added.policy_revision(&db).unwrap().get(), 8);
    store.save(&added).await.unwrap();
    assert_eq!(store.load().await.unwrap(), added);
}

/// A file without the high water, as an older save of version 15 or any
/// older version, takes the highest revision a host holds.
#[tokio::test]
async fn a_file_without_a_high_water_takes_the_highest_revision() {
    use tauminus_domain::PolicyRevision;
    let dir = Dir::new();
    std::fs::create_dir_all(&dir.0).unwrap();
    std::fs::write(
        dir.0.join("hosts.json"),
        r#"{"version": 15, "hosts": [{"id": "a", "label": "a", "address": "a", "policyRevision": 9}, {"id": "b", "label": "b", "address": "b"}]}"#,
    )
    .unwrap();
    let inventory = dir.store().load().await.unwrap();
    assert_eq!(inventory.policy_high_water(), PolicyRevision::new(9));
}

/// A revision of 0 or past 2^53 - 1 was never written: the file is damaged.
#[tokio::test]
async fn a_policy_revision_out_of_range_is_reported_and_kept() {
    let dir = Dir::new();
    std::fs::create_dir_all(&dir.0).unwrap();
    let path = dir.0.join("hosts.json");
    // 2^53, one past the largest revision a file may hold.
    for value in ["0", "9007199254740992", "-1", "\"2\""] {
        let contents = format!(
            r#"{{"version": 15, "hosts": [{{"id": "a", "label": "a", "address": "a", "policyRevision": {value}}}]}}"#
        );
        std::fs::write(&path, &contents).unwrap();
        let result = dir.store().load().await;
        assert!(
            matches!(result, Err(StoreError::Corrupt(_))),
            "{value}: {result:?}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), contents);
    }
    // The high water has the same bounds, and the error says what to do.
    for value in ["0", "9007199254740992"] {
        let contents = format!(
            r#"{{"version": 15, "hosts": [{{"id": "a", "label": "a", "address": "a"}}], "policyHighWater": {value}}}"#
        );
        std::fs::write(&path, &contents).unwrap();
        let result = dir.store().load().await;
        let Err(StoreError::Corrupt(message)) = result else {
            panic!("{value}: {result:?}");
        };
        assert!(message.contains("policy high water"), "{message}");
        assert!(message.contains("set it to a lower value"), "{message}");
    }
}

/// A file saved before policy revisions existed loads with every host at
/// the first revision, and the next save writes the current version.
#[tokio::test]
async fn a_file_without_policy_revisions_loads_at_the_first() {
    use tauminus_domain::PolicyRevision;
    let dir = Dir::new();
    std::fs::create_dir_all(&dir.0).unwrap();
    std::fs::write(
        dir.0.join("hosts.json"),
        r#"{"version": 14, "hosts": [{"id": "a", "label": "a", "address": "a", "tags": ["prod"]}]}"#,
    )
    .unwrap();
    let store = dir.store();
    let inventory = store.load().await.unwrap();
    let id = HostId::parse("a").unwrap();
    assert_eq!(
        inventory.policy_revision(&id).unwrap(),
        PolicyRevision::FIRST
    );
    assert_eq!(
        inventory.guard_policy(&id).unwrap().revision,
        PolicyRevision::FIRST
    );
    store.save(&inventory).await.unwrap();
    let text = std::fs::read_to_string(dir.0.join("hosts.json")).unwrap();
    assert!(!text.contains("policyRevision"), "{text}");
    assert!(text.contains("\"version\": 18"), "{text}");
}

#[tokio::test]
async fn nothing_saved_yet_is_an_empty_list() {
    let dir = Dir::new();
    assert_eq!(dir.store().load().await.unwrap(), Inventory::default());
}

#[tokio::test]
async fn a_damaged_or_newer_file_is_reported_and_kept() {
    let dir = Dir::new();
    std::fs::create_dir_all(&dir.0).unwrap();
    let path = dir.0.join("hosts.json");
    for (label, contents) in [
        ("not json", "{ hosts: ".to_owned()),
        ("newer", r#"{"version": 19, "hosts": []}"#.to_owned()),
        (
            "highlight set id",
            r#"{"version": 8, "hosts": [{"id": "a", "label": "a", "address": "a", "settings": {"triggers": ["no spaces"]}}]}"#.to_owned(),
        ),
        (
            "a highlight set twice",
            r#"{"version": 8, "hosts": [{"id": "a", "label": "a", "address": "a", "settings": {"triggers": ["x", "x"]}}]}"#.to_owned(),
        ),
        (
            "unknown protocol",
            r#"{"version": 5, "hosts": [{"id": "a", "label": "a", "address": "a", "protocol": "rlogin"}]}"#.to_owned(),
        ),
        (
            "unknown encoding",
            r#"{"version": 4, "hosts": [{"id": "a", "label": "a", "address": "a", "settings": {"encoding": "UTF-7"}}]}"#.to_owned(),
        ),
        (
            "startup snippet id",
            r#"{"version": 3, "hosts": [{"id": "a", "label": "a", "address": "a", "startup": ["no spaces"]}]}"#.to_owned(),
        ),
        (
            "startup snippet twice",
            r#"{"version": 3, "hosts": [{"id": "a", "label": "a", "address": "a", "startup": ["s", "s"]}]}"#.to_owned(),
        ),
        (
            "dynamic rule with a destination",
            r#"{"version": 2, "hosts": [{"id": "a", "label": "a", "address": "a", "forwards": [{"id": "f", "label": "f", "kind": "dynamic", "bind": "loopback", "port": 1080, "toHost": "x", "toPort": 1}]}]}"#.to_owned(),
        ),
        (
            "local rule without a destination",
            r#"{"version": 2, "hosts": [{"id": "a", "label": "a", "address": "a", "forwards": [{"id": "f", "label": "f", "kind": "local", "bind": "loopback", "port": 1}]}]}"#.to_owned(),
        ),
        (
            "bad bind address",
            r#"{"version": 2, "hosts": [{"id": "a", "label": "a", "address": "a", "forwards": [{"id": "f", "label": "f", "kind": "dynamic", "bind": "lan", "port": 1}]}]}"#.to_owned(),
        ),
        (
            "rule listed twice",
            r#"{"version": 2, "hosts": [{"id": "a", "label": "a", "address": "a", "forwards": [{"id": "f", "label": "f", "kind": "dynamic", "bind": "any", "port": 1}, {"id": "f", "label": "g", "kind": "dynamic", "bind": "any", "port": 2}]}]}"#.to_owned(),
        ),
        (
            "unknown field",
            r#"{"version": 1, "hosts": [], "vault": {}}"#.to_owned(),
        ),
        (
            "bad address",
            r#"{"version": 1, "hosts": [{"id": "a", "label": "a", "address": "a;b"}]}"#.to_owned(),
        ),
        (
            "bad guard pattern",
            r#"{"version": 1, "hosts": [{"id": "a", "label": "a", "address": "a", "settings": {"guard": {"deny": [" "]}}}]}"#
                .to_owned(),
        ),
        (
            "unknown guard field",
            r#"{"version": 1, "groups": [{"id": "g", "name": "g", "settings": {"guard": {"rules": []}}}]}"#
                .to_owned(),
        ),
        (
            "bad environment name",
            r#"{"version": 1, "hosts": [{"id": "a", "label": "a", "address": "a", "settings": {"env": [{"name": "1X", "value": "v"}]}}]}"#
                .to_owned(),
        ),
        (
            "repeated environment name",
            r#"{"version": 1, "hosts": [{"id": "a", "label": "a", "address": "a", "settings": {"env": [{"name": "X", "value": "1"}, {"name": "X", "value": "2"}]}}]}"#
                .to_owned(),
        ),
        (
            "dangling group",
            r#"{"version": 1, "hosts": [{"id": "a", "label": "a", "address": "a", "group": "g"}]}"#
                .to_owned(),
        ),
    ] {
        std::fs::write(&path, &contents).unwrap();
        let result = dir.store().load().await;
        assert!(
            matches!(result, Err(StoreError::Corrupt(_))),
            "{label}: {result:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            contents,
            "{label}: untouched"
        );
    }
}

/// A right-to-left mark, as Hebrew and Arabic input methods type, in a
/// saved label: it loads as it was saved.
#[tokio::test]
async fn a_label_with_a_direction_mark_loads() {
    let dir = Dir::new();
    std::fs::create_dir_all(&dir.0).unwrap();
    std::fs::write(
        dir.0.join("hosts.json"),
        "{\"version\": 1, \"hosts\": [{\"id\": \"a\", \"label\": \"\u{5e9}\u{5e8}\u{5ea}\u{200f} 1\", \"address\": \"a\"}]}",
    )
    .unwrap();
    let inventory = dir.store().load().await.unwrap();
    assert_eq!(inventory.hosts().count(), 1);
}

#[tokio::test]
async fn a_relative_identity_agent_is_reported_and_kept() {
    let dir = Dir::new();
    std::fs::create_dir_all(&dir.0).unwrap();
    let path = dir.0.join("hosts.json");
    let contents = r#"{"version": 11, "hosts": [{"id": "a", "label": "a", "address": "a", "settings": {"identityAgent": "agent.sock"}}]}"#;
    std::fs::write(&path, contents).unwrap();
    let result = dir.store().load().await;
    assert!(matches!(result, Err(StoreError::Corrupt(_))), "{result:?}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), contents);
}

#[tokio::test]
async fn an_oversized_file_is_refused_before_it_is_read() {
    let dir = Dir::new();
    std::fs::create_dir_all(&dir.0).unwrap();
    let file = std::fs::File::create(dir.0.join("hosts.json")).unwrap();
    file.set_len(MAX_FILE + 1).unwrap();
    assert!(matches!(
        dir.store().load().await,
        Err(StoreError::Corrupt(_))
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn the_file_is_private_to_the_user() {
    use std::os::unix::fs::PermissionsExt;
    let dir = Dir::new();
    dir.store().save(&rich()).await.unwrap();
    let mode = std::fs::metadata(dir.0.join("hosts.json"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[cfg(unix)]
#[tokio::test]
async fn a_failed_write_leaves_the_old_file_and_no_temp_file() {
    use std::os::unix::fs::PermissionsExt;
    let dir = Dir::new();
    let store = dir.store();
    store.save(&Inventory::default()).await.unwrap();
    let before = std::fs::read(dir.0.join("hosts.json")).unwrap();
    // A directory the store cannot write into makes the write fail.
    std::fs::set_permissions(&dir.0, std::fs::Permissions::from_mode(0o500)).unwrap();
    let result = store.save(&rich()).await;
    std::fs::set_permissions(&dir.0, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(matches!(result, Err(StoreError::Io(_))), "{result:?}");
    assert_eq!(std::fs::read(dir.0.join("hosts.json")).unwrap(), before);
    let leftovers: Vec<_> = std::fs::read_dir(&dir.0)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty());
}

#[tokio::test]
async fn a_change_made_elsewhere_is_not_overwritten() {
    let dir = Dir::new();
    let first = dir.store();
    let second = dir.store();
    first.load().await.unwrap();
    second.load().await.unwrap();
    first.save(&rich()).await.unwrap();
    // The second window still holds the empty list it read.
    let result = second.save(&Inventory::default()).await;
    assert!(matches!(result, Err(StoreError::Conflict)), "{result:?}");
    assert_eq!(
        second.load().await.unwrap(),
        rich(),
        "the first window's change survives"
    );
    // After reloading, the second window may save again.
    second.save(&Inventory::default()).await.unwrap();
}

/// Where racing saves meet: how many reached the point after their
/// version check.
type Meeting = Arc<(Mutex<usize>, std::sync::Condvar)>;

/// A store whose saves stop after their version check until another save
/// reaches `at` too, or `wait` passes.
fn paused(path: PathBuf, at: &Meeting, wait: std::time::Duration) -> JsonHostStore {
    let mut store = JsonHostStore::new(path);
    let at = Arc::clone(at);
    store.file.pause = Pause(Some(Arc::new(move || {
        let (count, arrived) = &*at;
        let mut count = count.lock().unwrap();
        *count += 1;
        arrived.notify_all();
        let _ = arrived.wait_timeout_while(count, wait, |n| *n < 2).unwrap();
    })));
    store
}

/// Two stores on one file, each holding its save between the version
/// check and the rename until the other's save gets there too. The
/// writers' lock keeps the second out until the first has renamed, so it
/// sees the new file and fails: one save lands, at the version both read.
#[tokio::test]
async fn two_stores_saving_at_once_land_one_save() {
    let wait = std::time::Duration::from_millis(100);
    for round in 0..20 {
        let dir = Dir::new();
        let path = dir.0.join("hosts.json");
        let at = Meeting::default();
        let first = Window::new(paused(path.clone(), &at, wait));
        let second = Window::new(paused(path.clone(), &at, wait));
        first.load().await.unwrap();
        second.load().await.unwrap();
        let (one, two) = (rich(), Inventory::default());
        let (a, b) = tokio::join!(first.save(&one), second.save(&two));
        let landed = match (&a, &b) {
            (Ok(()), Err(StoreError::Conflict)) => one,
            (Err(StoreError::Conflict), Ok(())) => two,
            _ => panic!("round {round}: {a:?} and {b:?}"),
        };
        assert_eq!(dir.store().load().await.unwrap(), landed, "round {round}");
        // The losing save never got past its check.
        assert_eq!(*at.0.lock().unwrap(), 1, "round {round}");
    }
}

/// A save waits for a writer holding the lock and goes on once it drops.
#[tokio::test]
async fn a_save_waits_for_the_writer_holding_the_lock() {
    let dir = Dir::new();
    let path = dir.0.join("hosts.json");
    let store = dir.store();
    store.load().await.unwrap();
    let held = lock_writers(&path, "host list").unwrap();
    let pause = std::time::Duration::from_millis(150);
    let release = std::thread::spawn(move || {
        #[expect(
            clippy::disallowed_methods,
            reason = "a plain thread, never an async worker"
        )]
        std::thread::sleep(pause);
        drop(held);
    });
    let started = std::time::Instant::now();
    store.save(&rich()).await.unwrap();
    assert!(started.elapsed() >= pause, "{:?}", started.elapsed());
    release.join().unwrap();
    assert_eq!(dir.store().load().await.unwrap(), rich());
}

#[tokio::test]
async fn timed_host_import_cannot_publish_after_the_writer_lock_is_released() {
    let dir = Dir::new();
    let path = dir.0.join("hosts.json");
    let store = JsonHostStore::new(path.clone());
    let (_, read) = store.load().await.unwrap();
    let held = lock_writers(&path, "host list").unwrap();
    let until = tokio::time::Instant::now() + std::time::Duration::from_millis(50);
    let result = store.save_by(&rich(), read, until.into()).await;
    assert!(matches!(result, Err(StoreError::Io(e)) if e.kind() == std::io::ErrorKind::TimedOut));
    drop(held);
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(!path.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_timed_import_can_retry_while_the_first_writer_holds_the_migration_notice() {
    let dir = Dir::new();
    let path = dir.0.join("hosts.json");
    let (reached, ready) = tokio::sync::oneshot::channel();
    let reached = Mutex::new(Some(reached));
    let (release, hold) = std::sync::mpsc::channel();
    let hold = Mutex::new(hold);
    let store = JsonHostStore::new(path.clone()).with_clock(move || {
        if let Some(reached) = reached.lock().unwrap().take() {
            let _ = reached.send(());
            hold.lock()
                .unwrap()
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
        }
        42
    });
    store.notice.lock().unwrap().unstored = Some(TmuxReport {
        identity: "migration".into(),
        generation: 42,
        items: Vec::new(),
    });
    let write = |store: JsonHostStore| {
        tokio::spawn(async move {
            store
                .save_by(
                    &rich(),
                    StoreVersion(None),
                    (tokio::time::Instant::now() + std::time::Duration::from_millis(250)).into(),
                )
                .await
        })
    };
    let first = write(store.clone());
    ready.await.unwrap();
    let first_result = first.await.unwrap();
    assert!(matches!(first_result, Err(StoreError::Io(e)) if ImportExpired::matches(&e)));
    {
        let attempt = write(store);
        let result = tokio::time::timeout(std::time::Duration::from_secs(1), attempt)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(result, Err(StoreError::Io(e)) if ImportExpired::matches(&e)));
    }
    let sidecar = dir.0.join("hosts.json.tmux-notice.json");
    assert!(!path.exists());
    assert!(!sidecar.exists());
    // The first writer resumes past its deadline: it publishes neither the
    // host file nor the migration notice beside it.
    release.send(()).unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(60)).await;
    assert!(!path.exists());
    assert!(!sidecar.exists(), "no notice after \"nothing was saved\"");
}

/// A timed import that stalls after writing its temporary files, past its
/// deadline, renames neither of them once it resumes: the host file and the
/// migration notice beside it keep their bytes, and no temporary file stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_timed_import_stalled_while_preparing_publishes_neither_file() {
    let dir = Dir::new();
    let path = dir.0.join("hosts.json");
    let sidecar = dir.0.join("hosts.json.tmux-notice.json");
    dir.store().save(&rich()).await.unwrap();
    let older = TmuxReport {
        identity: "older".into(),
        generation: 7,
        items: Vec::new(),
    };
    std::fs::write(&sidecar, notice_sidecar_bytes(&older).unwrap()).unwrap();
    let (hosts_before, notice_before) = (
        std::fs::read(&path).unwrap(),
        std::fs::read(&sidecar).unwrap(),
    );
    let mut store = JsonHostStore::new(path.clone()).with_clock(|| 42);
    let (reached, ready) = tokio::sync::oneshot::channel();
    let reached = Mutex::new(Some(reached));
    let (release, hold) = std::sync::mpsc::channel::<()>();
    let hold = Mutex::new(hold);
    store.file.staged = Pause(Some(Arc::new(move || {
        if let Some(reached) = reached.lock().unwrap().take() {
            let _ = reached.send(());
        }
        let _ = hold
            .lock()
            .unwrap()
            .recv_timeout(std::time::Duration::from_secs(5));
    })));
    let (_, version) = store.load().await.unwrap();
    store.notice.lock().unwrap().unstored = Some(TmuxReport {
        identity: "migration".into(),
        generation: 42,
        items: Vec::new(),
    });
    let worker = tokio::spawn(async move {
        let deadline = ImportDeadline::from(
            tokio::time::Instant::now() + std::time::Duration::from_millis(250),
        );
        let result = store
            .save_by(&Inventory::default(), version, deadline)
            .await;
        (store, result)
    });
    ready.await.unwrap();
    let temps = || {
        std::fs::read_dir(&dir.0)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .count()
    };
    assert_eq!(
        temps(),
        2,
        "both temporary files are written before admission"
    );
    let (store, result) = worker.await.unwrap();
    assert!(matches!(result, Err(StoreError::Io(e)) if ImportExpired::matches(&e)));
    // The worker resumes past the deadline and is refused its admission.
    release.send(()).unwrap();
    let wait = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while temps() > 0 && tokio::time::Instant::now() < wait {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    // Taking the writers' lock waits for the worker to let it go.
    drop(lock_writers(&path, "host list").unwrap());
    assert_eq!(std::fs::read(&path).unwrap(), hosts_before);
    assert_eq!(
        std::fs::read(&sidecar).unwrap(),
        notice_before,
        "no notice after \"nothing was saved\""
    );
    assert_eq!(temps(), 0, "the refused save removes its temporary files");
    drop(store);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_import_retry_returns_the_writer_lock_timeout_before_the_notice_is_released() {
    let dir = Dir::new();
    let path = dir.0.join("hosts.json");
    dir.store().save(&rich()).await.unwrap();
    let store = Arc::new(JsonHostStore::new(path.clone()));
    let book = tauminus_app::HostBook::open(store.clone()).await.unwrap();
    let (ready, held) = tokio::sync::oneshot::channel();
    let (release, done) = std::sync::mpsc::channel();
    let worker = tokio::task::spawn_blocking(move || {
        let _writer = lock_writers(&path, "host list").unwrap();
        let _notice = store.notice.lock().unwrap();
        ready.send(()).unwrap();
        let _ = done.recv_timeout(LOCK_WAIT * 4);
    });
    held.await.unwrap();
    let entry = tauminus_app::ports::ConfigHost {
        alias: "retry".into(),
        hostname: "retry.test".into(),
        ..Default::default()
    };
    let until = tokio::time::Instant::now() + LOCK_WAIT * 5;
    let result = tokio::time::timeout(
        LOCK_WAIT * 2,
        book.import_entries_by("Imported", vec![entry], until),
    )
    .await;
    release.send(()).unwrap();
    worker.await.unwrap();
    let error = result
        .expect("a pre-write failure must not wait for the notice")
        .unwrap_err();
    assert!(
        matches!(error, tauminus_app::HostBookError::Store(StoreError::Io(e)) if e.kind() == std::io::ErrorKind::TimedOut && !ImportPublicationUncertain::matches(&e))
    );
    assert_eq!(book.snapshot().await, rich());
    assert_eq!(dir.store().load().await.unwrap(), rich());
}

#[test]
fn an_ordinary_edit_reports_the_version_renamed_before_a_failed_flush() {
    let dir = Dir::new();
    let path = dir.0.join("hosts.json");
    let result = write_atomic_by(
        &path,
        b"group deleted",
        "ordinary-flush",
        &Gate::new(None),
        |_| Err(std::io::Error::other("directory flush failed")),
    );
    assert!(
        matches!(result, Err(StoreError::Io(e)) if ImportPublicationUncertain::published_version(&e) == Some(StoreVersion(Some(fingerprint(b"group deleted")))))
    );
    assert_eq!(std::fs::read(path).unwrap(), b"group deleted");
}

#[test]
fn a_directory_flush_error_reports_possible_publication_and_leaves_the_new_file() {
    let dir = Dir::new();
    let path = dir.0.join("hosts.json");
    let gate = AtomicBool::new(false);
    let until = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    let result = write_atomic_by(
        &path,
        b"new list",
        "flush-test",
        &Gate::new(Some(Commit {
            until,
            admission: &gate,
            staged: &Pause::default(),
            admitted: &Pause::default(),
        })),
        |_| Err(std::io::Error::other("directory flush failed")),
    );
    assert!(
        matches!(result, Err(StoreError::Io(e)) if ImportPublicationUncertain::published_version(&e) == Some(StoreVersion(Some(fingerprint(b"new list")))))
    );
    assert_eq!(std::fs::read(&path).unwrap(), b"new list");
}

#[tokio::test]
async fn an_admitted_rename_signals_finalizing_then_reports_its_actual_result() {
    for fail in [false, true] {
        let dir = Dir::new();
        let path = dir.0.join("hosts.json");
        let mut store = JsonHostStore::new(path.clone());
        let (release, gate) = std::sync::mpsc::channel();
        let gate = Mutex::new(gate);
        store.file.admitted = Pause(Some(Arc::new(move || {
            gate.lock()
                .unwrap()
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
        })));
        let (_, version) = store.load().await.unwrap();
        let deadline = ImportDeadline::from(
            tokio::time::Instant::now() + std::time::Duration::from_millis(250),
        );
        let finalizing = Arc::clone(&deadline.finalizing);
        let task = tokio::spawn(async move { store.save_by(&rich(), version, deadline).await });
        tokio::time::timeout(std::time::Duration::from_secs(2), finalizing.notified())
            .await
            .unwrap();
        assert!(!task.is_finished());
        assert!(!path.exists());
        if fail {
            std::fs::create_dir(&path).unwrap();
        }
        release.send(()).unwrap();
        assert_eq!(task.await.unwrap().is_err(), fail);
        if !fail {
            assert_eq!(dir.store().load().await.unwrap(), rich());
        }
    }
}

/// A lock held past the wait fails the save with a time-out and writes
/// nothing.
#[tokio::test]
async fn a_save_gives_up_when_the_lock_stays_held() {
    let dir = Dir::new();
    let path = dir.0.join("hosts.json");
    let store = dir.store();
    store.load().await.unwrap();
    let held = lock_writers(&path, "host list").unwrap();
    let started = std::time::Instant::now();
    let result = store.save(&rich()).await;
    let waited = started.elapsed();
    assert!(
        matches!(&result, Err(StoreError::Io(e)) if e.kind() == std::io::ErrorKind::TimedOut),
        "{result:?}"
    );
    // At least the wait, and bounded; loaded CI runners oversleep.
    assert!(waited >= LOCK_WAIT && waited < LOCK_WAIT * 10, "{waited:?}");
    assert!(!path.exists(), "nothing was written");
    drop(held);
    store.save(&rich()).await.unwrap();
}

/// The sync review list takes the same lock.
#[tokio::test]
async fn the_trust_store_waits_for_the_lock_too() {
    let dir = Dir::new();
    let path = dir.0.join("trust.json");
    let store = JsonTrustStore::new(path.clone());
    let (approvals, read) = store.load().await.unwrap();
    let held = lock_writers(&path, "sync review list").unwrap();
    let result = store.save(&approvals, read).await;
    assert!(
        matches!(&result, Err(StoreError::Io(e)) if e.kind() == std::io::ErrorKind::TimedOut),
        "{result:?}"
    );
    drop(held);
    store.save(&approvals, read).await.unwrap();
}

/// A save is checked against the version its caller read: a load the
/// caller did not take in, here one by another caller of the same store,
/// lets no stale save through.
#[tokio::test]
async fn a_save_checks_the_version_its_caller_read() {
    let dir = Dir::new();
    let store = JsonHostStore::new(dir.0.join("hosts.json"));
    let (_, read) = store.load().await.unwrap();
    let other = dir.store();
    other.load().await.unwrap();
    other.save(&rich()).await.unwrap();
    // The same store reads the new file, and the caller that read the
    // empty one saves against what it read.
    let (newer, _) = store.load().await.unwrap();
    assert_eq!(newer, rich());
    let result = store.save(&Inventory::default(), read).await;
    assert!(matches!(result, Err(StoreError::Conflict)), "{result:?}");
    assert_eq!(dir.store().load().await.unwrap(), rich());
}

/// A file that does not parse is never replaced by a save made against
/// the version read before it.
#[tokio::test]
async fn a_file_that_does_not_parse_is_not_saved_over() {
    let dir = Dir::new();
    let store = JsonHostStore::new(dir.0.join("hosts.json"));
    let (_, read) = store.load().await.unwrap();
    let written = store.save(&rich(), read).await.unwrap();
    std::fs::write(dir.0.join("hosts.json"), b"{ not json").unwrap();
    assert!(matches!(store.load().await, Err(StoreError::Corrupt(_))));
    let result = store.save(&Inventory::default(), written).await;
    assert!(matches!(result, Err(StoreError::Conflict)), "{result:?}");
    assert_eq!(
        std::fs::read(dir.0.join("hosts.json")).unwrap(),
        b"{ not json"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn the_directory_is_private_too() {
    use std::os::unix::fs::PermissionsExt;
    let dir = Dir::new();
    let store = Window::new(JsonHostStore::new(dir.0.join("nested/hosts.json")));
    store.save(&rich()).await.unwrap();
    let mode = std::fs::metadata(dir.0.join("nested"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o700);
}

#[test]
fn new_ids_are_valid_and_distinct() {
    let store = JsonHostStore::new(PathBuf::from("unused"));
    let ids: std::collections::HashSet<String> = (0..1000).map(|_| store.new_id()).collect();
    assert_eq!(ids.len(), 1000);
    assert!(
        ids.iter()
            .all(|id| HostId::parse(id).is_ok() && id.len() == 32)
    );
}

#[tokio::test]
async fn a_list_too_large_to_load_again_is_not_saved() {
    let dir = Dir::new();
    let store = dir.store();
    store.save(&rich()).await.unwrap();
    let before = std::fs::read(dir.0.join("hosts.json")).unwrap();
    // Every field at its limit: about 2 KB per host, so 10 000 of them
    // exceed what `load` accepts.
    let tags: Vec<Tag> = (0..tauminus_domain::MAX_TAGS)
        .map(|t| Tag::parse(&format!("{t:02}{}", "t".repeat(30))).unwrap())
        .collect();
    let hosts: Vec<Host> = (0..tauminus_domain::MAX_HOSTS)
        .map(|i| {
            let mut h = Host::new(
                HostId::parse(&format!("{i:064}")).unwrap(),
                Label::parse(&format!("{i:0128}")).unwrap(),
                HostName::parse(&format!("{}.example.com", "a".repeat(60))).unwrap(),
            );
            h.set_tags(tags.clone()).unwrap();
            h
        })
        .collect();
    let huge = Inventory::new(vec![], hosts).unwrap();
    assert!(matches!(store.save(&huge).await, Err(StoreError::Io(_))));
    assert_eq!(std::fs::read(dir.0.join("hosts.json")).unwrap(), before);
}

mod snippet_file {
    use tauminus_app::ports::{SnippetStore, StoreError};
    use tauminus_domain::{Label, Library, Snippet, SnippetId};

    use super::Dir;
    use crate::JsonSnippetStore;

    fn snippet(id: &str, folder: Option<&str>, body: &str) -> Snippet {
        Snippet::new(
            SnippetId::parse(id).unwrap(),
            Label::parse(id).unwrap(),
            folder.map(|f| Label::parse(f).unwrap()),
            body.to_owned(),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn a_library_loads_back_as_saved() {
        let dir = Dir::new();
        let store = JsonSnippetStore::new(dir.0.join("snippets.json"));
        assert_eq!(store.load().await.unwrap(), Library::default());
        let library = Library::new(vec![
            snippet("logs", Some("Ops"), "journalctl -u {{unit:nginx}} -f"),
            snippet("disk", None, "df -h\nfree -m\n"),
        ])
        .unwrap();
        store.save(&library).await.unwrap();
        assert_eq!(store.load().await.unwrap(), library);
        assert_eq!(store.new_id().len(), 32);
    }

    #[tokio::test]
    async fn a_bad_or_newer_file_is_reported_and_kept() {
        let dir = Dir::new();
        std::fs::create_dir_all(&dir.0).unwrap();
        let path = dir.0.join("snippets.json");
        for (label, contents) in [
            ("newer", r#"{"version": 2}"#),
            (
                "blank body",
                r#"{"version": 1, "snippets": [{"id": "a", "name": "a", "body": "  "}]}"#,
            ),
            (
                "twice",
                r#"{"version": 1, "snippets": [{"id": "a", "name": "a", "body": "x"}, {"id": "a", "name": "b", "body": "y"}]}"#,
            ),
            (
                "unknown field",
                r#"{"version": 1, "snippets": [{"id": "a", "name": "a", "body": "x", "run": true}]}"#,
            ),
        ] {
            std::fs::write(&path, contents).unwrap();
            let store = JsonSnippetStore::new(path.clone());
            assert!(
                matches!(store.load().await, Err(StoreError::Corrupt(_))),
                "{label}"
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), contents, "{label}");
        }
    }

    #[tokio::test]
    async fn a_change_from_another_window_is_not_overwritten() {
        let dir = Dir::new();
        let path = dir.0.join("snippets.json");
        let one = JsonSnippetStore::new(path.clone());
        let two = JsonSnippetStore::new(path);
        one.load().await.unwrap();
        two.load().await.unwrap();
        let library = Library::new(vec![snippet("a", None, "true")]).unwrap();
        one.save(&library).await.unwrap();
        assert!(matches!(
            two.save(&Library::default()).await,
            Err(StoreError::Conflict)
        ));
    }
}

#[tokio::test]
async fn a_mosh_host_loads_back_at_the_current_version() {
    use tauminus_domain::Protocol;
    let dir = Dir::new();
    let store = dir.store();
    let mut inventory = rich();
    let mut host = inventory
        .host(&HostId::parse("db1").unwrap())
        .unwrap()
        .clone();
    host.protocol = Protocol::Mosh;
    inventory.put_host(host).unwrap();
    store.save(&inventory).await.unwrap();
    let bytes = std::fs::read(dir.0.join("hosts.json")).unwrap();
    let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(json["version"], format::VERSION);
    assert_eq!(store.load().await.unwrap(), inventory);
}

#[tokio::test]
async fn the_review_list_is_parsed_again_only_when_its_bytes_change() {
    let dir = Dir::new();
    let path = dir.0.join("sync-review.json");
    let here = JsonTrustStore::new(path.clone());
    let other = JsonTrustStore::new(path);
    let (empty, version) = here.load().await.unwrap();
    assert!(empty.is_empty());
    let mut notes = Approvals::new();
    notes.insert(
        tauminus_app::trust::Subject::Host(HostId::parse("h").unwrap()),
        None,
    );
    let (_, theirs) = other.load().await.unwrap();
    other.save(&notes, theirs).await.unwrap();
    // Saving what was read before the other window's save is refused,
    // whatever was loaded since.
    let (first, now) = here.load().await.unwrap();
    assert_eq!(*first, notes, "another window's save is seen");
    assert!(matches!(
        here.save(&Approvals::new(), version).await,
        Err(StoreError::Conflict)
    ));
    let (again, _) = here.load().await.unwrap();
    assert!(Arc::ptr_eq(&first, &again), "same bytes, no parse");
    here.save(&Approvals::new(), now).await.unwrap();
    assert!(here.load().await.unwrap().0.is_empty());
}

fn rule_with_project(project: Option<&str>) -> tauminus_domain::ForwardRule {
    use tauminus_domain::{
        Bind, BindAddress, Destination, Forward, ForwardId, ForwardRule, ProjectId,
    };
    ForwardRule {
        id: ForwardId::parse("pg").unwrap(),
        label: Label::parse("pg").unwrap(),
        forward: Forward::Local {
            bind: Bind {
                address: BindAddress::Loopback,
                port: 5432,
            },
            to: Destination::new(HostName::parse("db.internal").unwrap(), 5432).unwrap(),
        },
        auto_start: true,
        project: project.map(|p| ProjectId::parse(p).unwrap()),
    }
}

#[tokio::test]
async fn a_rule_s_project_loads_back_and_a_rule_without_one_writes_no_field() {
    let dir = Dir::new();
    let store = dir.store();
    let mut inventory = rich();
    let mut host = inventory
        .host(&HostId::parse("db1").unwrap())
        .unwrap()
        .clone();
    host.forwards = vec![rule_with_project(Some("web-app"))];
    inventory.put_host(host.clone()).unwrap();
    store.save(&inventory).await.unwrap();
    let text = std::fs::read_to_string(dir.0.join("hosts.json")).unwrap();
    assert!(text.contains("\"project\": \"web-app\""), "{text}");
    assert_eq!(store.load().await.unwrap(), inventory);

    host.forwards = vec![rule_with_project(None)];
    inventory.put_host(host).unwrap();
    store.save(&inventory).await.unwrap();
    let text = std::fs::read_to_string(dir.0.join("hosts.json")).unwrap();
    assert!(!text.contains("project"), "{text}");
    assert_eq!(store.load().await.unwrap(), inventory);
}

#[tokio::test]
async fn a_file_of_the_previous_version_loads_with_no_project_and_saves_at_the_next() {
    let dir = Dir::new();
    std::fs::create_dir_all(&dir.0).unwrap();
    let path = dir.0.join("hosts.json");
    std::fs::write(
        &path,
        r#"{"version": 13, "hosts": [{"id": "a", "label": "a", "address": "a", "forwards": [{"id": "pg", "label": "pg", "kind": "local", "bind": "loopback", "port": 5432, "toHost": "db.internal", "toPort": 5432, "autoStart": true}]}]}"#,
    )
    .unwrap();
    let store = dir.store();
    let loaded = store.load().await.unwrap();
    let host = loaded.host(&HostId::parse("a").unwrap()).unwrap();
    assert_eq!(host.forwards, vec![rule_with_project(None)]);
    store.save(&loaded).await.unwrap();
    let json: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(json["version"], format::VERSION);
    assert_eq!(store.load().await.unwrap(), loaded);
}

#[tokio::test]
async fn an_ipv6_address_an_earlier_build_accepted_loads_beside_the_other_hosts_and_can_be_corrected()
 {
    // Written as builds before the standard library's IPv6 check saved it:
    // `1:2:3` and its kin passed the looser check they had.
    let dir = Dir::new();
    std::fs::create_dir_all(&dir.0).unwrap();
    let path = dir.0.join("hosts.json");
    std::fs::write(
        &path,
        r#"{"version": 13, "hosts": [
            {"id": "old", "label": "old", "address": "1:2:3", "settings": {
                "jumps": ["ops@[1:2:3:4:5:6:7]:2222"],
                "route": {"kind": "socks5", "host": "1:2:3:4:5:6:7:8:9", "port": 1080}},
             "forwards": [{"id": "pg", "label": "pg", "kind": "local", "bind": "loopback", "port": 5432, "toHost": ":1:2", "toPort": 5432, "autoStart": false}]},
            {"id": "db", "label": "db", "address": "db.internal"}
        ]}"#,
    )
    .unwrap();
    let store = dir.store();
    let loaded = store.load().await.unwrap();
    let id = |id: &str| HostId::parse(id).unwrap();
    assert_eq!(
        loaded.host(&id("db")).unwrap().address.as_str(),
        "db.internal"
    );
    let old = loaded.host(&id("old")).unwrap();
    assert_eq!(old.address.as_str(), "1:2:3");
    assert_eq!(
        old.settings.jumps.as_deref().unwrap()[0].to_string(),
        "ops@[1:2:3:4:5:6:7]:2222"
    );
    assert!(matches!(
        &old.settings.route,
        Some(Route::Socks5 { host, port: 1080 }) if host.as_str() == "1:2:3:4:5:6:7:8:9"
    ));
    assert!(matches!(
        &old.forwards[0].forward,
        tauminus_domain::Forward::Local { to, .. } if to.host.as_str() == ":1:2"
    ));
    // New input still refuses it, so the editor asks for a valid address.
    assert!(HostName::parse("1:2:3").is_err());

    // Saved as it was, it loads again.
    store.save(&loaded).await.unwrap();
    assert_eq!(store.load().await.unwrap(), loaded);

    // Corrected, it saves and loads like any other host.
    let mut fixed = loaded.clone();
    let mut host = old.clone();
    host.address = HostName::parse("2001:db8::3").unwrap();
    fixed.put_host(host).unwrap();
    store.save(&fixed).await.unwrap();
    let reloaded = store.load().await.unwrap();
    assert_eq!(reloaded, fixed);
    assert_eq!(
        reloaded.host(&id("old")).unwrap().address.as_str(),
        "2001:db8::3"
    );
}

#[tokio::test]
async fn a_file_one_version_newer_than_the_build_is_refused_and_left_as_it_is() {
    let dir = Dir::new();
    std::fs::create_dir_all(&dir.0).unwrap();
    let path = dir.0.join("hosts.json");
    let contents = r#"{"version": 19, "hosts": [{"id": "a", "label": "a", "address": "a", "forwards": [{"id": "pg", "label": "pg", "kind": "dynamic", "bind": "loopback", "port": 1080, "project": "web-app"}]}]}"#;
    std::fs::write(&path, contents).unwrap();
    let result = dir.store().load().await;
    let Err(StoreError::Corrupt(message)) = result else {
        panic!("{result:?}");
    };
    assert!(message.contains("update Tauminus"), "{message}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), contents);
}

#[tokio::test]
async fn a_project_id_that_is_not_an_id_is_reported_and_kept() {
    let dir = Dir::new();
    std::fs::create_dir_all(&dir.0).unwrap();
    let path = dir.0.join("hosts.json");
    let contents = r#"{"version": 14, "hosts": [{"id": "a", "label": "a", "address": "a", "forwards": [{"id": "pg", "label": "pg", "kind": "dynamic", "bind": "loopback", "port": 1080, "project": "no spaces"}]}]}"#;
    std::fs::write(&path, contents).unwrap();
    assert!(matches!(
        dir.store().load().await,
        Err(StoreError::Corrupt(_))
    ));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), contents);
}

mod project_file {
    use tauminus_app::ports::{ProjectStore, StoreError};
    use tauminus_domain::{
        HostId, HostPath, HostRef, Label, OsFamily, Project, ProjectId, ProjectList, ProjectOrigin,
    };

    use super::Dir;
    use crate::JsonProjectStore;

    fn add(list: &mut ProjectList, id: &str, host: HostRef, path: &str, origin: ProjectOrigin) {
        list.add(
            ProjectId::parse(id).unwrap(),
            host,
            HostPath::parse_stored(path).unwrap(),
            Label::parse(id).unwrap(),
            origin,
        )
        .unwrap();
    }

    fn sample() -> ProjectList {
        let mut list = ProjectList::default();
        let web = HostRef::Saved(HostId::parse("web").unwrap());
        add(
            &mut list,
            "a",
            HostRef::Local,
            "/home/me/work",
            ProjectOrigin::Manual,
        );
        add(
            &mut list,
            "b",
            web.clone(),
            "/srv/App",
            ProjectOrigin::herdr("team space").unwrap(),
        );
        add(
            &mut list,
            "c",
            web,
            "/srv/api",
            ProjectOrigin::AssignSession,
        );
        // A host that is not in hosts.json: the file keeps its projects.
        add(
            &mut list,
            "d",
            HostRef::Saved(HostId::parse("ghost").unwrap()),
            r"c:/Work/App",
            ProjectOrigin::Manual,
        );
        list
    }

    fn json(path: &std::path::Path) -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    #[tokio::test]
    async fn confirmed_session_mapping_survives_reopen_and_cd_until_removed() {
        use std::sync::Arc;
        use tauminus_app::inventory::{AssignmentError, PlacementSource, SessionAssignments};
        use tauminus_domain::{
            DiscoveredSession, Placement, RuntimeId, RuntimeInstance, SessionKey, Window, place,
        };

        let dir = Dir::new();
        let path = dir.0.join("projects.json");
        let store = JsonProjectStore::new(path.clone());
        store.load().await.unwrap();
        store.save(&sample()).await.unwrap();
        let open = || {
            SessionAssignments::new(
                Arc::new(JsonProjectStore::new(path.clone())),
                Arc::new(crate::state::SqliteStateStore::open(&dir.0).unwrap().store),
            )
        };
        let key = SessionKey::new(
            HostRef::Saved(HostId::parse("web").unwrap()),
            RuntimeInstance::tmux(10, 20),
            RuntimeId::parse("$2").unwrap(),
        );
        let chosen = ProjectId::parse("c").unwrap();
        let automatic = ProjectId::parse("b").unwrap();
        let mut session = DiscoveredSession {
            key: key.clone(),
            name: "build".into(),
            os: OsFamily::Posix,
            home: None,
            windows: vec![Window {
                index: 0,
                id: Some(0),
                name: "editor".into(),
                start_dir: Some("/srv/App".into()),
                current_dir: Some("/srv/App".into()),
            }],
        };
        {
            let assignments = open();
            for foreign in ["a", "d", "home", "missing"] {
                assert!(matches!(
                    assignments
                        .set(&key, Some(&ProjectId::parse(foreign).unwrap()))
                        .await,
                    Err(AssignmentError::WrongHost)
                ));
            }
            assert!(assignments.load().await.unwrap().confirmed.is_empty());
            assignments.set(&key, Some(&chosen)).await.unwrap();
        }

        let assignments = open();
        session.windows[0].current_dir = Some("/elsewhere".into());
        let input = assignments.load().await.unwrap();
        assert_eq!(
            place(&session, &input.projects, &input.confirmed),
            Placement::Project {
                id: chosen,
                confirmed: true
            }
        );
        let mut different_server = session.clone();
        different_server.key.instance = RuntimeInstance::tmux(10, 21);
        assert_eq!(
            place(&different_server, &input.projects, &input.confirmed),
            Placement::Project {
                id: automatic.clone(),
                confirmed: false
            }
        );
        assignments.set(&key, None).await.unwrap();
        drop(assignments);
        let input = open().load().await.unwrap();
        assert_eq!(
            place(&session, &input.projects, &input.confirmed),
            Placement::Project {
                id: automatic,
                confirmed: false
            }
        );
    }

    #[tokio::test]
    async fn a_list_loads_back_as_saved_at_version_1() {
        let dir = Dir::new();
        let path = dir.0.join("projects.json");
        let store = JsonProjectStore::new(path.clone());
        assert_eq!(store.load().await.unwrap(), ProjectList::default());
        let list = sample();
        store.save(&list).await.unwrap();
        let json = json(&path);
        assert_eq!(json["version"], 1);
        assert_eq!(json["projects"][0]["host"], "ghost");
        assert_eq!(json["projects"][0]["path"], r"C:\Work\App");
        assert_eq!(json["projects"][1]["origin"]["kind"], "herdr");
        let again = JsonProjectStore::new(path);
        let loaded = again.load().await.unwrap();
        assert_eq!(loaded, list);
        let p = loaded.get(&ProjectId::parse("d").unwrap()).unwrap();
        assert_eq!(p.path.family(), OsFamily::Windows);
        assert_eq!(store.new_id().len(), 32);
    }

    #[tokio::test]
    async fn the_projects_section_holds_no_record_of_this_computer() {
        let dir = Dir::new();
        let path = dir.0.join("projects.json");
        let store = JsonProjectStore::new(path.clone());
        store.load().await.unwrap();
        let list = sample();
        store.save(&list).await.unwrap();
        let json = json(&path);
        let synced = json["projects"].as_array().unwrap();
        assert_eq!(synced.len(), 3);
        assert!(synced.iter().all(|p| p["host"].is_string()));
        assert!(!json["projects"].to_string().contains("/home/me"));
        assert_eq!(json["local"].as_array().unwrap().len(), 1);
        assert_eq!(json["local"][0]["path"], "/home/me/work");
        // What sync reads, and a merge written back through it.
        let loaded = store.load().await.unwrap();
        let ids: Vec<_> = loaded.synced().map(|p| p.id.to_string()).collect();
        assert_eq!(ids, ["d", "b", "c"]);
        let mut merged = loaded.clone();
        merged.replace_synced(Vec::<Project>::new()).unwrap();
        store.save(&merged).await.unwrap();
        let after = JsonProjectStore::new(dir.0.join("projects.json"));
        let kept = after.load().await.unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept.local().count(), 1);
    }

    #[tokio::test]
    async fn a_project_whose_host_is_missing_is_written_back_unchanged() {
        let dir = Dir::new();
        let store = JsonProjectStore::new(dir.0.join("projects.json"));
        store.load().await.unwrap();
        store.save(&sample()).await.unwrap();
        let first = std::fs::read(dir.0.join("projects.json")).unwrap();
        let loaded = store.load().await.unwrap();
        store.save(&loaded).await.unwrap();
        assert_eq!(std::fs::read(dir.0.join("projects.json")).unwrap(), first);
    }

    #[tokio::test]
    async fn a_save_leaves_only_the_file_and_it_is_private() {
        let dir = Dir::new();
        let store = JsonProjectStore::new(dir.0.join("projects.json"));
        store.load().await.unwrap();
        store.save(&sample()).await.unwrap();
        store.save(&ProjectList::default()).await.unwrap();
        let mut names: Vec<_> = std::fs::read_dir(&dir.0)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        // The file and the writers' lock beside it.
        assert_eq!(names, ["projects.json", "projects.json.lock"]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.0.join("projects.json"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0);
        }
    }

    fn record(id: &str, host: &str, path: &str, order: &str) -> String {
        format!(
            r#"{{"id": "{id}", "host": "{host}", "path": "{path}", "name": "{id}", "origin": {{"kind": "manual"}}, "order": {order}}}"#
        )
    }

    fn file(records: &[String]) -> String {
        format!(r#"{{"version": 1, "projects": [{}]}}"#, records.join(","))
    }

    #[tokio::test]
    async fn a_newer_or_bad_file_is_reported_and_never_overwritten() {
        let dir = Dir::new();
        std::fs::create_dir_all(&dir.0).unwrap();
        let path = dir.0.join("projects.json");
        let one = record("a", "web", "/a", "0");
        let many: Vec<String> = (0..513)
            .map(|i| record(&format!("p{i}"), "web", &format!("/p{i}"), &i.to_string()))
            .collect();
        // Exactly one over the limit in all: 5 hosts of at most 512.
        let over: Vec<String> = (0..2001)
            .map(|i| {
                record(
                    &format!("p{i}"),
                    &format!("h{}", i / 400),
                    &format!("/p{i}"),
                    "0",
                )
            })
            .collect();
        let cases: Vec<(&str, String)> = vec![
            ("newer", r#"{"version": 2, "projects": []}"#.into()),
            ("version 0", r#"{"version": 0}"#.into()),
            ("not json", "{ nope".into()),
            ("empty file", String::new()),
            ("top-level field", r#"{"version": 1, "extra": 1}"#.into()),
            ("project field", file(&[one.replace("\"order\": 0", "\"order\": 0, \"git\": true")])),
            ("origin kind", file(&[one.replace("manual", "magic")])),
            ("old host object", file(&[one.replace("\"web\"", r#"{"kind": "local"}"#)])),
            ("relative path", file(&[one.replace("\"/a\"", "\"a\"")])),
            ("control in path", file(&[one.replace("\"/a\"", "\"/a\\u0000\"")])),
            ("direction in path", file(&[one.replace("\"/a\"", "\"/a\\u202eb\"")])),
            ("home id", file(&[one.replace("\"a\"", "\"home\"")])),
            ("twice", file(&[one.clone(), one.clone()])),
            ("local field", r#"{"version": 1, "local": [{"id": "a", "host": "web", "path": "/a", "name": "a", "origin": {"kind": "manual"}, "order": 0}]}"#.into()),
            ("order not a number", file(&[one.replace("\"order\": 0", "\"order\": \"first\"")])),
            ("513 per host", file(&many)),
            ("2001 in all", file(&over)),
        ];
        for (label, contents) in cases {
            std::fs::write(&path, &contents).unwrap();
            let store = JsonProjectStore::new(path.clone());
            assert!(
                matches!(store.load().await, Err(StoreError::Corrupt(_))),
                "{label}"
            );
            // A caller that goes on to save anyway cannot replace it.
            assert!(
                matches!(store.save(&sample()).await, Err(StoreError::Corrupt(_))),
                "{label}"
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), contents, "{label}");
        }
    }

    #[tokio::test]
    async fn exactly_2000_projects_load() {
        let dir = Dir::new();
        std::fs::create_dir_all(&dir.0).unwrap();
        let path = dir.0.join("projects.json");
        let records: Vec<String> = (0..2000)
            .map(|i| {
                record(
                    &format!("p{i}"),
                    &format!("h{}", i / 400),
                    &format!("/p{i}"),
                    "0",
                )
            })
            .collect();
        std::fs::write(&path, file(&records)).unwrap();
        let list = JsonProjectStore::new(path).load().await.unwrap();
        assert_eq!(list.len(), 2000);
    }

    #[tokio::test]
    async fn a_newer_file_that_adds_a_field_reports_its_version() {
        let dir = Dir::new();
        std::fs::create_dir_all(&dir.0).unwrap();
        let path = dir.0.join("projects.json");
        std::fs::write(&path, r#"{"version": 2, "projects": [], "tabs": []}"#).unwrap();
        let Err(StoreError::Corrupt(why)) = JsonProjectStore::new(path).load().await else {
            panic!("expected a refusal");
        };
        assert!(why.contains("version 2"), "{why}");
    }

    #[tokio::test]
    async fn a_store_that_never_loaded_does_not_save() {
        let dir = Dir::new();
        std::fs::create_dir_all(&dir.0).unwrap();
        let path = dir.0.join("projects.json");
        std::fs::write(&path, "{ nope").unwrap();
        let store = JsonProjectStore::new(path.clone());
        assert!(matches!(
            store.save(&ProjectList::default()).await,
            Err(StoreError::Corrupt(_))
        ));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ nope");
    }

    #[tokio::test]
    async fn order_is_repaired_and_a_repeated_folder_loads() {
        let dir = Dir::new();
        std::fs::create_dir_all(&dir.0).unwrap();
        let path = dir.0.join("projects.json");
        std::fs::write(
            &path,
            file(&[
                record("z", "w", "/a", "7"),
                record("y", "w", "/a/", "7"),
                record("x", "w", "/b", "2"),
            ]),
        )
        .unwrap();
        let list = JsonProjectStore::new(path).load().await.unwrap();
        let got: Vec<_> = list.iter().map(|p| (p.id.to_string(), p.order)).collect();
        assert_eq!(got, [("x".into(), 0), ("y".into(), 1), ("z".into(), 2)]);
    }

    #[tokio::test]
    async fn an_odd_order_value_repairs_instead_of_failing_the_file() {
        let dir = Dir::new();
        std::fs::create_dir_all(&dir.0).unwrap();
        let path = dir.0.join("projects.json");
        std::fs::write(
            &path,
            file(&[
                record("neg", "w", "/a", "-5"),
                record("frac", "w", "/b", "1.5"),
                record("huge", "w", "/c", "1e30"),
                record("big", "w", "/d", "99999999999"),
                record("zero", "w", "/e", "0"),
            ]),
        )
        .unwrap();
        let list = JsonProjectStore::new(path).load().await.unwrap();
        let got: Vec<_> = list.iter().map(|p| p.id.to_string()).collect();
        // Clamped to 0 or u32::MAX, ties by id, then renumbered 0 to 4.
        assert_eq!(got, ["neg", "zero", "frac", "big", "huge"]);
        let orders: Vec<_> = list.iter().map(|p| p.order).collect();
        assert_eq!(orders, [0, 1, 2, 3, 4]);
    }

    #[tokio::test]
    async fn a_change_from_another_window_is_not_overwritten() {
        let dir = Dir::new();
        let path = dir.0.join("projects.json");
        let one = JsonProjectStore::new(path.clone());
        let two = JsonProjectStore::new(path.clone());
        one.load().await.unwrap();
        two.load().await.unwrap();
        one.save(&sample()).await.unwrap();
        let theirs = std::fs::read(&path).unwrap();
        assert!(matches!(
            two.save(&ProjectList::default()).await,
            Err(StoreError::Conflict)
        ));
        assert_eq!(std::fs::read(&path).unwrap(), theirs);
        // After reloading, the second window may save.
        let loaded = two.load().await.unwrap();
        two.save(&loaded).await.unwrap();
    }

    #[tokio::test]
    async fn a_file_over_the_size_limit_is_refused() {
        let dir = Dir::new();
        std::fs::create_dir_all(&dir.0).unwrap();
        let path = dir.0.join("projects.json");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(crate::MAX_FILE + 1).unwrap();
        let store = JsonProjectStore::new(path);
        assert!(matches!(store.load().await, Err(StoreError::Corrupt(_))));
    }
}

#[tokio::test]
async fn version_17_host_metadata_defaults_and_version_18_round_trips() {
    let dir = Dir::new();
    std::fs::create_dir_all(&dir.0).unwrap();
    let file = dir.0.join("hosts.json");
    std::fs::write(
        &file,
        r#"{"version":17,"hosts":[{"id":"h1","label":"Demo","address":"example.test"}]}"#,
    )
    .unwrap();
    let store = dir.store();
    let mut inventory = store.load().await.unwrap();
    let id = HostId::parse("h1").unwrap();
    let mut host = inventory.host(&id).unwrap().clone();
    assert!(host.notes.is_empty() && !host.favourite);
    host.notes = "line one\n二".into();
    host.favourite = true;
    inventory.put_host(host).unwrap();
    store.save(&inventory).await.unwrap();
    assert_eq!(store.load().await.unwrap(), inventory);
    let wire = interchange::hosts_to_json(&inventory).unwrap();
    assert_eq!(interchange::hosts_version(&wire), Some(18));
}

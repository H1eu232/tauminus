// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::ports::BoxFuture;

use super::*;

#[derive(Default)]
struct MemoryStore {
    saved: StdMutex<Option<Inventory>>,
    fail: AtomicBool,
    /// The next save reports that another window changed the list.
    conflict: AtomicBool,
    next: AtomicUsize,
}

impl HostStore for MemoryStore {
    fn load(&self) -> BoxFuture<'_, Result<(Inventory, StoreVersion), StoreError>> {
        let inventory = self.saved.lock().unwrap().clone().unwrap_or_default();
        Box::pin(async move { Ok((inventory, StoreVersion(None))) })
    }

    fn save<'a>(
        &'a self,
        inventory: &'a Inventory,
        _read: StoreVersion,
    ) -> BoxFuture<'a, Result<StoreVersion, StoreError>> {
        Box::pin(async move {
            if self.fail.load(Ordering::Relaxed) {
                return Err(StoreError::Io(std::io::Error::other("disk full")));
            }
            if self.conflict.swap(false, Ordering::Relaxed) {
                return Err(StoreError::Conflict);
            }
            *self.saved.lock().unwrap() = Some(inventory.clone());
            Ok(StoreVersion(None))
        })
    }

    fn new_id(&self) -> String {
        format!("id{}", self.next.fetch_add(1, Ordering::Relaxed))
    }
}

/// One file two windows share: a save fails with a conflict when the file
/// is no longer at the version the caller read.
#[derive(Default)]
struct SharedFile {
    /// A count of saves, and what the last one wrote.
    file: StdMutex<(u64, Option<Inventory>)>,
    next: AtomicUsize,
}

impl SharedFile {
    /// Writes `change` of the list, as another window or an older build
    /// would.
    fn write(&self, change: impl FnOnce(&mut Inventory)) {
        let mut file = self.file.lock().unwrap();
        let mut inventory = file.1.clone().unwrap_or_default();
        change(&mut inventory);
        *file = (file.0 + 1, Some(inventory));
    }

    fn saved(&self) -> Inventory {
        self.file.lock().unwrap().1.clone().unwrap_or_default()
    }
}

/// A window's store on a [`SharedFile`], which can fail a chosen load or
/// save of its own.
struct Window {
    file: Arc<SharedFile>,
    /// Loads and saves to let through before the one that fails.
    load_fails_after: StdMutex<Option<usize>>,
    save_fails_after: StdMutex<Option<usize>>,
}

impl Window {
    fn new(file: &Arc<SharedFile>) -> Self {
        Self {
            file: Arc::clone(file),
            load_fails_after: StdMutex::new(None),
            save_fails_after: StdMutex::new(None),
        }
    }

    /// Fails the load after the next `n`, once, as a file that does not
    /// parse does.
    fn fail_load_after(&self, n: usize) {
        *self.load_fails_after.lock().unwrap() = Some(n);
    }

    /// Fails the save after the next `n`, once, before it writes.
    fn fail_save_after(&self, n: usize) {
        *self.save_fails_after.lock().unwrap() = Some(n);
    }

    /// Counts one call down, and whether this one fails.
    fn fails(countdown: &StdMutex<Option<usize>>) -> bool {
        let mut left = countdown.lock().unwrap();
        match *left {
            Some(0) => {
                *left = None;
                true
            }
            Some(n) => {
                *left = Some(n - 1);
                false
            }
            None => false,
        }
    }
}

/// Two books on one file, and their windows.
async fn two_windows() -> (Arc<SharedFile>, [(Arc<Window>, HostBook); 2]) {
    let file = Arc::new(SharedFile::default());
    let open = || async {
        let window = Arc::new(Window::new(&file));
        let book = HostBook::open(Arc::clone(&window) as Arc<dyn HostStore>)
            .await
            .unwrap();
        (window, book)
    };
    let a = open().await;
    let b = open().await;
    (file, [a, b])
}

impl HostStore for Window {
    fn load(&self) -> BoxFuture<'_, Result<(Inventory, StoreVersion), StoreError>> {
        let (count, inventory) = self.file.file.lock().unwrap().clone();
        let fails = Self::fails(&self.load_fails_after);
        Box::pin(async move {
            if fails {
                return Err(StoreError::Corrupt("the host list: unreadable".into()));
            }
            Ok((inventory.unwrap_or_default(), StoreVersion(Some(count))))
        })
    }

    fn save<'a>(
        &'a self,
        inventory: &'a Inventory,
        read: StoreVersion,
    ) -> BoxFuture<'a, Result<StoreVersion, StoreError>> {
        Box::pin(async move {
            if Self::fails(&self.save_fails_after) {
                return Err(StoreError::Io(std::io::Error::other("disk full")));
            }
            let mut file = self.file.file.lock().unwrap();
            if read != StoreVersion(Some(file.0)) {
                return Err(StoreError::Conflict);
            }
            *file = (file.0 + 1, Some(inventory.clone()));
            Ok(StoreVersion(Some(file.0)))
        })
    }

    fn new_id(&self) -> String {
        format!("id{}", self.file.next.fetch_add(1, Ordering::Relaxed))
    }
}

struct Config(Vec<ConfigHost>);

impl SshConfigSource for Config {
    fn hosts(&self) -> BoxFuture<'_, Result<Vec<ConfigHost>, std::io::Error>> {
        let hosts = self.0.clone();
        Box::pin(async move { Ok(hosts) })
    }
}

/// Another client's sessions, in its own group.
struct Putty(Vec<ConfigHost>);

impl SshConfigSource for Putty {
    fn hosts(&self) -> BoxFuture<'_, Result<Vec<ConfigHost>, std::io::Error>> {
        let hosts = self.0.clone();
        Box::pin(async move { Ok(hosts) })
    }
    fn group(&self) -> &'static str {
        "PuTTY"
    }
    fn what(&self) -> &'static str {
        "PuTTY's sessions"
    }
}

struct Unreadable;

impl SshConfigSource for Unreadable {
    fn hosts(&self) -> BoxFuture<'_, Result<Vec<ConfigHost>, std::io::Error>> {
        Box::pin(async { Err(std::io::Error::other("bad file")) })
    }
    fn what(&self) -> &'static str {
        "sessions.ini"
    }
}

fn entry(alias: &str, hostname: &str) -> ConfigHost {
    ConfigHost {
        alias: alias.into(),
        hostname: hostname.into(),
        ..ConfigHost::default()
    }
}

async fn book() -> (Arc<MemoryStore>, HostBook) {
    let store = Arc::new(MemoryStore::default());
    let book = HostBook::open(Arc::clone(&store) as Arc<dyn HostStore>)
        .await
        .unwrap();
    (store, book)
}

fn sample(book: &HostBook, label: &str) -> Host {
    Host::new(
        book.new_host_id().unwrap(),
        Label::parse(label).unwrap(),
        HostName::parse("db.example.com").unwrap(),
    )
}

#[tokio::test]
async fn a_draft_resolves_with_its_groups_settings_and_saves_nothing() {
    let (store, book) = book().await;
    let group = Group {
        id: book.new_group_id().unwrap(),
        name: Label::parse("Prod").unwrap(),
        parent: None,
        settings: Settings {
            user: Some(UserName::parse("deploy").unwrap()),
            port: Some(2222),
            ..Settings::default()
        },
    };
    let group_id = group.id.clone();
    book.edit(|i| i.put_group(group)).await.unwrap();
    let saved = store.saved.lock().unwrap().clone();
    let mut draft = sample(&book, "new");
    draft.group = Some(group_id);
    let me = UserName::parse("me").unwrap();

    let resolved = crate::Login::draft(&book, &me, |inventory| {
        let id = draft.id.clone();
        inventory.put_host(draft)?;
        Ok(id)
    })
    .await
    .unwrap();

    assert_eq!(resolved.target.destination.user.as_str(), "deploy");
    assert_eq!(resolved.target.destination.port, 2222);
    assert_eq!(resolved.identity, None);
    assert!(book.snapshot().await.host(&resolved.host).is_none());
    assert_eq!(*store.saved.lock().unwrap(), saved, "nothing was written");
}

#[tokio::test]
async fn a_draft_the_placement_refuses_resolves_to_that_error() {
    let (_, book) = book().await;
    let me = UserName::parse("me").unwrap();
    let result = crate::Login::draft(&book, &me, |_| {
        Err(HostsError::Target(
            "a ProxyCommand can only come from importing".into(),
        ))
    })
    .await;
    assert!(matches!(result, Err(HostsError::Target(_))), "{result:?}");
}

#[tokio::test]
async fn an_unchanged_host_move_does_not_write_or_advance_the_revision() {
    let (store, book) = book().await;
    let host = sample(&book, "Alpha");
    let id = host.id.clone();
    book.edit(|i| i.put_host(host)).await.unwrap();
    let revision = *book.changes().borrow();
    store.fail.store(true, Ordering::Relaxed);
    let unchanged = book
        .move_host(&id, &HostMoveTarget::AfterLocal)
        .await
        .unwrap();
    assert_eq!(unchanged.host_order(), []);
    assert_eq!(*book.changes().borrow(), revision);
}

#[tokio::test]
async fn an_edit_is_saved_before_it_is_visible() {
    let (store, book) = book().await;
    let host = sample(&book, "db");
    let id = host.id.clone();
    book.edit(|inventory| inventory.put_host(host))
        .await
        .unwrap();
    assert!(book.snapshot().await.host(&id).is_some());
    assert!(
        store
            .saved
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .host(&id)
            .is_some()
    );
}

#[tokio::test]
async fn a_failed_save_changes_nothing() {
    let (store, book) = book().await;
    store.fail.store(true, Ordering::Relaxed);
    let host = sample(&book, "db");
    let result = book.edit(|inventory| inventory.put_host(host)).await;
    assert!(matches!(result, Err(HostBookError::Store(_))));
    assert_eq!(book.snapshot().await, Inventory::default());
}

#[tokio::test]
async fn a_rejected_change_is_not_saved() {
    let (store, book) = book().await;
    let mut host = sample(&book, "db");
    host.group = Some(GroupId::parse("ghost").unwrap());
    let result = book.edit(|inventory| inventory.put_host(host)).await;
    assert!(matches!(
        result,
        Err(HostBookError::Hosts(HostsError::NoSuchGroup(_)))
    ));
    assert!(store.saved.lock().unwrap().is_none());
}

#[tokio::test]
async fn import_maps_settings_into_one_group_and_skips_repeats() {
    let (_, book) = book().await;
    let mut web = entry("web", "web.internal");
    web.user = Some("deploy".into());
    web.port = Some(2222);
    web.proxy_jump = Some("ops@bastion:2200".into());
    web.identity_files = vec!["/home/me/.ssh/id_work".into()];
    web.identities_only = true;
    web.identity_agent = Some("/Users/me/secretive/socket.ssh".into());
    let mut legacy = entry("legacy", "legacy.internal");
    legacy.proxy_command = Some("nc %h %p".into());
    legacy.port = Some(22);
    // Same address and port as web, reached another way: a separate host.
    let mut same_address = entry("same-address", "WEB.internal");
    same_address.port = Some(2222);
    let config = Config(vec![
        web,
        legacy,
        entry("bad", "bad host"),
        same_address,
        entry("web", "elsewhere.internal"),
    ]);

    let (report, inventory) = book.import(&config).await.unwrap();
    let added: Vec<_> = report
        .added
        .iter()
        .map(|id| inventory.host(id).unwrap().label.as_str())
        .collect();
    assert_eq!(added, ["web", "legacy", "same-address"]);
    let skipped: Vec<_> = report
        .skipped
        .iter()
        .map(|(alias, _)| alias.as_str())
        .collect();
    // An invalid name, or an alias already saved.
    assert_eq!(skipped, ["bad", "web"], "{:?}", report.skipped);
    let me = UserName::parse("me").unwrap();
    let web = inventory
        .hosts()
        .find(|h| h.label.as_str() == "web")
        .unwrap();
    let target = inventory.resolve(&web.id, &me).unwrap();
    assert_eq!(target.destination.to_string(), "deploy@web.internal:2222");
    assert_eq!(target.jumps[0].to_string(), "ops@bastion:2200");
    assert!(target.auth.identities_only);
    assert_eq!(
        target.auth.identity_agent,
        Some(IdentityAgent::Path("/Users/me/secretive/socket.ssh".into()))
    );
    let legacy = inventory
        .hosts()
        .find(|h| h.label.as_str() == "legacy")
        .unwrap();
    assert_eq!(legacy.settings.port, None, "port 22 is left to the default");
    assert!(matches!(
        legacy.settings.route,
        Some(Route::ProxyCommand(_))
    ));
    assert_eq!(
        inventory
            .groups()
            .filter(|g| g.name.as_str() == IMPORT_GROUP)
            .count(),
        1
    );

    let (again, after) = book.import(&config).await.unwrap();
    assert!(again.added.is_empty(), "importing twice adds nothing");
    assert_eq!(after.hosts().count(), inventory.hosts().count());
    assert_eq!(after.groups().count(), 1, "the import group is reused");
}

#[tokio::test]
async fn after_a_conflict_the_other_window_s_list_is_taken() {
    let (store, book) = book().await;
    let observed = Arc::new(StdMutex::new(Vec::new()));
    assert!(book.observe_publications({
        let observed = Arc::clone(&observed);
        move |_, inventory| {
            observed.lock().unwrap().push(
                inventory
                    .hosts()
                    .map(|host| host.id.clone())
                    .collect::<Vec<_>>(),
            );
        }
    }));
    // Another window saved a host meanwhile.
    let theirs = sample(&book, "theirs");
    let theirs_id = theirs.id.clone();
    let mut other = Inventory::default();
    other.put_host(theirs).unwrap();
    *store.saved.lock().unwrap() = Some(other);
    store.conflict.store(true, Ordering::Relaxed);

    let mine = sample(&book, "mine");
    let result = book
        .edit(|inventory| inventory.put_host(mine.clone()))
        .await;
    assert!(
        matches!(result, Err(HostBookError::Store(StoreError::Conflict))),
        "{result:?}"
    );
    assert!(
        book.snapshot().await.host(&theirs_id).is_some(),
        "reloaded from the store"
    );
    assert_eq!(*observed.lock().unwrap(), [vec![theirs_id]]);
    // Trying again keeps both.
    let both = book
        .edit(|inventory| inventory.put_host(mine))
        .await
        .unwrap();
    assert_eq!(both.hosts().count(), 2);
}

#[tokio::test]
async fn imports_agent_forwarding_and_environment() {
    let (_, book) = book().await;
    let mut fa = entry("fa", "fa.internal");
    fa.forward_agent = Some(true);
    fa.set_env = vec![("TEAM".into(), "db".into()), ("LANG".into(), "C".into())];
    let mut bad = entry("bad-env", "bad.internal");
    bad.set_env = vec![("1BAD".into(), "x".into())];
    let (report, inventory) = book.import(&Config(vec![fa, bad])).await.unwrap();
    assert_eq!(report.added.len(), 1);
    assert_eq!(report.skipped.len(), 1);
    assert_eq!(report.skipped[0].0, "bad-env");
    let host = inventory.host(&report.added[0]).unwrap();
    assert_eq!(host.settings.forward_agent, Some(true));
    assert_eq!(
        host.settings
            .env
            .iter()
            .map(|v| (v.name(), v.value()))
            .collect::<Vec<_>>(),
        [("LANG", "C"), ("TEAM", "db")]
    );
}

#[tokio::test]
async fn another_client_s_folders_become_groups_in_its_own_group() {
    let (_, book) = book().await;
    let in_folder = |alias: &str, folder: &[&str]| ConfigHost {
        folder: folder.iter().map(|f| (*f).to_owned()).collect(),
        ..entry(alias, &format!("{alias}.internal"))
    };
    let source = Putty(vec![
        in_folder("web", &["prod", "eu"]),
        in_folder("db", &["prod", "eu"]),
        in_folder("cache", &["prod"]),
        in_folder("lab", &[]),
        // Not a label: the host stays in the folder above it.
        in_folder("odd", &["prod", " "]),
    ]);
    let (report, inventory) = book.import(&source).await.unwrap();
    assert_eq!(report.added.len(), 5, "{:?}", report.skipped);
    let path = |label: &str| {
        let host = inventory
            .hosts()
            .find(|h| h.label.as_str() == label)
            .unwrap();
        let mut names = Vec::new();
        let mut at = host.group.clone();
        while let Some(id) = at {
            let group = inventory.groups().find(|g| g.id == id).unwrap();
            names.insert(0, group.name.as_str().to_owned());
            at = group.parent.clone();
        }
        names.join("/")
    };
    assert_eq!(path("web"), "PuTTY/prod/eu");
    assert_eq!(path("db"), "PuTTY/prod/eu");
    assert_eq!(path("cache"), "PuTTY/prod");
    assert_eq!(path("lab"), "PuTTY");
    assert_eq!(path("odd"), "PuTTY/prod");
    let groups = inventory.groups().count();
    assert_eq!(groups, 3, "one group per folder, made once");

    // Again, with a new host in a known folder: the groups are reused.
    let again = Putty(vec![in_folder("api", &["prod", "eu"])]);
    let (report, inventory) = book.import(&again).await.unwrap();
    assert_eq!(report.added.len(), 1);
    assert_eq!(inventory.groups().count(), groups);
    assert_eq!(path("web"), "PuTTY/prod/eu");
}

#[tokio::test]
async fn a_source_that_cannot_be_read_is_named_in_the_error() {
    let (_, book) = book().await;
    let error = book.import(&Unreadable).await.err().unwrap();
    assert_eq!(error.to_string(), "could not read sessions.ini: bad file");
}

fn depth_of(inventory: &Inventory, label: &str) -> usize {
    let host = inventory
        .hosts()
        .find(|h| h.label.as_str() == label)
        .unwrap();
    let mut depth = 0;
    let mut at = host.group.clone();
    while let Some(id) = at {
        depth += 1;
        at = inventory
            .groups()
            .find(|g| g.id == id)
            .unwrap()
            .parent
            .clone();
    }
    depth
}

#[tokio::test]
async fn deep_folders_stop_at_the_deepest_group_allowed() {
    let (_, book) = book().await;
    let folder: Vec<String> = (0..20).map(|i| format!("f{i}")).collect();
    let source = Putty(vec![ConfigHost {
        folder,
        ..entry("deep", "deep.internal")
    }]);
    let (report, inventory) = book.import(&source).await.unwrap();
    assert_eq!(report.added.len(), 1, "{:?}", report.skipped);
    assert_eq!(depth_of(&inventory, "deep"), 16);
}

#[tokio::test]
async fn a_full_group_list_keeps_every_host_in_the_deepest_group_made() {
    let (_, book) = book().await;
    let hosts: Vec<ConfigHost> = (0..1001)
        .map(|i| ConfigHost {
            folder: vec![format!("f{i}")],
            ..entry(&format!("h{i}"), &format!("h{i}.internal"))
        })
        .collect();
    let (report, inventory) = book.import(&Putty(hosts)).await.unwrap();
    assert_eq!(report.added.len(), 1001, "{:?}", report.skipped.first());
    assert_eq!(inventory.groups().count(), 1000);
    // The last host found no room for its folder: it is in PuTTY itself.
    assert_eq!(depth_of(&inventory, "h1000"), 1);
}

#[tokio::test]
async fn a_folder_named_like_another_import_s_group_is_not_taken_for_it() {
    let (_, book) = book().await;
    let foreign = Putty(vec![ConfigHost {
        folder: vec![IMPORT_GROUP.to_owned()],
        ..entry("a", "a.internal")
    }]);
    book.import(&foreign).await.unwrap();
    let (_, inventory) = book
        .import(&Config(vec![entry("b", "b.internal")]))
        .await
        .unwrap();
    let b = inventory.hosts().find(|h| h.label.as_str() == "b").unwrap();
    let group = inventory
        .groups()
        .find(|g| Some(&g.id) == b.group.as_ref())
        .unwrap();
    assert_eq!(group.name.as_str(), IMPORT_GROUP);
    assert_eq!(
        group.parent, None,
        "the top-level group, not PuTTY's folder"
    );
}

#[tokio::test]
async fn a_skipped_host_makes_no_group() {
    let (_, book) = book().await;
    let source = Putty(vec![ConfigHost {
        folder: vec!["Empty".into()],
        ..entry("bad", "not a host!")
    }]);
    let (report, inventory) = book.import(&source).await.unwrap();
    assert_eq!(report.skipped.len(), 1);
    assert_eq!(inventory.groups().count(), 0);
}

#[tokio::test]
async fn a_full_host_list_makes_no_group_for_hosts_it_skips() {
    let (_, book) = book().await;
    let fill: Vec<ConfigHost> = (0..MAX_HOSTS - 1)
        .map(|i| entry(&format!("h{i}"), "h.internal"))
        .collect();
    book.import(&Config(fill)).await.unwrap();
    let in_folder = |alias: &str, folder: &[&str]| ConfigHost {
        folder: folder.iter().map(|f| (*f).to_owned()).collect(),
        ..entry(alias, "p.internal")
    };
    let (report, inventory) = book
        .import(&Putty(vec![
            in_folder("p1", &["A"]),
            in_folder("p2", &["B", "C"]),
        ]))
        .await
        .unwrap();
    assert_eq!(report.added.len(), 1);
    assert_eq!(
        report.skipped,
        [("p2".to_owned(), "the host list is full".to_owned())]
    );
    let names: Vec<&str> = inventory.groups().map(|g| g.name.as_str()).collect();
    assert!(!names.contains(&"B") && !names.contains(&"C"), "{names:?}");
}

fn pg_rule(id: &str) -> ForwardRule {
    use tauminus_domain::{Bind, BindAddress, Destination, Forward};
    ForwardRule {
        id: ForwardId::parse(id).unwrap(),
        label: Label::parse("pg").unwrap(),
        forward: Forward::Local {
            bind: Bind {
                address: BindAddress::Loopback,
                port: 5432,
            },
            to: Destination::new(HostName::parse("db.internal").unwrap(), 5432).unwrap(),
        },
        auto_start: true,
        project: None,
    }
}

#[tokio::test]
async fn a_rule_is_duplicated_edited_and_deleted_with_its_host() {
    let (store, book) = book().await;
    let mut host = sample(&book, "db");
    host.forwards = vec![pg_rule("pg")];
    let id = host.id.clone();
    book.edit(|inventory| inventory.put_host(host))
        .await
        .unwrap();

    // Duplicate: a new id, a free name, and it does not start with the host.
    let copy = book
        .duplicate_forward(&id, &ForwardId::parse("pg").unwrap())
        .await
        .unwrap();
    // Before and after are what the edit changed, for the sync review.
    assert_eq!(copy.before.host(&id).unwrap().forwards.len(), 1);
    assert_eq!(copy.after.host(&id).unwrap().forwards.len(), 2);
    let copy = copy.rule;
    assert_ne!(copy.id.as_str(), "pg");
    assert_eq!(copy.label.as_str(), "pg copy");
    assert!(!copy.auto_start);
    let saved = store.saved.lock().unwrap().clone().unwrap();
    assert_eq!(saved.host(&id).unwrap().forwards.len(), 2);

    // Edit: the copy takes another port and a project.
    let mut edited = copy.clone();
    edited.forward = pg_rule("x").forward;
    edited.project = Some(tauminus_domain::ProjectId::parse("web").unwrap());
    let mut changed = book.snapshot().await.host(&id).unwrap().clone();
    changed.forwards[1] = edited.clone();
    book.edit(|inventory| inventory.put_host(changed))
        .await
        .unwrap();
    assert_eq!(book.forward_rules(&id).await.unwrap()[1], edited);

    // A second copy of the original finds the name taken.
    let second = book
        .duplicate_forward(&id, &ForwardId::parse("pg").unwrap())
        .await
        .unwrap()
        .rule;
    assert_eq!(second.label.as_str(), "pg copy 2");

    // Delete: the rule goes with an edit of the host.
    let mut changed = book.snapshot().await.host(&id).unwrap().clone();
    changed.forwards.retain(|r| r.id != copy.id);
    book.edit(|inventory| inventory.put_host(changed))
        .await
        .unwrap();
    let rules = book.forward_rules(&id).await.unwrap();
    assert_eq!(rules.len(), 2);
    assert!(rules.iter().all(|r| r.id != copy.id));

    // A rule or a host that is not there is an error and saves nothing.
    let missing = book
        .duplicate_forward(&id, &ForwardId::parse("nope").unwrap())
        .await;
    assert!(matches!(
        missing,
        Err(HostBookError::Hosts(HostsError::Forward(
            ForwardError::NoSuchRule(_)
        )))
    ));
    let ghost = book
        .duplicate_forward(
            &HostId::parse("ghost").unwrap(),
            &ForwardId::parse("pg").unwrap(),
        )
        .await;
    assert!(matches!(
        ghost,
        Err(HostBookError::Hosts(HostsError::NoSuchHost(_)))
    ));
}

#[tokio::test]
async fn duplicating_into_a_full_rule_list_is_refused() {
    let (_, book) = book().await;
    let mut host = sample(&book, "db");
    host.forwards = (0..tauminus_domain::MAX_FORWARDS)
        .map(|i| {
            let mut rule = pg_rule(&format!("r{i}"));
            rule.label = Label::parse(&format!("rule {i}")).unwrap();
            rule
        })
        .collect();
    let id = host.id.clone();
    book.edit(|inventory| inventory.put_host(host))
        .await
        .unwrap();
    let full = book
        .duplicate_forward(&id, &ForwardId::parse("r0").unwrap())
        .await;
    assert!(matches!(
        full,
        Err(HostBookError::Hosts(HostsError::Forward(
            ForwardError::TooMany
        )))
    ));
}

#[tokio::test]
async fn login_revisions_follow_effective_inheritance_instead_of_inventory_edits() {
    let (_, book) = book().await;
    let mut group = Group {
        id: book.new_group_id().unwrap(),
        name: Label::parse("fleet").unwrap(),
        parent: None,
        settings: Settings::default(),
    };
    let mut inherited = sample(&book, "inherited");
    inherited.group = Some(group.id.clone());
    let mut override_port = sample(&book, "override");
    override_port.group = Some(group.id.clone());
    override_port.settings.port = Some(22);
    book.edit(|inventory| {
        inventory.put_group(group.clone())?;
        inventory.put_host(inherited.clone())?;
        inventory.put_host(override_port.clone())
    })
    .await
    .unwrap();
    let user = UserName::parse("ops").unwrap();
    let inherited_changes = book.login_changes(&inherited.id, &user);
    let override_changes = book.login_changes(&override_port.id, &user);
    let inherited_transport = book.transport_changes(&inherited.id, &user);
    let override_transport = book.transport_changes(&override_port.id, &user);
    let order = book.changes();
    book.move_host(&override_port.id, &HostMoveTarget::AfterLocal)
        .await
        .unwrap();
    assert!(order.has_changed().unwrap());
    assert!(!inherited_changes.has_changed().unwrap());
    assert!(!override_changes.has_changed().unwrap());
    assert!(!inherited_transport.has_changed().unwrap());
    assert!(!override_transport.has_changed().unwrap());
    inherited.label = Label::parse("Database").unwrap();
    book.edit(|inventory| inventory.put_host(inherited))
        .await
        .unwrap();
    assert!(!inherited_changes.has_changed().unwrap());
    group.settings.port = Some(2222);
    book.edit(|inventory| inventory.put_group(group))
        .await
        .unwrap();
    assert!(inherited_changes.has_changed().unwrap());
    assert!(!override_changes.has_changed().unwrap());
}

fn deny(patterns: &[&str]) -> tauminus_domain::GuardSettings {
    let patterns = patterns
        .iter()
        .map(|p| tauminus_domain::Pattern::parse(p).unwrap())
        .collect();
    tauminus_domain::GuardSettings::new(Some(true), vec![], patterns).unwrap()
}

/// A host in a group, saved through the book.
async fn guarded_host(book: &HostBook) -> (HostId, GroupId) {
    let group = Group {
        id: book.new_group_id().unwrap(),
        name: Label::parse("team").unwrap(),
        parent: None,
        settings: Settings::default(),
    };
    let mut host = sample(book, "db");
    host.group = Some(group.id.clone());
    let ids = (host.id.clone(), group.id.clone());
    book.edit(|inventory| {
        inventory.put_group(group)?;
        inventory.put_host(host)
    })
    .await
    .unwrap();
    ids
}

async fn revision(book: &HostBook, id: &HostId) -> u64 {
    let revision = book.policy_revision(id).await.unwrap();
    assert_eq!(book.guard_policy(id).await.unwrap().revision, revision);
    revision.get()
}

#[tokio::test]
async fn the_policy_marks_follow_each_published_revision_without_awaiting() {
    let (_store, book) = book().await;
    let marks = book.policy_marks();
    let absent = HostId::parse("absent").unwrap();
    assert_eq!(marks.revision(&absent), None);
    let (id, group) = guarded_host(&book).await;
    let mark = |id: &HostId| marks.revision(id).map(PolicyRevision::get);
    // The handle taken before the host was saved sees it.
    assert_eq!(mark(&id), Some(1));
    // An edit that leaves the policy as it was moves nothing.
    book.edit(|inventory| {
        let mut host = inventory.host(&id).unwrap().clone();
        host.address = HostName::parse("db2.example.com").unwrap();
        inventory.put_host(host)
    })
    .await
    .unwrap();
    assert_eq!(mark(&id), Some(1));
    // The host's own guard, then its group's, then the prod tag.
    book.edit(|inventory| {
        let mut host = inventory.host(&id).unwrap().clone();
        host.settings.guard = deny(&["reboot*"]);
        inventory.put_host(host)
    })
    .await
    .unwrap();
    assert_eq!(mark(&id), Some(2));
    book.edit(|inventory| {
        let mut team = inventory.group(&group).unwrap().clone();
        team.settings.guard = deny(&["halt"]);
        inventory.put_group(team)
    })
    .await
    .unwrap();
    assert_eq!(mark(&id), Some(3));
    book.edit(|inventory| {
        let mut host = inventory.host(&id).unwrap().clone();
        host.set_tags(vec![tauminus_domain::Tag::parse("prod").unwrap()])?;
        inventory.put_host(host)
    })
    .await
    .unwrap();
    assert_eq!(mark(&id), Some(4));
    assert_eq!(
        book.policy_revision(&id).await.unwrap().get(),
        4,
        "the marks and the list agree"
    );
    assert_eq!(marks.revision(&absent), None);
}

#[tokio::test]
async fn guard_edits_move_the_policy_revision_and_other_edits_do_not() {
    let (store, book) = book().await;
    let (id, group) = guarded_host(&book).await;
    assert_eq!(revision(&book, &id).await, 1);
    // A new address leaves the policy as it was.
    book.edit(|inventory| {
        let mut host = inventory.host(&id).unwrap().clone();
        host.address = HostName::parse("db2.example.com").unwrap();
        inventory.put_host(host)
    })
    .await
    .unwrap();
    assert_eq!(revision(&book, &id).await, 1);
    // The host's own guard.
    book.edit(|inventory| {
        let mut host = inventory.host(&id).unwrap().clone();
        host.settings.guard = deny(&["reboot*"]);
        inventory.put_host(host)
    })
    .await
    .unwrap();
    assert_eq!(revision(&book, &id).await, 2);
    // The prod tag.
    book.edit(|inventory| {
        let mut host = inventory.host(&id).unwrap().clone();
        host.set_tags(vec![tauminus_domain::Tag::parse("prod").unwrap()])?;
        inventory.put_host(host)
    })
    .await
    .unwrap();
    assert_eq!(revision(&book, &id).await, 3);
    assert!(book.guard_policy(&id).await.unwrap().prod);
    // Its group's guard.
    book.edit(|inventory| {
        let mut team = inventory.group(&group).unwrap().clone();
        team.settings.guard = deny(&["halt"]);
        inventory.put_group(team)
    })
    .await
    .unwrap();
    assert_eq!(revision(&book, &id).await, 4);
    // The revision is saved with the list.
    let saved = store.saved.lock().unwrap().clone().unwrap();
    assert_eq!(saved.policy_revision(&id).unwrap().get(), 4);
    // A rejected change takes no revision.
    let result = book
        .edit(|inventory| {
            let mut host = inventory.host(&id).unwrap().clone();
            host.settings.guard = deny(&["poweroff"]);
            inventory.put_host(host)?;
            Err(HostsError::TooMany)
        })
        .await;
    assert!(result.is_err());
    assert_eq!(revision(&book, &id).await, 4);
}

#[tokio::test]
async fn concurrent_guard_edits_each_take_their_own_revision() {
    const EDITS: u64 = 16;
    let (_, book) = book().await;
    let book = Arc::new(book);
    let (id, _) = guarded_host(&book).await;
    let tasks: Vec<_> = (0..EDITS)
        .map(|n| {
            let (book, id) = (Arc::clone(&book), id.clone());
            tokio::spawn(async move {
                let after = book
                    .edit(|inventory| {
                        let mut host = inventory.host(&id).unwrap().clone();
                        host.settings.guard = deny(&[&format!("stop {n}")]);
                        inventory.put_host(host)
                    })
                    .await
                    .unwrap();
                after.policy_revision(&id).unwrap().get()
            })
        })
        .collect();
    let mut seen = Vec::new();
    for task in tasks {
        seen.push(task.await.unwrap());
    }
    seen.sort_unstable();
    assert_eq!(seen, (2..=EDITS + 1).collect::<Vec<_>>());
    assert_eq!(revision(&book, &id).await, EDITS + 1);
}

#[tokio::test]
async fn a_sync_merge_carries_the_revisions_on() {
    let (store, book) = book().await;
    let (id, group) = guarded_host(&book).await;
    book.edit(|inventory| {
        let mut host = inventory.host(&id).unwrap().clone();
        host.settings.guard = deny(&["reboot*"]);
        inventory.put_host(host)
    })
    .await
    .unwrap();
    // A merge rebuilds the list from the wire, which holds no revision.
    let rebuilt = |inventory: &Inventory| {
        Inventory::new(
            inventory.groups().cloned().collect(),
            inventory.hosts().cloned().collect(),
        )
        .unwrap()
    };
    let current = book.snapshot().await;
    let changes = book.changes();
    assert!(book.replace_if(&current, rebuilt(&current)).await.unwrap());
    assert_eq!(revision(&book, &id).await, 2);
    assert!(!changes.has_changed().unwrap(), "nothing to save");
    // A merge that changes the group's guard moves the member on.
    let mut merged = rebuilt(&current);
    let mut team = merged.group(&group).unwrap().clone();
    team.settings.guard = deny(&["halt"]);
    merged.put_group(team).unwrap();
    assert!(book.replace_if(&current, merged).await.unwrap());
    assert_eq!(revision(&book, &id).await, 3);
    let saved = store.saved.lock().unwrap().clone().unwrap();
    assert_eq!(saved.policy_revision(&id).unwrap().get(), 3);
}

#[tokio::test]
async fn after_a_conflict_revisions_go_on_from_this_window_s() {
    let (store, book) = book().await;
    let (id, _) = guarded_host(&book).await;
    for pattern in ["a", "b"] {
        book.edit(|inventory| {
            let mut host = inventory.host(&id).unwrap().clone();
            host.settings.guard = deny(&[pattern]);
            inventory.put_host(host)
        })
        .await
        .unwrap();
    }
    assert_eq!(revision(&book, &id).await, 3);
    // Another window saved the same host with an older revision and
    // another policy.
    let mut theirs = book.snapshot().await;
    let mut host = theirs.host(&id).unwrap().clone();
    host.settings.guard = deny(&["c"]);
    theirs.put_host(host).unwrap();
    theirs
        .set_policy_revision(&id, PolicyRevision::new(2).unwrap())
        .unwrap();
    *store.saved.lock().unwrap() = Some(theirs);
    store.conflict.store(true, Ordering::Relaxed);
    let result = book
        .edit(|inventory| {
            let mut host = inventory.host(&id).unwrap().clone();
            host.label = Label::parse("mine").unwrap();
            inventory.put_host(host)
        })
        .await;
    assert!(matches!(
        result,
        Err(HostBookError::Store(StoreError::Conflict))
    ));
    // Their policy is new here, so it takes the revision after this
    // window's, never one it already handed out, and the file holds it
    // before this window uses it.
    assert_eq!(revision(&book, &id).await, 4);
    let saved = store.saved.lock().unwrap().clone().unwrap();
    assert_eq!(saved.policy_revision(&id).unwrap().get(), 4);
    assert_eq!(saved, book.snapshot().await);
}

async fn set_deny(book: &HostBook, id: &HostId, pattern: &str) -> Result<(), HostBookError> {
    book.edit(|inventory| {
        let mut host = inventory.host(id).unwrap().clone();
        host.settings.guard = deny(&[pattern]);
        inventory.put_host(host)
    })
    .await
    .map(drop)
}

/// Two windows on one file: whatever each holds after a conflict, one
/// revision of a host never names two policies.
#[tokio::test]
async fn after_a_conflict_two_windows_never_share_a_revision_for_two_policies() {
    let file = Arc::new(SharedFile::default());
    let a = HostBook::open(Arc::new(Window::new(&file)) as Arc<dyn HostStore>)
        .await
        .unwrap();
    let (id, _) = guarded_host(&a).await;
    assert_eq!(revision(&a, &id).await, 1);
    let b = HostBook::open(Arc::new(Window::new(&file)) as Arc<dyn HostStore>)
        .await
        .unwrap();
    set_deny(&b, &id, "b").await.unwrap();
    assert_eq!(revision(&b, &id).await, 2);
    // A still holds revision 1: its next save loses to B's and takes B's
    // list, with the revision B gave that policy.
    let lost = a
        .edit(|inventory| {
            let mut host = inventory.host(&id).unwrap().clone();
            host.label = Label::parse("mine").unwrap();
            inventory.put_host(host)
        })
        .await;
    assert!(matches!(
        lost,
        Err(HostBookError::Store(StoreError::Conflict))
    ));
    assert_eq!(
        a.guard_policy(&id).await.unwrap(),
        b.guard_policy(&id).await.unwrap()
    );
    assert_eq!(revision(&a, &id).await, 2);
    // B changes the policy again and hands out the next revision.
    set_deny(&b, &id, "z").await.unwrap();
    let (mine, theirs) = (
        a.guard_policy(&id).await.unwrap(),
        b.guard_policy(&id).await.unwrap(),
    );
    assert!(
        mine.revision != theirs.revision || mine == theirs,
        "revision {} names two policies",
        mine.revision.get()
    );
}

/// A revision made while taking the other window's list is saved before
/// this window uses it, so the other window's next save builds on it.
#[tokio::test]
async fn a_revision_made_after_a_conflict_is_saved_before_it_is_used() {
    let file = Arc::new(SharedFile::default());
    let a = HostBook::open(Arc::new(Window::new(&file)) as Arc<dyn HostStore>)
        .await
        .unwrap();
    let (id, _) = guarded_host(&a).await;
    set_deny(&a, &id, "a1").await.unwrap();
    set_deny(&a, &id, "a2").await.unwrap();
    assert_eq!(revision(&a, &id).await, 3);
    // Another writer saves the host with another policy at an older
    // revision, as a file written before revisions were kept holds it.
    {
        let mut file = file.file.lock().unwrap();
        let mut theirs = file.1.clone().unwrap();
        let mut host = theirs.host(&id).unwrap().clone();
        host.settings.guard = deny(&["b"]);
        theirs.put_host(host).unwrap();
        theirs
            .set_policy_revision(&id, PolicyRevision::new(2).unwrap())
            .unwrap();
        *file = (file.0 + 1, Some(theirs));
    }
    let lost = set_deny(&a, &id, "a3").await;
    assert!(matches!(
        lost,
        Err(HostBookError::Store(StoreError::Conflict))
    ));
    assert_eq!(revision(&a, &id).await, 4);
    let saved = file.file.lock().unwrap().1.clone().unwrap();
    assert_eq!(saved.policy_revision(&id).unwrap().get(), 4);
    assert!(saved.policy_high_water() >= PolicyRevision::new(4));
    // A window opened now reads 4 and goes on from it.
    let b = HostBook::open(Arc::new(Window::new(&file)) as Arc<dyn HostStore>)
        .await
        .unwrap();
    assert_eq!(revision(&b, &id).await, 4);
    set_deny(&b, &id, "c").await.unwrap();
    assert_eq!(revision(&b, &id).await, 5);
}

#[tokio::test]
async fn after_a_conflict_a_higher_revision_in_the_file_is_kept() {
    let (store, book) = book().await;
    let (id, _) = guarded_host(&book).await;
    book.edit(|inventory| {
        let mut host = inventory.host(&id).unwrap().clone();
        host.settings.guard = deny(&["a"]);
        inventory.put_host(host)
    })
    .await
    .unwrap();
    assert_eq!(revision(&book, &id).await, 2);
    // Another window handed out revisions up to 9 for the same host and
    // saved it with the policy this window holds.
    let mut theirs = book.snapshot().await;
    theirs
        .set_policy_revision(&id, PolicyRevision::new(9).unwrap())
        .unwrap();
    *store.saved.lock().unwrap() = Some(theirs);
    store.conflict.store(true, Ordering::Relaxed);
    let result = book
        .edit(|inventory| {
            let mut host = inventory.host(&id).unwrap().clone();
            host.label = Label::parse("mine").unwrap();
            inventory.put_host(host)
        })
        .await;
    assert!(matches!(
        result,
        Err(HostBookError::Store(StoreError::Conflict))
    ));
    // The policy is the same, so the revision stays where the file has
    // it: falling back to 2 would repeat revisions 3 to 9.
    assert_eq!(revision(&book, &id).await, 9);
}

async fn relabel(book: &HostBook, id: &HostId, label: &str) -> Result<(), HostBookError> {
    book.edit(|inventory| {
        let mut host = inventory.host(id).unwrap().clone();
        host.label = Label::parse(label).unwrap();
        inventory.put_host(host)
    })
    .await
    .map(drop)
}

/// The guard patterns the file holds for a host.
fn saved_deny(file: &SharedFile, id: &HostId) -> Vec<String> {
    file.saved()
        .host(id)
        .unwrap()
        .settings
        .guard
        .deny()
        .iter()
        .map(|p| p.as_str().to_owned())
        .collect()
}

/// Another writer saves the host with policy `b` at revision 2, below the
/// 3 this window handed out, so taking it in needs a repair save.
fn older_writer(file: &SharedFile, id: &HostId) {
    file.write(|theirs| {
        let mut host = theirs.host(id).unwrap().clone();
        host.settings.guard = deny(&["b"]);
        theirs.put_host(host).unwrap();
        theirs
            .set_policy_revision(id, PolicyRevision::new(2).unwrap())
            .unwrap();
    });
}

/// A repair save that fails after a conflict leaves the book on its old
/// list: the next edit must reload and repair again before it saves, or
/// it would put the old guard settings back over the newer ones.
#[tokio::test]
async fn after_a_failed_repair_an_edit_keeps_the_newer_guard_settings() {
    let (file, [(window, a), _]) = two_windows().await;
    let (id, _) = guarded_host(&a).await;
    set_deny(&a, &id, "a1").await.unwrap();
    set_deny(&a, &id, "a2").await.unwrap();
    assert_eq!(revision(&a, &id).await, 3);
    older_writer(&file, &id);
    // The edit's save conflicts; the repair save after the reload fails.
    window.fail_save_after(1);
    let lost = set_deny(&a, &id, "a3").await;
    assert!(
        matches!(lost, Err(HostBookError::Store(StoreError::Io(_)))),
        "{lost:?}"
    );
    assert_eq!(saved_deny(&file, &id), ["b"]);
    assert_eq!(revision(&a, &id).await, 3, "nothing new is published");
    // Writes work again. A label edit reloads and repairs first, and asks
    // for another try on the list it took in.
    let retried = relabel(&a, &id, "mine").await;
    assert!(
        matches!(retried, Err(HostBookError::Store(StoreError::Conflict))),
        "{retried:?}"
    );
    assert_eq!(saved_deny(&file, &id), ["b"]);
    assert_eq!(file.saved().policy_revision(&id).unwrap().get(), 4);
    assert_eq!(file.saved(), a.snapshot().await);
    relabel(&a, &id, "mine").await.unwrap();
    let saved = file.saved();
    assert_eq!(saved.host(&id).unwrap().label.as_str(), "mine");
    assert_eq!(saved_deny(&file, &id), ["b"]);
    assert_eq!(saved.policy_revision(&id).unwrap().get(), 4);
}

/// A reload that fails, as a file that does not parse does, leaves the
/// book on its old list, and no edit saves over the file it could not
/// take in.
#[tokio::test]
async fn after_a_failed_reload_no_edit_saves_over_the_file() {
    let (file, [(window, a), _]) = two_windows().await;
    let (id, _) = guarded_host(&a).await;
    // B reads A's host, then saves a new policy for it.
    let b = HostBook::open(Arc::new(Window::new(&file)) as Arc<dyn HostStore>)
        .await
        .unwrap();
    set_deny(&b, &id, "b").await.unwrap();
    window.fail_load_after(0);
    let lost = relabel(&a, &id, "mine").await;
    assert!(
        matches!(lost, Err(HostBookError::Store(StoreError::Corrupt(_)))),
        "{lost:?}"
    );
    let retried = relabel(&a, &id, "mine").await;
    assert!(
        matches!(retried, Err(HostBookError::Store(StoreError::Conflict))),
        "{retried:?}"
    );
    assert_eq!(saved_deny(&file, &id), ["b"]);
    assert_eq!(
        a.guard_policy(&id).await.unwrap(),
        b.guard_policy(&id).await.unwrap()
    );
    relabel(&a, &id, "mine").await.unwrap();
    assert_eq!(saved_deny(&file, &id), ["b"]);
}

/// A reload whose revisions cannot be reconciled is refused, and so is
/// every edit after it until they can be: none saves over the file.
#[tokio::test]
async fn after_a_failed_reconciliation_no_edit_saves_over_the_file() {
    let (file, [(_, a), _]) = two_windows().await;
    let (id, _) = guarded_host(&a).await;
    // Both lists hold the last revision, each for another policy: the one
    // taken in would need a revision past the last.
    let top = PolicyRevision::MAX;
    file.write(|inventory| inventory.set_policy_revision(&id, top).unwrap());
    let a = HostBook::open(Arc::new(Window::new(&file)) as Arc<dyn HostStore>)
        .await
        .unwrap();
    file.write(|theirs| {
        let mut host = theirs.host(&id).unwrap().clone();
        host.settings.guard = deny(&["b"]);
        theirs.put_host(host).unwrap();
    });
    for _ in 0..2 {
        let refused = relabel(&a, &id, "mine").await;
        assert!(
            matches!(
                refused,
                Err(HostBookError::Hosts(HostsError::PolicyRevisions(_)))
            ),
            "{refused:?}"
        );
        assert_eq!(saved_deny(&file, &id), ["b"]);
        assert_eq!(file.saved().host(&id).unwrap().label.as_str(), "db");
    }
}

/// A save that fails outright leaves the book and its version as they
/// were: the next edit saves on top of the same file.
#[tokio::test]
async fn after_a_failed_save_the_next_edit_saves() {
    let (file, [(window, a), _]) = two_windows().await;
    let (id, _) = guarded_host(&a).await;
    window.fail_save_after(0);
    let failed = set_deny(&a, &id, "a1").await;
    assert!(
        matches!(failed, Err(HostBookError::Store(StoreError::Io(_)))),
        "{failed:?}"
    );
    assert_eq!(revision(&a, &id).await, 1);
    set_deny(&a, &id, "a1").await.unwrap();
    assert_eq!(saved_deny(&file, &id), ["a1"]);
    assert_eq!(file.saved().policy_revision(&id).unwrap().get(), 2);
}

/// The saved hosts' side of the fence, with the real book: a guard turned on
/// is published under the lock a start holds from its check to the end of the
/// poll that queues its command. Run in each order, and with the change
/// arriving on another thread while the command is being queued.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_guard_edit_and_the_queueing_of_a_start_are_ordered_by_the_fence() {
    use std::sync::atomic::AtomicUsize;

    let (_store, book) = book().await;
    let book = Arc::new(book);
    let host = sample(&book, "Alpha");
    let id = host.id.clone();
    book.edit(|i| i.put_host(host)).await.unwrap();
    let guard_on = |book: Arc<HostBook>, id: HostId| async move {
        book.edit(|inventory| {
            let mut host = inventory.host(&id).unwrap().clone();
            host.set_tags(vec![tauminus_domain::Tag::parse("prod").unwrap()])?;
            inventory.put_host(host)
        })
        .await
        .unwrap();
    };

    // The edit is published before the queueing: nothing is queued.
    let fence = book.admit_agent(&id).await.unwrap();
    let queued = AtomicUsize::new(0);
    guard_on(Arc::clone(&book), id.clone()).await;
    let result = fence.enqueue(async {
        queued.fetch_add(1, Ordering::SeqCst);
    });
    assert_eq!(result, Err(crate::ports::Withheld::Stale));
    assert_eq!(queued.load(Ordering::SeqCst), 0);

    // A decision taken now is refused outright: the guard is on.
    assert!(book.admit_agent(&id).await.is_err());

    // The edit comes while the command is being queued: it waits for the
    // queueing, so it is published after it, and the start was admitted. The
    // edit task does not begin until the command is inside the queueing, which
    // holds the lock, so the edit cannot come first.
    let (_store, book) = self::book().await;
    let book = Arc::new(book);
    let host = sample(&book, "Beta");
    let id = host.id.clone();
    book.edit(|i| i.put_host(host)).await.unwrap();
    let fence = book.admit_agent(&id).await.unwrap();
    let log = Arc::new(StdMutex::new(Vec::<&'static str>::new()));
    let (inside, entered) = tokio::sync::oneshot::channel::<()>();
    let edit = {
        let (book, id, log) = (Arc::clone(&book), id.clone(), Arc::clone(&log));
        let edit = guard_on(book, id);
        tokio::spawn(async move {
            entered.await.unwrap();
            edit.await;
            log.lock().unwrap().push("edit published");
        })
    };
    // The queueing signals that it holds the lock, then takes long enough that
    // an edit that did not wait would be published inside it.
    let result = fence.enqueue(async {
        inside.send(()).unwrap();
        std::thread::park_timeout(std::time::Duration::from_millis(300));
        log.lock().unwrap().push("command queued");
    });
    assert_eq!(result, Ok(()));
    edit.await.unwrap();
    assert_eq!(*log.lock().unwrap(), ["command queued", "edit published"]);
}

/// A command that cannot be queued in one poll is dropped, which queues
/// nothing, and the decision stands for the next try.
#[tokio::test]
async fn a_command_that_cannot_be_queued_at_once_is_busy_and_leaves_the_decision() {
    let (_store, book) = book().await;
    let host = sample(&book, "Gamma");
    let id = host.id.clone();
    book.edit(|i| i.put_host(host)).await.unwrap();
    let fence = book.admit_agent(&id).await.unwrap();
    let busy = fence.enqueue(std::future::pending::<()>());
    assert_eq!(busy, Err(crate::ports::Withheld::Busy));
    assert_eq!(fence.enqueue(async {}), Ok(()));
}

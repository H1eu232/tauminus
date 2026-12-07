// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::ports::BoxFuture;

use super::*;

#[derive(Clone, Copy)]
enum ImportFault {
    RenameNotApplied,
    LostRenameReply,
    DirectoryFlush,
}

type ConcurrentEdit = Box<dyn FnOnce(&mut Inventory) + Send>;

#[derive(Default)]
struct MemoryStore {
    import_fault: StdMutex<Option<ImportFault>>,
    after_publish: StdMutex<Option<ConcurrentEdit>>,
    fail_read: AtomicBool,
    saved: StdMutex<Option<Inventory>>,
    fail: AtomicBool,
    /// The next save reports that another window changed the list.
    conflict: AtomicBool,
    next: AtomicUsize,
    /// How long each save takes, in milliseconds: a slow disk.
    slow: std::sync::atomic::AtomicU64,
}

impl HostStore for MemoryStore {
    fn load(&self) -> BoxFuture<'_, Result<(Inventory, StoreVersion), StoreError>> {
        if self.fail_read.load(Ordering::Relaxed) {
            return Box::pin(async { Err(std::io::Error::other("reread failed").into()) });
        }
        let inventory = self.saved.lock().unwrap().clone().unwrap_or_default();
        Box::pin(async move { Ok((inventory, StoreVersion(None))) })
    }

    fn save<'a>(
        &'a self,
        inventory: &'a Inventory,
        _read: StoreVersion,
    ) -> BoxFuture<'a, Result<StoreVersion, StoreError>> {
        Box::pin(async move {
            let slow = self.slow.load(Ordering::Relaxed);
            if slow > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(slow)).await;
            }
            if self.fail.load(Ordering::Relaxed) {
                return Err(StoreError::Io(std::io::Error::other("disk full")));
            }
            if self.conflict.swap(false, Ordering::Relaxed) {
                return Err(StoreError::Conflict);
            }
            let fault = self.import_fault.lock().unwrap().take();
            if matches!(fault, Some(ImportFault::RenameNotApplied)) {
                return Err(
                    ImportPublicationUncertain::error(std::io::ErrorKind::TimedOut.into()).into(),
                );
            }
            let mut published = inventory.clone();
            if let Some(edit) = self.after_publish.lock().unwrap().take() {
                edit(&mut published);
            }
            *self.saved.lock().unwrap() = Some(published);
            match fault {
                Some(ImportFault::DirectoryFlush) => {
                    return Err(ImportPublicationUncertain::after_rename(
                        std::io::Error::other("directory flush failed"),
                        StoreVersion(Some(42)),
                    )
                    .into());
                }
                Some(ImportFault::LostRenameReply) => {
                    return Err(ImportPublicationUncertain::error(std::io::Error::other(
                        "rename reply lost",
                    ))
                    .into());
                }
                _ => {}
            }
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
    /// Saves to let through before the one whose rename lands and whose
    /// directory flush then fails.
    flush_fails_after: StdMutex<Option<usize>>,
    /// How long a save waits for the writer before its rename, when set.
    stall: StdMutex<Option<std::time::Duration>>,
}

impl Window {
    fn new(file: &Arc<SharedFile>) -> Self {
        Self {
            file: Arc::clone(file),
            load_fails_after: StdMutex::new(None),
            save_fails_after: StdMutex::new(None),
            flush_fails_after: StdMutex::new(None),
            stall: StdMutex::new(None),
        }
    }

    /// Makes each later save wait `wait` before its rename, as a disk or
    /// another process holding the writer lock does. An untimed save goes
    /// on in the background when its caller stops waiting, as the store's
    /// blocking writer does; a timed one is renamed only before its
    /// deadline (`save_by`).
    fn stall_saves(&self, wait: std::time::Duration) {
        *self.stall.lock().unwrap() = Some(wait);
    }

    /// Writes `inventory` if the file is still at `read`.
    fn commit(
        file: &SharedFile,
        inventory: Inventory,
        read: StoreVersion,
    ) -> Result<StoreVersion, StoreError> {
        let mut file = file.file.lock().unwrap();
        if read != StoreVersion(Some(file.0)) {
            return Err(StoreError::Conflict);
        }
        *file = (file.0 + 1, Some(inventory));
        Ok(StoreVersion(Some(file.0)))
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

    /// Fails the save after the next `n`, once, after its rename: the file
    /// holds the new list and the save reports an error.
    fn fail_flush_after(&self, n: usize) {
        *self.flush_fails_after.lock().unwrap() = Some(n);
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
            if Self::fails(&self.flush_fails_after) {
                Self::commit(&self.file, inventory.clone(), read)?;
                return Err(StoreError::Io(std::io::Error::other(
                    "directory flush failed",
                )));
            }
            let stall = *self.stall.lock().unwrap();
            let Some(wait) = stall else {
                return Self::commit(&self.file, inventory.clone(), read);
            };
            let file = Arc::clone(&self.file);
            let inventory = inventory.clone();
            tokio::spawn(async move {
                tokio::time::sleep(wait).await;
                Self::commit(&file, inventory, read)
            })
            .await
            .unwrap()
        })
    }

    fn save_by<'a>(
        &'a self,
        inventory: &'a Inventory,
        read: StoreVersion,
        deadline: ImportDeadline,
    ) -> BoxFuture<'a, Result<StoreVersion, StoreError>> {
        Box::pin(async move {
            if read != StoreVersion(Some(self.file.file.lock().unwrap().0)) {
                return Err(StoreError::Conflict);
            }
            let stall = *self.stall.lock().unwrap();
            if let Some(wait) = stall {
                tokio::select! {
                    () = tokio::time::sleep(wait) => {}
                    () = tokio::time::sleep_until(deadline.at) => {
                        return Err(ImportExpired::error().into());
                    }
                }
            }
            Self::commit(&self.file, inventory.clone(), read)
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
async fn overlapping_tunnel_deletions_are_both_persisted() {
    use tauminus_domain::ForwardId;
    let (store, book) = book().await;
    let mut host = sample(&book, "db");
    host.forwards = vec![pg_rule("one"), pg_rule("two"), pg_rule("keep")];
    let id = host.id.clone();
    book.edit(|inventory| inventory.put_host(host))
        .await
        .unwrap();
    let (a, b) = tokio::join!(
        book.edit_forward(&id, ForwardEdit::Delete(ForwardId::parse("one").unwrap())),
        book.edit_forward(&id, ForwardEdit::Delete(ForwardId::parse("two").unwrap()))
    );
    a.unwrap();
    b.unwrap();
    let reopened = HostBook::open(store as Arc<dyn HostStore>).await.unwrap();
    let rules = reopened.forward_rules(&id).await.unwrap();
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].id, ForwardId::parse("keep").unwrap());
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

#[tokio::test]
async fn a_published_group_delete_with_a_failed_flush_updates_the_live_host_before_retry() {
    let (store, book) = book().await;
    let (host_id, group_id) = guarded_host(&book).await;
    book.edit(|inventory| {
        let mut group = inventory.group(&group_id).unwrap().clone();
        group.settings.port = Some(2222);
        inventory.put_group(group)
    })
    .await
    .unwrap();
    *store.import_fault.lock().unwrap() = Some(ImportFault::DirectoryFlush);
    let error = book
        .edit(|inventory| inventory.remove_group(&group_id).map(drop))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("directory flush failed"));
    assert!(book.snapshot().await.group(&group_id).is_none());
    let mut host = book.snapshot().await.host(&host_id).unwrap().clone();
    assert_eq!(host.settings.port, Some(2222));
    host.label = Label::parse("db renamed").unwrap();
    book.edit(|inventory| inventory.put_host(host))
        .await
        .unwrap();
    assert_eq!(
        store
            .saved
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .host(&host_id)
            .unwrap()
            .settings
            .port,
        Some(2222)
    );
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

/// A window whose list holds revision 3 of a guarded host, and an older
/// writer's file at revision 2 for it: taking the file in needs a repair.
async fn behind_an_older_writer() -> (Arc<SharedFile>, Arc<Window>, HostBook, HostId) {
    let (file, [(window, a), _]) = two_windows().await;
    let (id, _) = guarded_host(&a).await;
    set_deny(&a, &id, "a1").await.unwrap();
    set_deny(&a, &id, "a2").await.unwrap();
    assert_eq!(revision(&a, &id).await, 3);
    older_writer(&file, &id);
    (file, window, a, id)
}

/// A preview reads the file and writes nothing, even when taking the
/// file in would need a repair save (ADR 0032). The book keeps its list,
/// and the next edit reloads and repairs as after a conflict.
#[tokio::test]
async fn a_preview_of_a_file_that_needs_a_repair_saves_nothing() {
    let (file, _window, a, id) = behind_an_older_writer().await;
    let saves = file.file.lock().unwrap().0;
    let on_disk = file.saved();
    let held = a.snapshot().await;

    let states = a
        .config_states(&[reached("db", "vinh", "db.example.com", 22)])
        .await
        .unwrap();

    assert_eq!(states, [ConfigState::Added("db".into())]);
    assert_eq!(file.file.lock().unwrap().0, saves, "no save");
    assert_eq!(file.saved(), on_disk);
    assert_eq!(
        a.snapshot().await,
        held,
        "the repaired list is not taken in"
    );
    let retried = relabel(&a, &id, "mine").await;
    assert!(
        matches!(retried, Err(HostBookError::Store(StoreError::Conflict))),
        "{retried:?}"
    );
    assert_eq!(saved_deny(&file, &id), ["b"]);
    assert_eq!(file.saved().policy_revision(&id).unwrap().get(), 4);
}

/// An import past its deadline saves nothing, its repair save included:
/// one that would rename after the deadline is refused, and the import
/// fails with "nothing was saved". Both the import with nothing to add
/// (its read finds the file changed) and the one whose save conflicts
/// reload and need the repair.
#[tokio::test(start_paused = true)]
async fn a_timed_import_never_renames_a_repair_after_its_deadline() {
    for entry in [
        reached("db", "vinh", "db.example.com", 22),
        reached("web", "vinh", "web.internal", 22),
    ] {
        let (file, window, a, id) = behind_an_older_writer().await;
        let saves = file.file.lock().unwrap().0;
        let on_disk = file.saved();
        let held = a.snapshot().await;
        let wait = std::time::Duration::from_secs(5);
        window.stall_saves(wait);
        let until = tokio::time::Instant::now() + std::time::Duration::from_secs(1);

        let result = a
            .import_entries_by(IMPORT_GROUP, vec![entry.clone()], until)
            .await;

        assert!(
            matches!(result, Err(HostBookError::TimedOut)),
            "{}: {result:?}",
            entry.alias
        );
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("nothing was saved")
        );
        tokio::time::sleep(wait * 2).await;
        assert_eq!(file.file.lock().unwrap().0, saves, "{}", entry.alias);
        assert_eq!(file.saved(), on_disk);
        assert_eq!(a.snapshot().await, held);
        assert_eq!(revision(&a, &id).await, 3);
    }
}

/// A cloud import's save is bounded as a file import's: one that stalls
/// past its deadline fails with nothing saved, and its stalled save never
/// lands after. Within the deadline the same import saves its hosts.
#[tokio::test(start_paused = true)]
async fn a_timed_cloud_import_saves_nothing_after_its_deadline() {
    let file = Arc::new(SharedFile::default());
    let window = Arc::new(Window::new(&file));
    let book = HostBook::open(Arc::clone(&window) as Arc<dyn HostStore>)
        .await
        .unwrap();
    let listing = crate::cloud::Listing {
        provider: "AWS EC2".into(),
        account: "111122223333".into(),
        instances: vec![crate::cloud::Instance {
            origin: tauminus_domain::Origin::parse("aws-ec2:111122223333:eu-west-1:i-1").unwrap(),
            name: "web".into(),
            public: Some("203.0.113.7".into()),
            private: None,
            user: None,
            tags: Vec::new(),
            region: "eu-west-1".into(),
        }],
        whole: vec!["aws-ec2:111122223333".into()],
        unreadable: 0,
        failed: Vec::new(),
    };
    let saves = file.file.lock().unwrap().0;
    let wait = std::time::Duration::from_secs(5);
    window.stall_saves(wait);
    let limit = std::time::Duration::from_secs(1);

    let result = book
        .import_cloud_by(
            &listing,
            crate::cloud::Address::Public,
            tokio::time::Instant::now() + limit,
        )
        .await;

    assert!(matches!(result, Err(HostBookError::TimedOut)), "{result:?}");
    tokio::time::sleep(wait * 2).await;
    assert_eq!(file.file.lock().unwrap().0, saves);
    assert_eq!(book.snapshot().await.hosts().count(), 0);

    *window.stall.lock().unwrap() = None;
    let (report, inventory) = book
        .import_cloud_by(
            &listing,
            crate::cloud::Address::Public,
            tokio::time::Instant::now() + limit,
        )
        .await
        .unwrap();
    assert_eq!(report.added.len(), 1);
    assert_eq!(report.durability_warning, None);
    assert_eq!(file.saved(), inventory);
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

/// A group delete whose rename lands and whose directory flush fails: the
/// book takes in the file, so the port the delete copied onto the host is
/// in the list and the next edit keeps it.
#[tokio::test]
async fn a_save_that_fails_after_its_rename_leaves_the_list_equal_to_the_file() {
    let (file, [(window, a), _]) = two_windows().await;
    let (id, group) = guarded_host(&a).await;
    a.edit(|inventory| {
        let mut team = inventory.group(&group).unwrap().clone();
        team.settings.port = Some(2222);
        inventory.put_group(team)
    })
    .await
    .unwrap();
    assert_eq!(a.snapshot().await.host(&id).unwrap().settings.port, None);
    window.fail_flush_after(0);
    let failed = a
        .edit(|inventory| inventory.remove_group(&group).map(drop))
        .await;
    assert!(
        matches!(failed, Err(HostBookError::Store(StoreError::Io(_)))),
        "{failed:?}"
    );
    assert_eq!(file.saved().host(&id).unwrap().settings.port, Some(2222));
    assert_eq!(a.snapshot().await, file.saved());
    assert_eq!(*a.revised().inventory, file.saved());
    // The next edit builds on the file, with no conflict, and keeps the port.
    a.edit(|inventory| {
        let mut host = inventory.host(&id).unwrap().clone();
        host.label = Label::parse("db-1").unwrap();
        inventory.put_host(host)
    })
    .await
    .unwrap();
    let saved = file.saved();
    assert_eq!(saved.host(&id).unwrap().label.as_str(), "db-1");
    assert_eq!(saved.host(&id).unwrap().settings.port, Some(2222));
    assert!(saved.group(&group).is_none());
}

/// A sync merge whose save fails after its rename leaves the list equal to
/// the file as well.
#[tokio::test]
async fn a_merge_that_fails_after_its_rename_leaves_the_list_equal_to_the_file() {
    let (file, [(window, a), _]) = two_windows().await;
    let (id, _) = guarded_host(&a).await;
    let expected = a.snapshot().await;
    let mut next = expected.clone();
    let mut host = next.host(&id).unwrap().clone();
    host.label = Label::parse("merged").unwrap();
    next.put_host(host).unwrap();
    window.fail_flush_after(0);
    let failed = a.replace_if(&expected, next).await;
    assert!(
        matches!(failed, Err(HostBookError::Store(StoreError::Io(_)))),
        "{failed:?}"
    );
    assert_eq!(file.saved().host(&id).unwrap().label.as_str(), "merged");
    assert_eq!(a.snapshot().await, file.saved());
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

/// A saved host as Add host would make it: a name, an address, a user and
/// a port.
fn saved(book: &HostBook, label: &str, address: &str, user: &str, port: Option<u16>) -> Host {
    let mut host = Host::new(
        book.new_host_id().unwrap(),
        Label::parse(label).unwrap(),
        HostName::parse(address).unwrap(),
    );
    host.settings.user = Some(UserName::parse(user).unwrap());
    host.settings.port = port;
    host
}

fn reached(alias: &str, user: &str, hostname: &str, port: u16) -> ConfigHost {
    ConfigHost {
        user: Some(user.into()),
        port: Some(port),
        ..entry(alias, hostname)
    }
}

#[tokio::test]
async fn a_config_import_past_its_deadline_saves_nothing() {
    let (store, book) = book().await;
    let entries = vec![reached("db", "vinh", "db.internal", 22)];

    // The deadline passes once the change is made, before the save.
    let late = book
        .import_entries_by(IMPORT_GROUP, entries.clone(), tokio::time::Instant::now())
        .await;
    assert!(matches!(late, Err(HostBookError::TimedOut)), "{late:?}");
    // Or while another edit holds the list.
    let held = book.inventory.lock().await;
    let waited = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        book.import_entries_by(
            IMPORT_GROUP,
            entries,
            tokio::time::Instant::now() + std::time::Duration::from_millis(50),
        ),
    )
    .await
    .expect("the import waited past its deadline");
    drop(held);
    assert!(matches!(waited, Err(HostBookError::TimedOut)), "{waited:?}");

    assert!(store.saved.lock().unwrap().is_none());
    assert_eq!(book.snapshot().await, Inventory::default());
}

#[tokio::test]
async fn import_reconciles_an_uncertain_rename_or_failed_directory_flush_with_the_actual_file() {
    for landed in [false, true] {
        let (store, book) = book().await;
        *store.import_fault.lock().unwrap() = Some(if landed {
            ImportFault::DirectoryFlush
        } else {
            ImportFault::RenameNotApplied
        });
        if landed {
            let other = saved(&book, "other", "other.internal", "ops", None);
            *store.after_publish.lock().unwrap() =
                Some(Box::new(move |list| list.put_host(other).unwrap()));
        }
        let result = book
            .import_entries_by(
                IMPORT_GROUP,
                vec![
                    reached("db", "user", "db.internal", 22),
                    reached("db", "ops", "different.internal", 22),
                ],
                tokio::time::Instant::now() + std::time::Duration::from_secs(3),
            )
            .await;
        if landed {
            let (report, inventory) = result.unwrap();
            assert_eq!(report.added.len(), 1);
            assert!(inventory.hosts().any(|h| h.label.as_str() == "other"));
            assert_eq!(report.skipped, [("db".into(), "already saved".into())]);
            assert_eq!(inventory.hosts().count(), 2);
            let warning = report
                .durability_warning
                .expect("a visible write is not a durable one");
            assert!(warning.contains("may be lost after a crash"), "{warning}");
            assert!(warning.contains("directory flush failed"), "{warning}");
            assert_eq!(book.snapshot().await, inventory);
            assert_eq!(store.saved.lock().unwrap().as_ref(), Some(&inventory));
        } else {
            let message = result.unwrap_err().to_string();
            assert!(message.contains("reloaded"), "{message}");
            assert!(!message.contains("nothing was saved"), "{message}");
            assert_eq!(book.snapshot().await, Inventory::default());
        }
    }
}

#[tokio::test]
async fn a_lost_rename_reply_checks_imported_records_among_concurrent_changes() {
    #[derive(Clone, Copy)]
    enum Change {
        Unrelated,
        ImportedHostDeleted,
        ImportedGroupRenamed,
    }
    for change in [
        Change::Unrelated,
        Change::ImportedHostDeleted,
        Change::ImportedGroupRenamed,
    ] {
        let (store, book) = book().await;
        let old = saved(&book, "old", "old.internal", "ops", None);
        let retired = old.id.clone();
        book.edit(|list| list.put_host(old)).await.unwrap();
        let other = saved(&book, "other", "other.internal", "ops", None);
        *store.import_fault.lock().unwrap() = Some(ImportFault::LostRenameReply);
        *store.after_publish.lock().unwrap() = Some(Box::new(move |list| {
            list.remove_host(&retired).unwrap();
            list.put_host(other).unwrap();
            let imported = list
                .hosts()
                .find(|h| h.label.as_str() == "db")
                .unwrap()
                .clone();
            match change {
                Change::Unrelated => {}
                Change::ImportedHostDeleted => {
                    list.remove_host(&imported.id).unwrap();
                }
                Change::ImportedGroupRenamed => {
                    let mut group = list
                        .group(imported.group.as_ref().unwrap())
                        .unwrap()
                        .clone();
                    group.name = Label::parse("moved").unwrap();
                    list.put_group(group).unwrap();
                }
            }
        }));
        let result = book
            .import_entries_by(
                IMPORT_GROUP,
                vec![
                    reached("db", "user", "db.internal", 22),
                    reached("db", "ops", "another.internal", 22),
                ],
                tokio::time::Instant::now() + std::time::Duration::from_secs(3),
            )
            .await;
        if matches!(change, Change::Unrelated) {
            let (report, list) = result.unwrap();
            assert_eq!(report.added.len(), 1);
            assert_eq!(report.skipped, [("db".into(), "already saved".into())]);
            assert!(
                report
                    .durability_warning
                    .unwrap()
                    .contains("rename reply lost")
            );
            assert_eq!(list.hosts().count(), 2);
        } else {
            assert!(result.unwrap_err().to_string().contains("does not match"));
        }
        assert_eq!(Some(book.snapshot().await), *store.saved.lock().unwrap());
    }
}

#[tokio::test]
async fn an_all_skipped_import_detects_a_host_removed_in_another_window() {
    let file = Arc::new(SharedFile::default());
    let first = HostBook::open(Arc::new(Window::new(&file))).await.unwrap();
    let entries = vec![reached("db", "ops", "db.internal", 22)];
    let (report, _) = first
        .import_entries(IMPORT_GROUP, entries.clone())
        .await
        .unwrap();
    let other = HostBook::open(Arc::new(Window::new(&file))).await.unwrap();
    other
        .edit(|list| list.remove_host(&report.added[0]).map(|_| ()))
        .await
        .unwrap();
    let result = first.import_entries(IMPORT_GROUP, entries.clone()).await;
    assert!(matches!(
        result,
        Err(HostBookError::Store(StoreError::Conflict))
    ));
    assert_eq!(first.snapshot().await, file.saved());
    let (retried, _) = first.import_entries(IMPORT_GROUP, entries).await.unwrap();
    assert_eq!(retried.added.len(), 1);
    assert_eq!(retried.skipped, Vec::<(String, String)>::new());
}

#[tokio::test]
async fn failed_reread_preserves_only_a_confirmed_publication_and_its_version() {
    for uncertain in [false, true] {
        let (store, book) = book().await;
        *store.import_fault.lock().unwrap() = Some(if uncertain {
            ImportFault::LostRenameReply
        } else {
            ImportFault::DirectoryFlush
        });
        store.fail_read.store(true, Ordering::Relaxed);
        let result = book
            .import_entries_by(
                IMPORT_GROUP,
                vec![
                    reached("db", "user", "db.internal", 22),
                    reached("db", "ops", "other.internal", 22),
                ],
                tokio::time::Instant::now() + std::time::Duration::from_secs(3),
            )
            .await;
        if uncertain {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("could not be verified")
            );
            assert_eq!(book.snapshot().await, Inventory::default());
        } else {
            let (report, list) = result.unwrap();
            assert_eq!(report.added.len(), 1);
            assert_eq!(report.skipped, [("db".into(), "already saved".into())]);
            assert!(report.durability_warning.unwrap().contains("reread failed"));
            assert_eq!(book.snapshot().await, list);
            assert_eq!(book.version(), StoreVersion(Some(42)));
        }
    }
}

#[tokio::test]
async fn a_config_import_whose_store_waits_past_the_deadline_saves_nothing() {
    let (store, book) = book().await;
    store.slow.store(300, Ordering::Relaxed);
    let result = book
        .import_entries_by(
            IMPORT_GROUP,
            vec![reached("db", "vinh", "db.internal", 22)],
            tokio::time::Instant::now() + std::time::Duration::from_millis(50),
        )
        .await;
    assert!(matches!(result, Err(HostBookError::TimedOut)));
    assert!(store.saved.lock().unwrap().is_none());
    assert_eq!(book.snapshot().await, Inventory::default());
}

#[tokio::test]
async fn a_config_preview_marks_what_an_import_would_skip_and_saves_nothing() {
    let (store, book) = book().await;
    let db = saved(&book, "db", "db.internal", "vinh", Some(22));
    book.edit(|i| i.put_host(db)).await.unwrap();
    let ids = store.next.load(Ordering::Relaxed);
    let mut jumped = reached("db-via-bastion", "vinh", "db.internal", 22);
    jumped.proxy_jump = Some("bastion".into());
    let mut refused = entry("broken", "broken.internal");
    refused.problem = Some("ssh -G failed".into());
    let entries = vec![
        reached("db-alias", "vinh", "DB.internal", 22),
        reached("db", "root", "other.internal", 22),
        reached("db-root", "root", "db.internal", 22),
        reached("db-2222", "vinh", "db.internal", 2222),
        jumped,
        reached("web", "vinh", "web.internal", 22),
        refused,
        entry("bad", "bad host"),
    ];

    let states = book.config_states(&entries).await.unwrap();

    assert_eq!(
        [
            // At the address of the host saved as db, in any case.
            ConfigState::Added("db".into()),
            // The name is taken.
            ConfigState::Added("db".into()),
            // At db's address as another user, on another port, or through
            // a jump host: the address is what counts (spec 4.4-R2).
            ConfigState::Added("db".into()),
            ConfigState::Added("db".into()),
            ConfigState::Added("db".into()),
            ConfigState::New,
            ConfigState::Problem("ssh -G failed".into()),
        ],
        states[..7]
    );
    assert!(
        matches!(&states[7], ConfigState::Problem(reason) if reason.contains("bad host")),
        "{:?}",
        states[7]
    );
    let saved = store.saved.lock().unwrap().clone().unwrap();
    assert_eq!(saved.hosts().count(), 1, "a preview saves nothing");
    assert_eq!(store.next.load(Ordering::Relaxed), ids, "nor makes an id");
}

#[tokio::test]
async fn a_config_preview_marks_against_what_another_window_saved_since() {
    let (file, [(_, first), (_, other)]) = two_windows().await;
    let db = saved(&first, "db", "db.internal", "vinh", None);
    let db_id = db.id.clone();
    first.edit(|i| i.put_host(db)).await.unwrap();
    other.saved_now().await.unwrap();
    // The other window removes db and adds web; the first still holds db.
    other
        .edit(|i| i.remove_host(&db_id).map(|_| ()))
        .await
        .unwrap();
    let web = saved(&other, "web", "web.internal", "vinh", None);
    other.edit(|i| i.put_host(web)).await.unwrap();
    let entries = vec![
        reached("db", "vinh", "db.internal", 22),
        reached("web-alias", "vinh", "web.internal", 22),
    ];

    let states = first.config_states(&entries).await.unwrap();

    assert_eq!(
        states,
        [ConfigState::New, ConfigState::Added("web".into())],
        "marked against the file, not the list this window loaded"
    );
    assert_eq!(
        first.snapshot().await,
        file.saved(),
        "and the list taken in"
    );
    // The alias freed by the other window imports.
    let (report, _) = first
        .import_entries(IMPORT_GROUP, entries[..1].to_vec())
        .await
        .unwrap();
    assert_eq!(report.added.len(), 1);
    assert_eq!(report.skipped, Vec::<(String, String)>::new());
}

#[tokio::test]
async fn a_config_preview_that_cannot_read_the_hosts_fails_and_keeps_the_list() {
    let (_, [(window, first), (_, other)]) = two_windows().await;
    let db = saved(&first, "db", "db.internal", "vinh", None);
    first.edit(|i| i.put_host(db)).await.unwrap();
    let before = first.snapshot().await;
    other.saved_now().await.unwrap();
    let web = saved(&other, "web", "web.internal", "vinh", None);
    other.edit(|i| i.put_host(web)).await.unwrap();
    window.fail_load_after(0);

    let result = first
        .config_states(&[reached("web-alias", "vinh", "web.internal", 22)])
        .await;

    assert!(
        matches!(result, Err(HostBookError::Store(StoreError::Corrupt(_)))),
        "never marks against a list it could not check: {result:?}"
    );
    assert_eq!(first.snapshot().await, before);
    // The next reading takes the other window's host in.
    assert_eq!(
        first
            .config_states(&[reached("web-alias", "vinh", "web.internal", 22)])
            .await
            .unwrap(),
        [ConfigState::Added("web".into())]
    );
}

#[tokio::test]
async fn a_config_import_skips_an_alias_at_an_address_saved_before() {
    let (_, book) = book().await;
    let db = saved(&book, "db", "db.internal", "vinh", None);
    book.edit(|i| i.put_host(db)).await.unwrap();
    let entries = vec![
        reached("db-alias", "vinh", "db.internal", 22),
        reached("db-root", "root", "DB.internal", 2222),
        // Two aliases at one address in one config are both kept.
        reached("pair-a", "vinh", "pair.internal", 22),
        reached("pair-b", "root", "pair.internal", 22),
    ];

    let (report, inventory) = book
        .import_entries(IMPORT_GROUP, entries.clone())
        .await
        .unwrap();

    let added: Vec<_> = report
        .added
        .iter()
        .map(|id| inventory.host(id).unwrap().label.as_str())
        .collect();
    assert_eq!(added, ["pair-a", "pair-b"]);
    assert_eq!(
        report.skipped,
        [
            ("db-alias".to_owned(), "already added as db".to_owned()),
            ("db-root".to_owned(), "already added as db".to_owned()),
        ]
    );
    // What the import skipped, a preview now marks; the rest is saved.
    let states = book.config_states(&entries).await.unwrap();
    assert_eq!(
        states,
        [
            ConfigState::Added("db".into()),
            ConfigState::Added("db".into()),
            ConfigState::Added("pair-a".into()),
            ConfigState::Added("pair-b".into()),
        ]
    );
}

#[tokio::test]
async fn another_clients_import_skips_only_a_name_saved_before() {
    let (_, book) = book().await;
    let db = saved(&book, "db", "db.internal", "vinh", None);
    book.edit(|i| i.put_host(db)).await.unwrap();
    // The same endpoint under another name, with its own key: kept, as
    // imports from other clients always kept it (ADR 0029).
    let mut keyed = reached("db-deploy", "vinh", "db.internal", 22);
    keyed.identity_files = vec!["/keys/deploy".into()];
    let putty = Putty(vec![keyed, reached("db", "root", "elsewhere.internal", 22)]);

    let (report, inventory) = book.import(&putty).await.unwrap();

    let added: Vec<_> = report
        .added
        .iter()
        .map(|id| inventory.host(id).unwrap().label.as_str())
        .collect();
    assert_eq!(added, ["db-deploy"]);
    assert_eq!(
        report.skipped,
        [("db".to_owned(), "already saved".to_owned())]
    );
}

fn cloud_listing(instances: &[(&str, &str, &str)]) -> crate::cloud::Listing {
    crate::cloud::Listing {
        provider: "AWS EC2".into(),
        account: "111122223333".into(),
        instances: instances
            .iter()
            .map(|(id, name, address)| crate::cloud::Instance {
                origin: tauminus_domain::Origin::parse(&format!(
                    "aws-ec2:111122223333:eu-west-1:{id}"
                ))
                .unwrap(),
                name: (*name).into(),
                public: Some((*address).into()),
                private: None,
                user: None,
                tags: Vec::new(),
                region: "eu-west-1".into(),
            })
            .collect(),
        whole: vec!["aws-ec2:111122223333".into()],
        unreadable: 0,
        failed: Vec::new(),
    }
}

fn by_label<'a>(list: &'a Inventory, label: &str) -> &'a Host {
    list.hosts().find(|h| h.label.as_str() == label).unwrap()
}

/// An import that only changes saved hosts adds no id to witness it: the
/// reloaded list must show the change itself.
#[tokio::test]
async fn an_update_only_cloud_import_with_a_lost_reply_reports_the_moved_host() {
    for fault in [ImportFault::LostRenameReply, ImportFault::RenameNotApplied] {
        let (store, book) = book().await;
        let first = cloud_listing(&[("i-1", "web", "203.0.113.7")]);
        let (report, list) = book
            .import_cloud(&first, crate::cloud::Address::Public)
            .await
            .unwrap();
        assert_eq!(report.added.len(), 1);
        let web = by_label(&list, "web").id.clone();
        *store.import_fault.lock().unwrap() = Some(fault);

        let result = book
            .import_cloud_by(
                &cloud_listing(&[("i-1", "web", "203.0.113.9")]),
                crate::cloud::Address::Public,
                tokio::time::Instant::now() + std::time::Duration::from_secs(3),
            )
            .await;

        let address = |list: &Inventory| list.host(&web).unwrap().address.as_str().to_owned();
        if matches!(fault, ImportFault::LostRenameReply) {
            let (report, list) = result.unwrap();
            assert_eq!(report.moved, std::slice::from_ref(&web));
            assert_eq!(report.added, Vec::<HostId>::new());
            assert_eq!(report.skipped, Vec::<(String, String)>::new());
            assert!(
                report
                    .durability_warning
                    .unwrap()
                    .contains("rename reply lost")
            );
            assert_eq!(address(&list), "203.0.113.9");
        } else {
            let message = result.unwrap_err().to_string();
            assert!(message.contains("does not match"), "{message}");
            assert_eq!(address(&book.snapshot().await), "203.0.113.7");
        }
        assert_eq!(Some(book.snapshot().await), *store.saved.lock().unwrap());
    }
}

/// A mixed import whose reply was lost while another edit changed one of
/// its records reports what the list shows and leaves the rest out.
#[tokio::test]
async fn a_mixed_cloud_import_with_a_lost_reply_reports_only_the_changes_that_held() {
    #[derive(Clone, Copy, Debug)]
    enum Later {
        MovedAgain,
        AddedDeleted,
    }
    for later in [Later::MovedAgain, Later::AddedDeleted] {
        let (store, book) = book().await;
        let first = cloud_listing(&[("i-1", "web", "203.0.113.7")]);
        let (_, list) = book
            .import_cloud(&first, crate::cloud::Address::Public)
            .await
            .unwrap();
        let web = by_label(&list, "web").id.clone();
        *store.import_fault.lock().unwrap() = Some(ImportFault::LostRenameReply);
        let moved_web = web.clone();
        *store.after_publish.lock().unwrap() = Some(Box::new(move |list| match later {
            Later::MovedAgain => {
                let mut host = list.host(&moved_web).unwrap().clone();
                host.address = HostName::parse("198.51.100.1").unwrap();
                list.put_host(host).unwrap();
            }
            Later::AddedDeleted => {
                let db = by_label(list, "db").id.clone();
                list.remove_host(&db).unwrap();
            }
        }));

        let (report, list) = book
            .import_cloud_by(
                &cloud_listing(&[("i-1", "web", "203.0.113.9"), ("i-2", "db", "203.0.113.8")]),
                crate::cloud::Address::Public,
                tokio::time::Instant::now() + std::time::Duration::from_secs(3),
            )
            .await
            .unwrap();

        assert!(report.durability_warning.is_some(), "{later:?}");
        match later {
            Later::MovedAgain => {
                assert_eq!(report.moved, Vec::<HostId>::new());
                assert_eq!(report.added, [by_label(&list, "db").id.clone()]);
                assert_eq!(report.skipped, [("web".into(), UNCONFIRMED.into())]);
                assert_eq!(list.host(&web).unwrap().address.as_str(), "198.51.100.1");
            }
            Later::AddedDeleted => {
                assert_eq!(report.moved, std::slice::from_ref(&web));
                assert_eq!(report.added, Vec::<HostId>::new());
                assert_eq!(report.skipped, [("db".into(), UNCONFIRMED.into())]);
                assert!(list.hosts().all(|h| h.label.as_str() != "db"));
            }
        }
        assert_eq!(Some(book.snapshot().await), *store.saved.lock().unwrap());
    }
}

/// A file import whose reply was lost keeps the hosts the list shows and
/// reports a host another edit removed as left out.
#[tokio::test]
async fn a_file_import_with_a_lost_reply_reports_only_the_hosts_that_held() {
    let (store, book) = book().await;
    *store.import_fault.lock().unwrap() = Some(ImportFault::LostRenameReply);
    *store.after_publish.lock().unwrap() = Some(Box::new(|list| {
        let gone = by_label(list, "cache").id.clone();
        list.remove_host(&gone).unwrap();
    }));

    let (report, list) = book
        .import_entries_by(
            IMPORT_GROUP,
            vec![
                reached("db", "ops", "db.internal", 22),
                reached("cache", "ops", "cache.internal", 22),
            ],
            tokio::time::Instant::now() + std::time::Duration::from_secs(3),
        )
        .await
        .unwrap();

    assert_eq!(report.added, [by_label(&list, "db").id.clone()]);
    assert_eq!(report.skipped, [("cache".into(), UNCONFIRMED.into())]);
    assert!(report.durability_warning.is_some());
}

/// The list a reply shows moves with each list held, never with a save
/// that failed, and is read while a slow save holds the list's lock.
#[tokio::test]
async fn the_revised_list_follows_each_held_list() {
    let (store, book) = book().await;
    let start = book.revised();
    let host = sample(&book, "web");
    let id = host.id.clone();
    book.edit(|list| list.put_host(host)).await.unwrap();
    let saved = book.revised();
    assert!(saved.revision > start.revision);
    assert!(saved.inventory.host(&id).is_some());

    store.fail.store(true, Ordering::Relaxed);
    book.edit(|list| list.remove_host(&id).map(drop))
        .await
        .unwrap_err();
    assert_eq!(book.revised().revision, saved.revision);
    store.fail.store(false, Ordering::Relaxed);

    store.slow.store(300, Ordering::Relaxed);
    let book = Arc::new(book);
    let slow = tokio::spawn({
        let book = Arc::clone(&book);
        async move {
            book.edit(|list| list.remove_host(&id).map(drop))
                .await
                .unwrap()
        }
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(book.revised().revision, saved.revision);
    slow.await.unwrap();
    let deleted = book.revised();
    assert!(deleted.revision > saved.revision);
    assert_eq!(*deleted.inventory, book.snapshot().await);
}

/// Two aliases share one import group. A group another instance renamed
/// before the reload fails both; one left alone confirms both. The verdict
/// is per group, so the second host never reuses a half-checked chain.
#[tokio::test]
async fn hosts_in_one_import_group_share_its_verdict_after_an_unconfirmed_write() {
    #[derive(Clone, Copy, Debug)]
    enum Case {
        RenamedAfterRename,
        RenamedWithLostReply,
        Unchanged,
    }
    for case in [
        Case::RenamedAfterRename,
        Case::RenamedWithLostReply,
        Case::Unchanged,
    ] {
        let (store, book) = book().await;
        *store.import_fault.lock().unwrap() = Some(match case {
            Case::RenamedAfterRename => ImportFault::DirectoryFlush,
            Case::RenamedWithLostReply | Case::Unchanged => ImportFault::LostRenameReply,
        });
        if !matches!(case, Case::Unchanged) {
            *store.after_publish.lock().unwrap() = Some(Box::new(|list| {
                let mut group = list
                    .groups()
                    .find(|g| g.name.as_str() == IMPORT_GROUP)
                    .unwrap()
                    .clone();
                group.name = Label::parse("renamed").unwrap();
                list.put_group(group).unwrap();
            }));
        }

        let result = book
            .import_entries_by(
                IMPORT_GROUP,
                vec![
                    reached("db", "ops", "db.internal", 22),
                    reached("cache", "ops", "cache.internal", 22),
                ],
                tokio::time::Instant::now() + std::time::Duration::from_secs(3),
            )
            .await;

        match case {
            Case::RenamedAfterRename => {
                let (report, _) = result.unwrap();
                assert_eq!(report.added, Vec::<HostId>::new(), "{case:?}");
                assert_eq!(
                    report.skipped,
                    [
                        ("db".into(), UNCONFIRMED.into()),
                        ("cache".into(), UNCONFIRMED.into())
                    ],
                    "{case:?}"
                );
            }
            Case::RenamedWithLostReply => {
                let message = result.unwrap_err().to_string();
                assert!(message.contains("does not match"), "{message}");
            }
            Case::Unchanged => {
                let (report, list) = result.unwrap();
                assert_eq!(
                    report.added,
                    [
                        by_label(&list, "db").id.clone(),
                        by_label(&list, "cache").id.clone()
                    ]
                );
                assert_eq!(report.skipped, Vec::<(String, String)>::new());
            }
        }
        assert_eq!(Some(book.snapshot().await), *store.saved.lock().unwrap());
    }
}

fn add_tag(list: &mut Inventory, label: &str, tag: &str) {
    let mut host = by_label(list, label).clone();
    let mut tags = host.tags().to_vec();
    tags.push(tauminus_domain::Tag::parse(tag).unwrap());
    host.set_tags(tags).unwrap();
    list.put_host(host).unwrap();
}

/// A cloud import that only brings a host back removes its gone tag. The
/// witness checks that removal, not the whole tag list: a tag another
/// instance added meanwhile is not the import's, and a gone tag it put
/// back undoes the import's change.
#[tokio::test]
async fn a_back_only_cloud_import_is_witnessed_by_its_tag_change_alone() {
    #[derive(Clone, Copy, Debug)]
    enum Later {
        OtherTagAdded,
        GoneTagAddedBack,
    }
    for later in [Later::OtherTagAdded, Later::GoneTagAddedBack] {
        let (store, book) = book().await;
        let both = cloud_listing(&[("i-1", "web", "203.0.113.7"), ("i-2", "db", "203.0.113.8")]);
        book.import_cloud(&both, crate::cloud::Address::Public)
            .await
            .unwrap();
        let only_web = cloud_listing(&[("i-1", "web", "203.0.113.7")]);
        let (report, list) = book
            .import_cloud(&only_web, crate::cloud::Address::Public)
            .await
            .unwrap();
        let db = by_label(&list, "db").id.clone();
        assert_eq!(report.gone, std::slice::from_ref(&db));
        // A rename that landed: the report comes from what the list shows.
        *store.import_fault.lock().unwrap() = Some(match later {
            Later::OtherTagAdded => ImportFault::LostRenameReply,
            Later::GoneTagAddedBack => ImportFault::DirectoryFlush,
        });
        *store.after_publish.lock().unwrap() = Some(Box::new(move |list| match later {
            Later::OtherTagAdded => add_tag(list, "db", "mine"),
            Later::GoneTagAddedBack => add_tag(list, "db", crate::cloud::GONE_TAG),
        }));

        let (report, list) = book
            .import_cloud_by(
                &both,
                crate::cloud::Address::Public,
                tokio::time::Instant::now() + std::time::Duration::from_secs(3),
            )
            .await
            .unwrap();

        let tags: Vec<&str> = list
            .host(&db)
            .unwrap()
            .tags()
            .iter()
            .map(tauminus_domain::Tag::as_str)
            .collect();
        match later {
            Later::OtherTagAdded => {
                assert_eq!(report.back, std::slice::from_ref(&db));
                assert_eq!(report.skipped, Vec::<(String, String)>::new());
                assert_eq!(tags, ["mine"]);
            }
            Later::GoneTagAddedBack => {
                assert_eq!(report.back, Vec::<HostId>::new());
                assert_eq!(report.skipped, [("db".into(), UNCONFIRMED.into())]);
                assert_eq!(tags, [crate::cloud::GONE_TAG]);
            }
        }
        assert!(report.durability_warning.is_some(), "{later:?}");
        assert_eq!(Some(book.snapshot().await), *store.saved.lock().unwrap());
    }
}

/// A new cloud host's tags are a set the import wrote: a tag another
/// instance added is not the import's, a planned tag it removed is.
#[tokio::test]
async fn a_new_cloud_host_is_witnessed_by_the_tags_the_import_wrote() {
    for removed in [false, true] {
        let (store, book) = book().await;
        let mut listing = cloud_listing(&[("i-1", "web", "203.0.113.7")]);
        listing.instances[0].tags = vec!["frontend".into()];
        *store.import_fault.lock().unwrap() = Some(ImportFault::DirectoryFlush);
        *store.after_publish.lock().unwrap() = Some(Box::new(move |list| {
            let mut host = by_label(list, "web").clone();
            let tags = if removed {
                Vec::new()
            } else {
                let mut tags = host.tags().to_vec();
                tags.push(tauminus_domain::Tag::parse("mine").unwrap());
                tags
            };
            host.set_tags(tags).unwrap();
            list.put_host(host).unwrap();
        }));

        let (report, _) = book
            .import_cloud_by(
                &listing,
                crate::cloud::Address::Public,
                tokio::time::Instant::now() + std::time::Duration::from_secs(3),
            )
            .await
            .unwrap();

        if removed {
            assert_eq!(report.added, Vec::<HostId>::new());
            assert_eq!(report.skipped, [("web".into(), UNCONFIRMED.into())]);
        } else {
            assert_eq!(report.added.len(), 1, "{report:?}");
        }
    }
}

/// `SetEnv` values a config import wrote are members of the host's env: a
/// variable another instance added is not the import's, a value it changed
/// is.
#[tokio::test]
async fn an_imported_host_is_witnessed_by_the_env_vars_it_wrote() {
    for changed in [false, true] {
        let (store, book) = book().await;
        *store.import_fault.lock().unwrap() = Some(ImportFault::DirectoryFlush);
        *store.after_publish.lock().unwrap() = Some(Box::new(move |list| {
            let mut host = by_label(list, "db").clone();
            host.settings.env = if changed {
                vec![EnvVar::parse("APP_MODE", "other").unwrap()]
            } else {
                vec![
                    EnvVar::parse("APP_MODE", "test").unwrap(),
                    EnvVar::parse("MINE", "1").unwrap(),
                ]
            };
            list.put_host(host).unwrap();
        }));
        let entry = ConfigHost {
            set_env: vec![("APP_MODE".into(), "test".into())],
            ..reached("db", "ops", "db.internal", 22)
        };

        let (report, _) = book
            .import_entries_by(
                IMPORT_GROUP,
                vec![entry],
                tokio::time::Instant::now() + std::time::Duration::from_secs(3),
            )
            .await
            .unwrap();

        if changed {
            assert_eq!(report.added, Vec::<HostId>::new());
            assert_eq!(report.skipped, [("db".into(), UNCONFIRMED.into())]);
        } else {
            assert_eq!(report.added.len(), 1, "{report:?}");
            assert_eq!(report.skipped, Vec::<(String, String)>::new());
        }
    }
}

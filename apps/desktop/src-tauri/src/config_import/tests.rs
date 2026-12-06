// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use tauminus_app::ports::{
    BoxFuture, ConfigHost, ConfigListing, HostStore, Resolved, SshConfigSource, StoreError,
};
use tauminus_app::{HostBook, IMPORT_GROUP};
use tauminus_domain::{Host, HostName, Inventory, Label, MAX_HOSTS, UserName};
use tokio::sync::Notify;

use super::*;
use crate::ipc::ErrorCode;

#[derive(Default)]
struct MemoryStore {
    saved: Mutex<Inventory>,
    fail_directory_flush: bool,
    next: AtomicUsize,
    /// The next save waits until this is notified, when set: a stalled disk.
    hold: Mutex<Option<Arc<Notify>>>,
}

impl HostStore for MemoryStore {
    fn load(
        &self,
    ) -> BoxFuture<'_, Result<(Inventory, tauminus_app::ports::StoreVersion), StoreError>> {
        let inventory = self.saved.lock().unwrap().clone();
        Box::pin(async move { Ok((inventory, tauminus_app::ports::StoreVersion(None))) })
    }

    fn save<'a>(
        &'a self,
        inventory: &'a Inventory,
        _read: tauminus_app::ports::StoreVersion,
    ) -> BoxFuture<'a, Result<tauminus_app::ports::StoreVersion, StoreError>> {
        let hold = self.hold.lock().unwrap().take();
        Box::pin(async move {
            if let Some(hold) = hold {
                hold.notified().await;
            }
            *self.saved.lock().unwrap() = inventory.clone();
            if self.fail_directory_flush {
                return Err(tauminus_app::ports::ImportPublicationUncertain::error(
                    std::io::Error::other("directory flush failed"),
                )
                .into());
            }
            Ok(tauminus_app::ports::StoreVersion(None))
        })
    }

    fn new_id(&self) -> String {
        format!("id{}", self.next.fetch_add(1, Ordering::Relaxed))
    }
}

/// A config that names `entries`, and counts its readings. Reading it is
/// all a source does: it has no way to connect.
#[derive(Default)]
struct Config {
    entries: Vec<ConfigHost>,
    reads: AtomicUsize,
    /// Held until notified, when set: a reading that takes a while.
    hold: Option<Arc<Notify>>,
    fails: bool,
    /// How many aliases it names, when it lists only the first ones.
    named: Option<usize>,
    /// The deadline each reading was given.
    deadlines: Mutex<Vec<Instant>>,
}

impl SshConfigSource for Config {
    fn hosts(&self) -> BoxFuture<'_, Result<Vec<ConfigHost>, std::io::Error>> {
        Box::pin(async move {
            self.reads.fetch_add(1, Ordering::Relaxed);
            if let Some(hold) = &self.hold {
                hold.notified().await;
            }
            if self.fails {
                return Err(std::io::Error::other("ssh -G refused the config"));
            }
            Ok(self.entries.clone())
        })
    }

    fn listing(&self, deadline: Instant) -> BoxFuture<'_, Result<ConfigListing, std::io::Error>> {
        self.deadlines.lock().unwrap().push(deadline);
        Box::pin(async move {
            let hosts = self.hosts().await?;
            Ok(ConfigListing {
                total: self.named.unwrap_or(hosts.len()),
                hosts,
            })
        })
    }
}

async fn book() -> HostBook {
    HostBook::open(Arc::new(MemoryStore::default()))
        .await
        .unwrap()
}

async fn save(book: &HostBook, label: &str, address: &str, user: &str) {
    let mut host = Host::new(
        book.new_host_id().unwrap(),
        Label::parse(label).unwrap(),
        HostName::parse(address).unwrap(),
    );
    host.settings.user = Some(UserName::parse(user).unwrap());
    book.edit(|i| i.put_host(host)).await.unwrap();
}

fn alias(alias: &str, user: &str, hostname: &str, port: Option<u16>) -> ConfigHost {
    ConfigHost {
        alias: alias.into(),
        hostname: hostname.into(),
        user: Some(user.into()),
        port,
        ..ConfigHost::default()
    }
}

/// The config of the UI reference, and one alias OpenSSH refused.
fn config() -> Config {
    Config {
        entries: vec![
            ConfigHost {
                identity_files: vec!["~/.ssh/id_ed25519".into()],
                ..alias("dev-box", "vinh", "10.24.0.8", None)
            },
            ConfigHost {
                identity_files: vec!["~/.ssh/nas_rsa".into(), "~/.ssh/id_ed25519".into()],
                ..alias("nas", "admin", "192.168.1.20", Some(2222))
            },
            // Its user and keys are the defaults, which a saved host
            // inherits: shown as resolved all the same.
            ConfigHost {
                user: None,
                resolved: Resolved {
                    user: Some("me".into()),
                    identity_files: vec!["~/.ssh/id_rsa".into(), "~/.ssh/id_ed25519".into()],
                },
                ..alias("db", "ops", "DB.internal", None)
            },
            ConfigHost {
                problem: Some("Bad configuration option: compresion".into()),
                ..alias("broken", "vinh", "broken.test", None)
            },
        ],
        ..Config::default()
    }
}

fn states(preview: &SshConfigPreview) -> Vec<(&str, &SshConfigState)> {
    preview
        .hosts
        .iter()
        .map(|h| (h.alias.as_str(), &h.state))
        .collect()
}

#[tokio::test]
async fn a_preview_shows_each_alias_with_what_an_import_would_do_and_saves_nothing() {
    let book = book().await;
    // Saved before at db's address, under another name and as another
    // user: the address is what counts (spec 4.4-R2).
    save(&book, "database", "db.internal", "deploy").await;
    let source = config();
    let import = ConfigImport::default();

    let shown = preview(&import, &book, &source).await.unwrap();

    assert_eq!(shown.total, 4);
    let dev = &shown.hosts[0];
    assert_eq!(
        (
            dev.alias.as_str(),
            dev.user.as_deref(),
            dev.address.as_str(),
            dev.port
        ),
        ("dev-box", Some("vinh"), "10.24.0.8", 22)
    );
    assert_eq!(dev.identity_file.as_deref(), Some("~/.ssh/id_ed25519"));
    assert_eq!(dev.more_identity_files, 0);
    let nas = &shown.hosts[1];
    assert_eq!(nas.port, 2222);
    assert_eq!(nas.identity_file.as_deref(), Some("~/.ssh/nas_rsa"));
    assert_eq!(nas.more_identity_files, 1);
    let db = &shown.hosts[2];
    assert_eq!(db.user.as_deref(), Some("me"));
    assert_eq!(db.identity_file.as_deref(), Some("~/.ssh/id_rsa"));
    assert_eq!(db.more_identity_files, 1);
    assert_eq!(
        states(&shown),
        [
            ("dev-box", &SshConfigState::New),
            ("nas", &SshConfigState::New),
            (
                "db",
                &SshConfigState::Added {
                    label: "database".into()
                }
            ),
            (
                "broken",
                &SshConfigState::Problem {
                    reason: "Bad configuration option: compresion".into()
                }
            ),
        ]
    );
    assert_eq!(book.snapshot().await.hosts().count(), 1);
}

#[tokio::test]
async fn an_import_saves_the_chosen_aliases_from_the_reading_shown_and_reads_nothing_again() {
    let book = book().await;
    let source = config();
    let import = ConfigImport::default();
    let shown = preview(&import, &book, &source).await.unwrap();

    // Twice the same position counts once.
    let done = import_chosen(&import, &book, shown.token, vec![1, 0, 1])
        .await
        .unwrap();

    assert_eq!(done.result.added, 2);
    assert_eq!(done.result.skipped_count, 0);
    let saved = book.snapshot().await;
    let mut labels: Vec<_> = saved.hosts().map(|h| h.label.as_str()).collect();
    labels.sort_unstable();
    assert_eq!(labels, ["dev-box", "nas"]);
    assert!(saved.groups().any(|g| g.name.as_str() == IMPORT_GROUP));
    // The import took the aliases from the reading the user saw.
    assert_eq!(source.reads.load(Ordering::Relaxed), 1);
    // The same reading, shown again, marks what is saved now.
    assert_eq!(done.preview.token, shown.token);
    assert_eq!(
        states(&done.preview)[..2],
        [
            (
                "dev-box",
                &SshConfigState::Added {
                    label: "dev-box".into()
                }
            ),
            (
                "nas",
                &SshConfigState::Added {
                    label: "nas".into()
                }
            ),
        ]
    );
}

#[tokio::test]
async fn an_alias_saved_since_the_preview_is_skipped_with_its_reason() {
    let book = book().await;
    let source = config();
    let import = ConfigImport::default();
    let shown = preview(&import, &book, &source).await.unwrap();
    assert_eq!(shown.hosts[0].state, SshConfigState::New);
    // Another window saves dev-box's address, as another user, meanwhile.
    save(&book, "dev", "10.24.0.8", "root").await;

    let done = import_chosen(&import, &book, shown.token, vec![0, 1, 3])
        .await
        .unwrap();

    assert_eq!(done.result.added, 1);
    assert_eq!(done.result.skipped_count, 2);
    let skipped: Vec<_> = done
        .result
        .skipped
        .iter()
        .map(|s| (s.alias.as_str(), s.reason.as_str()))
        .collect();
    assert_eq!(
        skipped,
        [
            ("dev-box", "already added as dev"),
            ("broken", "Bad configuration option: compresion"),
        ]
    );
}

#[tokio::test]
async fn a_visible_write_after_a_failed_flush_returns_hosts_skips_and_a_durability_warning() {
    let store = Arc::new(MemoryStore {
        fail_directory_flush: true,
        ..Default::default()
    });
    let book = HostBook::open(store.clone()).await.unwrap();
    let import = ConfigImport::default();
    let shown = preview(&import, &book, &config()).await.unwrap();
    let done = import_chosen(&import, &book, shown.token, vec![0, 3])
        .await
        .unwrap();
    let reply = serde_json::to_value(done).unwrap();
    let warning = reply["durabilityWarning"].as_str().unwrap();
    assert!(warning.contains("may be lost after a crash"), "{warning}");
    assert!(warning.contains("directory flush failed"), "{warning}");
    assert_eq!(reply["result"]["added"], 1);
    assert_eq!(reply["result"]["skipped"][0]["alias"], "broken");
    assert_eq!(reply["result"]["view"]["hosts"][0]["label"], "dev-box");
    assert_eq!(reply["preview"]["hosts"][0]["state"]["kind"], "added");
    assert_eq!(book.snapshot().await, *store.saved.lock().unwrap());
}

#[tokio::test]
async fn every_skipped_alias_is_listed_past_the_fifty_another_import_lists() {
    let book = book().await;
    let source = Config {
        entries: (0..60)
            .map(|n| ConfigHost {
                problem: Some(format!("refused {n}")),
                ..alias(&format!("h{n}"), "vinh", "h.test", None)
            })
            .collect(),
        ..Config::default()
    };
    let import = ConfigImport::default();
    let shown = preview(&import, &book, &source).await.unwrap();

    let done = import_chosen(&import, &book, shown.token, (0..60).collect())
        .await
        .unwrap();

    assert_eq!(done.result.skipped_count, 60);
    let skipped: Vec<_> = done
        .result
        .skipped
        .iter()
        .map(|s| (s.alias.clone(), s.reason.clone()))
        .collect();
    let all: Vec<_> = (0..60)
        .map(|n| (format!("h{n}"), format!("refused {n}")))
        .collect();
    assert_eq!(skipped, all);
}

#[tokio::test(start_paused = true)]
async fn an_import_that_cannot_start_its_save_in_time_fails_and_saves_nothing() {
    let store = Arc::new(MemoryStore::default());
    let book = HostBook::open(Arc::clone(&store) as Arc<dyn HostStore>)
        .await
        .unwrap();
    let source = config();
    let import = ConfigImport::default();
    let shown = preview(&import, &book, &source).await.unwrap();
    // Another window's save holds the list, on a stalled disk.
    let release = Arc::new(Notify::new());
    *store.hold.lock().unwrap() = Some(Arc::clone(&release));
    let started = tokio::time::Instant::now();

    let ((), error) = tokio::join!(save(&book, "other", "other.test", "root"), async {
        // Bounded here too, so an import with no deadline fails this test
        // instead of waiting for the list forever.
        let error = tokio::time::timeout(
            READ_LIMIT + Duration::from_secs(5),
            import_chosen(&import, &book, shown.token, vec![0, 1]),
        )
        .await
        .expect("the import waited for the list past its limit")
        .unwrap_err();
        release.notify_one();
        error
    });

    assert_eq!(started.elapsed(), READ_LIMIT);
    assert_eq!(error.code, ErrorCode::TimedOut);
    assert_eq!(
        error.message,
        "the import took longer than 30 s: nothing was saved"
    );
    let labels = |inventory: &Inventory| -> Vec<String> {
        inventory
            .hosts()
            .map(|h| h.label.as_str().to_owned())
            .collect()
    };
    assert_eq!(labels(&book.snapshot().await), ["other"]);
    assert_eq!(labels(&store.saved.lock().unwrap()), ["other"]);
    // The list shown can be imported again, once the disk answers.
    let done = import_chosen(&import, &book, shown.token, vec![0, 1])
        .await
        .unwrap();
    assert_eq!(done.result.added, 2);
}

#[tokio::test]
async fn a_list_that_is_not_the_one_shown_imports_nothing() {
    let book = book().await;
    let source = config();
    let import = ConfigImport::default();
    let first = preview(&import, &book, &source).await.unwrap();
    let second = preview(&import, &book, &source).await.unwrap();
    assert_ne!(first.token, second.token);

    let stale = import_chosen(&import, &book, first.token, vec![0])
        .await
        .unwrap_err();
    assert_eq!(stale.code, ErrorCode::NotFound);
    let outside = import_chosen(&import, &book, second.token, vec![0, 4])
        .await
        .unwrap_err();
    assert_eq!(outside.code, ErrorCode::InvalidArgument);
    let too_many = (0..=u32::try_from(MAX_HOSTS).unwrap()).collect();
    let refused = import_chosen(&import, &book, second.token, too_many)
        .await
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::InvalidArgument);
    assert_eq!(book.snapshot().await.hosts().count(), 0);
}

#[tokio::test]
async fn only_the_first_ten_thousand_aliases_are_shown_and_can_be_chosen() {
    let book = book().await;
    let source = Config {
        entries: (0..=MAX_HOSTS)
            .map(|n| alias(&format!("h{n}"), "me", &format!("h{n}.test"), None))
            .collect(),
        ..Config::default()
    };
    let import = ConfigImport::default();
    let shown = preview(&import, &book, &source).await.unwrap();
    assert_eq!(shown.hosts.len(), MAX_HOSTS);
    assert_eq!(shown.total, u32::try_from(MAX_HOSTS + 1).unwrap());

    let past = u32::try_from(MAX_HOSTS).unwrap();
    let error = import_chosen(&import, &book, shown.token, vec![past])
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidArgument);
}

#[tokio::test]
async fn aliases_past_the_listed_ones_are_counted_and_the_reading_has_a_deadline() {
    let book = book().await;
    let source = Config {
        named: Some(MAX_HOSTS + 7),
        ..config()
    };
    let import = ConfigImport::default();
    let started = Instant::now();

    let shown = preview(&import, &book, &source).await.unwrap();

    assert_eq!(shown.hosts.len(), 4);
    assert_eq!(shown.total, u32::try_from(MAX_HOSTS + 7).unwrap());
    // The source has the limit, less the time kept for marking.
    let deadlines = source.deadlines.lock().unwrap().clone();
    assert_eq!(deadlines.len(), 1);
    // Measured from before the preview started, so a little more.
    let given = deadlines[0].duration_since(started);
    let budget = READ_LIMIT.checked_sub(MARK_TIME).unwrap();
    assert!(given >= budget, "{given:?}");
    assert!(given <= budget + Duration::from_secs(1), "{given:?}");
}

#[tokio::test(start_paused = true)]
async fn a_reading_that_outlasts_the_limit_fails_and_frees_the_next() {
    let book = book().await;
    // A source that never answers, as a config on a stalled mount.
    let stalled = Config {
        hold: Some(Arc::new(Notify::new())),
        ..config()
    };
    let import = ConfigImport::default();
    let started = tokio::time::Instant::now();

    let error = preview(&import, &book, &stalled).await.unwrap_err();

    assert_eq!(started.elapsed(), READ_LIMIT);
    assert_eq!(error.code, ErrorCode::TimedOut);
    assert_eq!(error.message, "reading ~/.ssh/config took longer than 30 s");
    assert_eq!(preview(&import, &book, &config()).await.unwrap().total, 4);
}

#[tokio::test]
async fn one_reading_runs_at_a_time_and_a_failed_one_frees_the_next() {
    let book = Arc::new(book().await);
    let hold = Arc::new(Notify::new());
    let slow = Arc::new(Config {
        hold: Some(Arc::clone(&hold)),
        ..config()
    });
    let import = Arc::new(ConfigImport::default());
    let first = {
        let (import, book, slow) = (Arc::clone(&import), Arc::clone(&book), Arc::clone(&slow));
        tokio::spawn(async move { preview(&import, &book, &*slow).await })
    };
    while slow.reads.load(Ordering::Relaxed) == 0 {
        tokio::task::yield_now().await;
    }

    let busy = preview(&import, &book, &config()).await.unwrap_err();
    assert_eq!(busy.code, ErrorCode::Busy);
    hold.notify_one();
    assert_eq!(first.await.unwrap().unwrap().total, 4);

    let failing = Config {
        fails: true,
        ..config()
    };
    let failed = preview(&import, &book, &failing).await.unwrap_err();
    assert_eq!(failed.code, ErrorCode::StoreFailed);
    assert!(failed.message.contains("ssh -G refused the config"));
    assert_eq!(preview(&import, &book, &config()).await.unwrap().total, 4);
}

#[test]
fn a_shown_name_holds_no_control_or_reordering_character_and_is_cut_to_its_length() {
    assert_eq!(printable("db\u{1b}[31m\u{202e}x", MAX_NAME), "db[31mx");
    let long = "a".repeat(MAX_NAME + 1);
    let shown = printable(&long, MAX_NAME);
    assert_eq!(shown.chars().count(), MAX_NAME + 1);
    assert!(shown.ends_with("a…"));
    assert_eq!(printable("dev-box", MAX_NAME), "dev-box");
}

#[tokio::test]
async fn an_admitted_import_returns_early_keeps_ownership_and_delivers_its_report() {
    for fail in [false, true] {
        let saving = Arc::new(AtomicBool::new(false));
        let finalizing = Arc::new(Notify::new());
        let wait = Arc::clone(&finalizing);
        let (release, resume) = tokio::sync::oneshot::channel();
        let (send, received) = tokio::sync::oneshot::channel();
        let work = async move {
            wait.notify_one();
            resume.await.unwrap();
            if fail {
                return Err(CommandError::new(ErrorCode::StoreFailed, "rename failed"));
            }
            let book = book().await;
            let import = ConfigImport::default();
            let shown = preview(&import, &book, &config()).await.unwrap();
            save(&book, "other", "10.24.0.8", "vinh").await;
            import_chosen(&import, &book, shown.token, vec![0, 1]).await
        };
        let start = run_import(Arc::clone(&saving), finalizing, work, move |outcome| {
            let _ = send.send(outcome);
        })
        .await;
        assert!(start.unwrap().is_none());
        let duplicate = run_import(
            Arc::clone(&saving),
            Arc::new(Notify::new()),
            async { panic!("duplicate write") },
            |_| {},
        )
        .await;
        assert_eq!(duplicate.unwrap_err().code, ErrorCode::Busy);
        release.send(()).unwrap();
        match received.await.unwrap() {
            ImportSettlement::Failed { error } => {
                assert!(fail);
                assert_eq!(error.message, "rename failed");
            }
            ImportSettlement::Complete { done } => {
                assert!(!fail);
                assert_eq!(done.result.added, 1);
                assert_eq!(done.result.skipped.len(), 1);
            }
        }
        assert!(!saving.load(Ordering::Acquire));
    }
}

/// A directory of its own under the temp dir, removed when dropped.
struct Scratch(std::path::PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "tauminus-config-import-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn a_preview_marks_what_another_window_added_or_removed_since() {
    let dir = Scratch::new("two-windows");
    let file = dir.0.join("hosts.json");
    let first = HostBook::open(Arc::new(tauminus_store::JsonHostStore::new(file.clone())))
        .await
        .unwrap();
    save(&first, "database", "db.internal", "deploy").await;
    // Another window opens the list after that save, removes database and
    // adds a host at nas's address. The first window still holds database.
    let other = HostBook::open(Arc::new(tauminus_store::JsonHostStore::new(file)))
        .await
        .unwrap();
    let database = other
        .snapshot()
        .await
        .hosts()
        .find(|h| h.label.as_str() == "database")
        .unwrap()
        .id
        .clone();
    other
        .edit(|i| i.remove_host(&database).map(|_| ()))
        .await
        .unwrap();
    save(&other, "storage", "192.168.1.20", "admin").await;
    let source = config();
    let import = ConfigImport::default();

    let shown = preview(&import, &first, &source).await.unwrap();

    assert_eq!(
        states(&shown)[1..3],
        [
            (
                "nas",
                &SshConfigState::Added {
                    label: "storage".into()
                }
            ),
            ("db", &SshConfigState::New),
        ]
    );
    // The alias the other window freed can be chosen, and imports.
    let done = import_chosen(&import, &first, shown.token, vec![2])
        .await
        .unwrap();
    assert_eq!(done.result.added, 1);
    assert_eq!(done.result.skipped_count, 0);
}

/// A book whose host `database` is at guard policy revision 3, over a file
/// an older build (format 14, which keeps no revisions) wrote since: taking
/// the file in would need a repair save. The file's bytes are returned.
async fn behind_a_legacy_file(file: &std::path::Path) -> (HostBook, Vec<u8>) {
    let book = HostBook::open(Arc::new(tauminus_store::JsonHostStore::new(
        file.to_owned(),
    )))
    .await
    .unwrap();
    let host = Host::new(
        book.new_host_id().unwrap(),
        Label::parse("database").unwrap(),
        HostName::parse("db.internal").unwrap(),
    );
    let id = host.id.clone();
    book.edit(|i| i.put_host(host)).await.unwrap();
    for pattern in ["drop *", "rm -rf *"] {
        book.edit(|i| {
            let mut host = i.host(&id).unwrap().clone();
            host.settings.guard = tauminus_domain::GuardSettings::new(
                Some(true),
                vec![],
                vec![tauminus_domain::Pattern::parse(pattern).unwrap()],
            )
            .unwrap();
            i.put_host(host)
        })
        .await
        .unwrap();
    }
    assert_eq!(book.policy_revision(&id).await.unwrap().get(), 3);
    let legacy = format!(
        r#"{{"version":14,"hosts":[{{"id":"{}","label":"database","address":"db.internal"}},{{"id":"legacy-storage","label":"storage","address":"192.168.1.20"}}]}}"#,
        id.as_str()
    );
    std::fs::write(file, &legacy).unwrap();
    (book, legacy.into_bytes())
}

/// A preview reads the file and writes nothing (ADR 0032), even when
/// another build's older file would need its policy revisions repaired.
#[tokio::test]
async fn a_preview_of_a_legacy_file_leaves_its_bytes() {
    let dir = Scratch::new("legacy");
    let file = dir.0.join("hosts.json");
    let (book, legacy) = behind_a_legacy_file(&file).await;
    let held = book.snapshot().await;
    let import = ConfigImport::default();

    let shown = preview(&import, &book, &config()).await.unwrap();

    assert_eq!(
        states(&shown)[1],
        (
            "nas",
            &SshConfigState::Added {
                label: "storage".into()
            }
        ),
        "marked against the file"
    );
    assert_eq!(std::fs::read(&file).unwrap(), legacy);
    assert_eq!(book.snapshot().await, held);
}

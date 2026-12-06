// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use rusqlite::{Connection, ErrorCode};
use tauminus_app::state::contract::Fixture;
use tauminus_app::state::{StateError, StateStore, TabRecord, WorkspaceRecord};

use super::files::{self, Cause};
use super::schema;
use super::{SqliteStateStore, StateOpened};

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let mut suffix = [0u8; 8];
        rand::TryRng::try_fill_bytes(&mut rand::rngs::SysRng, &mut suffix).unwrap();
        let suffix = suffix.iter().fold(String::new(), |mut out, b| {
            let _ = std::fmt::Write::write_fmt(&mut out, format_args!("{b:02x}"));
            out
        });
        Self(std::env::temp_dir().join(format!("tauminus-state-{name}-{suffix}")))
    }

    fn db(&self) -> PathBuf {
        self.0.join("state.db")
    }

    fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(&self.0)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const NOW: u64 = 1_796_083_200; // 2026-12-01T00:00:00Z
const STAMP: &str = "20261201T000000Z";

fn make() -> Fixture {
    let dir = Dir::new("contract");
    let opened = SqliteStateStore::open(&dir.0).unwrap();
    (Arc::new(opened.store), Box::new(dir))
}

#[cfg(target_os = "linux")]
#[test]
fn drop_releases_lock_while_duplicate_handle_remains_open() {
    let dir = Dir::new("duplicate-lock");
    let opened = SqliteStateStore::open(&dir.0).unwrap();
    let duplicate = opened.store.lock.try_clone().unwrap();
    assert!(matches!(
        SqliteStateStore::open(&dir.0),
        Err(StateError::InUse)
    ));
    drop(opened);
    let reopened = SqliteStateStore::open(&dir.0).unwrap();
    assert!(duplicate.metadata().is_ok());
    drop(reopened);
    drop(duplicate);
}

mod contract {
    use super::*;

    tauminus_app::state_store_contract_tests!(make);
}

fn workspace(id: &str) -> WorkspaceRecord {
    WorkspaceRecord {
        id: id.into(),
        name: id.into(),
        position: 0,
        active_tab: None,
    }
}

fn tab(id: &str, workspace_id: &str) -> TabRecord {
    TabRecord {
        id: id.into(),
        workspace_id: workspace_id.into(),
        position: 0,
        host_id: Some("h".into()),
        project_id: None,
        kind: Some("terminal".into()),
        folder: None,
        title: id.into(),
        session_id: None,
    }
}

fn open(dir: &Dir) -> StateOpened {
    SqliteStateStore::open_at(&dir.0, NOW).unwrap()
}

fn open_err(dir: &Dir) -> StateError {
    SqliteStateStore::open_at(&dir.0, NOW).unwrap_err()
}

/// A healthy file at the current version, closed, with one workspace.
fn seeded(dir: &Dir) {
    let opened = open(dir);
    futures_block(opened.store.put_workspace(workspace("w1"))).unwrap();
}

fn futures_block<T>(future: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(future)
}

fn set_version(dir: &Dir, version: i64) {
    let conn = Connection::open(dir.db()).unwrap();
    conn.pragma_update(None, "user_version", version).unwrap();
}

/// Writes a quarantine record as the store does, for restart tests.
fn write_record(dir: &Dir, phase: u8, paths: &[String]) {
    let json = serde_json::json!({ "phase": phase, "time": STAMP, "paths": paths });
    fs::write(dir.0.join("state.db.quarantine"), json.to_string()).unwrap();
}

fn preserved(dir: &Dir, suffix: &str) -> String {
    dir.0
        .join(format!("state.db.broken-{STAMP}{suffix}"))
        .display()
        .to_string()
}

fn garbage() -> Vec<u8> {
    vec![b'x'; 4096]
}

#[test]
fn data_survives_a_reopen() {
    let dir = Dir::new("reopen");
    seeded(&dir);
    let opened = open(&dir);
    assert!(opened.notice.is_none());
    let found = futures_block(opened.store.workspaces()).unwrap();
    assert_eq!(found, [workspace("w1")]);
    let conn = Connection::open(dir.db()).unwrap();
    let mode: String = conn
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
    assert_eq!(schema::version(&conn).unwrap(), schema::latest());
}

#[test]
fn panel_sizes_survive_a_restart_under_their_own_class() {
    use tauminus_app::layout::DeviceLayouts;
    use tauminus_app::state::DeviceClass;
    use tauminus_domain::inspector::Inspector;
    use tauminus_domain::sidebar::{Sidebar, SidebarForm};

    let layouts = |opened: StateOpened| {
        DeviceLayouts::new(Arc::new(opened.store), Arc::new(crate::JsonLayouts))
    };
    let rail = Sidebar::new(SidebarForm::Rail, 300.0);
    let dir = Dir::new("layout-restart");
    let before = layouts(open(&dir));
    futures_block(async {
        before
            .save_sidebar(DeviceClass::Desktop, &rail)
            .await
            .unwrap();
        before
            .save_inspector(DeviceClass::Desktop, &Inspector::new(400.0))
            .await
            .unwrap();
    });
    drop(before);

    let after = layouts(open(&dir));
    futures_block(async {
        assert_eq!(
            after.sidebar(DeviceClass::Desktop).await.unwrap(),
            Some(rail)
        );
        assert_eq!(
            after.inspector(DeviceClass::Desktop).await.unwrap(),
            Some(Inspector::new(400.0))
        );
        // Desktop sizes never reach a phone.
        assert_eq!(after.sidebar(DeviceClass::Phone).await.unwrap(), None);
        assert_eq!(after.inspector(DeviceClass::Phone).await.unwrap(), None);
    });
}

#[test]
fn a_newer_version_is_refused_in_place_and_start_empty_quarantines_it() {
    let dir = Dir::new("newer");
    seeded(&dir);
    set_version(&dir, 99);
    let before = fs::read(dir.db()).unwrap();

    let error = open_err(&dir);
    assert_eq!(
        error,
        StateError::NewerVersion {
            found: 99,
            supported: schema::latest()
        }
    );
    assert!(error.to_string().contains("99"), "{error}");
    assert_eq!(
        fs::read(dir.db()).unwrap(),
        before,
        "the main file is untouched"
    );
    assert!(
        dir.names()
            .iter()
            .all(|n| !n.contains("broken") && !n.contains("quarantine")),
        "{:?}",
        dir.names()
    );
    // A second start refuses again; the refusal changes nothing.
    assert!(matches!(open_err(&dir), StateError::NewerVersion { .. }));
    assert_eq!(fs::read(dir.db()).unwrap(), before);

    let opened = SqliteStateStore::start_empty(&dir.0, NOW).unwrap();
    let notice = opened.notice.unwrap();
    assert!(notice.files.contains(&format!("state.db.broken-{STAMP}")));
    assert_eq!(futures_block(opened.store.workspaces()).unwrap().len(), 0);
    let preserved = Connection::open(dir.0.join(format!("state.db.broken-{STAMP}"))).unwrap();
    assert_eq!(schema::version(&preserved).unwrap(), 99);
}

#[test]
fn a_corrupt_file_is_renamed_with_its_sidecars_and_the_notice_is_reported_until_it_is_dismissed() {
    let dir = Dir::new("corrupt");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.db(), garbage()).unwrap();
    fs::write(dir.0.join("state.db-wal"), b"wal bytes").unwrap();
    fs::write(dir.0.join("state.db-shm"), b"shm bytes").unwrap();

    let opened = open(&dir);
    let notice = opened.notice.clone().expect("the quarantine is reported");
    assert_eq!(
        notice.files,
        [
            format!("state.db.broken-{STAMP}"),
            format!("state.db.broken-{STAMP}-wal"),
            format!("state.db.broken-{STAMP}-shm"),
        ]
    );
    assert_eq!(notice.folder, dir.0.display().to_string());
    assert_eq!(
        fs::read(dir.0.join(format!("state.db.broken-{STAMP}"))).unwrap(),
        garbage()
    );
    assert_eq!(
        fs::read(dir.0.join(format!("state.db.broken-{STAMP}-wal"))).unwrap(),
        b"wal bytes"
    );
    // SQLite rebuilds the shm file when it looks at a WAL, so only its
    // move is checked, not its bytes.
    assert!(dir.0.join(format!("state.db.broken-{STAMP}-shm")).exists());
    assert!(
        dir.0.join("state.db.quarantine").exists(),
        "the record stays until the notice is dismissed"
    );
    assert_eq!(futures_block(opened.store.workspaces()).unwrap().len(), 0);
    assert_eq!(
        futures_block(opened.store.pending_notice()).unwrap(),
        Some(notice.clone())
    );
    drop(opened);

    // Every start reports the notice until it is dismissed.
    let again = open(&dir);
    assert_eq!(again.notice.as_ref(), Some(&notice));
    assert_eq!(
        futures_block(again.store.pending_notice()).unwrap(),
        Some(notice)
    );
    futures_block(again.store.dismiss_notice()).unwrap();
    assert!(!dir.0.join("state.db.quarantine").exists());
    drop(again);
    let last = open(&dir);
    assert!(last.notice.is_none());
    assert_eq!(futures_block(last.store.pending_notice()).unwrap(), None);
}

#[test]
fn a_second_quarantine_in_the_same_second_gets_its_own_name() {
    let dir = Dir::new("twice");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.db(), garbage()).unwrap();
    drop(open(&dir));
    fs::remove_file(dir.db()).unwrap();
    let _ = fs::remove_file(dir.0.join("state.db-wal"));
    let _ = fs::remove_file(dir.0.join("state.db-shm"));
    fs::write(dir.db(), garbage()).unwrap();
    let opened = open(&dir);
    let notice = opened.notice.unwrap();
    // The first notice was never dismissed, so both quarantines are listed.
    assert_eq!(
        notice.files,
        [
            format!("state.db.broken-{STAMP}"),
            "state.db.broken-20261201T000001Z".to_string()
        ]
    );
    assert!(dir.0.join(format!("state.db.broken-{STAMP}")).exists());
}

#[test]
fn a_file_that_fails_the_integrity_check_is_quarantined() {
    let dir = Dir::new("integrity");
    {
        let opened = open(&dir);
        futures_block(async {
            opened.store.put_workspace(workspace("w1")).await.unwrap();
            for i in 0..300 {
                let mut t = tab(&format!("t{i}"), "w1");
                t.title = "x".repeat(500);
                opened.store.put_tab(t).await.unwrap();
            }
        });
    }
    let mut bytes = fs::read(dir.db()).unwrap();
    assert!(bytes.len() > 4096 * 8, "{}", bytes.len());
    for byte in &mut bytes[4096 * 3..4096 * 6] {
        *byte = 0xff;
    }
    fs::write(dir.db(), bytes).unwrap();
    let _ = fs::remove_file(dir.0.join("state.db-wal"));
    let _ = fs::remove_file(dir.0.join("state.db-shm"));

    let opened = open(&dir);
    assert!(
        opened.notice.is_some(),
        "damaged pages are confirmed corruption"
    );
    assert_eq!(futures_block(opened.store.all_tabs()).unwrap().len(), 0);
    assert!(dir.0.join(format!("state.db.broken-{STAMP}")).exists());
}

#[test]
fn an_interrupted_quarantine_resumes_and_creates_no_fresh_file_before_it_ends() {
    let dir = Dir::new("resume");
    fs::create_dir_all(&dir.0).unwrap();
    // The record, the main file already moved, the WAL still in place.
    write_record(&dir, 1, &[]);
    fs::write(dir.0.join(format!("state.db.broken-{STAMP}")), garbage()).unwrap();
    fs::write(dir.0.join("state.db-wal"), b"wal bytes").unwrap();

    // The WAL's target is taken: the resume cannot finish, so the store
    // stays closed and no state.db appears beside the half-moved files.
    fs::write(dir.0.join(format!("state.db.broken-{STAMP}-wal")), b"other").unwrap();
    assert!(matches!(open_err(&dir), StateError::Quarantine(_)));
    assert!(
        !dir.db().exists(),
        "no fresh database while the record exists"
    );
    assert!(dir.0.join("state.db.quarantine").exists());
    assert_eq!(fs::read(dir.0.join("state.db-wal")).unwrap(), b"wal bytes");

    // With the target free, the resume finishes the remaining rename.
    fs::remove_file(dir.0.join(format!("state.db.broken-{STAMP}-wal"))).unwrap();
    let opened = open(&dir);
    let notice = opened.notice.expect("the resumed quarantine is reported");
    assert_eq!(
        notice.files,
        [
            format!("state.db.broken-{STAMP}"),
            format!("state.db.broken-{STAMP}-wal")
        ]
    );
    assert_eq!(
        fs::read(dir.0.join(format!("state.db.broken-{STAMP}-wal"))).unwrap(),
        b"wal bytes"
    );
    assert!(dir.db().exists());
    assert_eq!(
        futures_block(opened.store.pending_notice())
            .unwrap()
            .unwrap()
            .files,
        notice.files
    );
}

#[test]
fn a_record_with_nothing_left_to_move_still_ends_in_a_fresh_file() {
    let dir = Dir::new("resume-done");
    fs::create_dir_all(&dir.0).unwrap();
    write_record(&dir, 1, &[]);
    fs::write(dir.0.join(format!("state.db.broken-{STAMP}")), garbage()).unwrap();
    let opened = open(&dir);
    assert!(opened.notice.is_some());
    assert!(dir.db().exists());
}

#[test]
fn a_record_that_holds_no_time_keeps_the_store_closed() {
    let dir = Dir::new("bad-record");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.0.join("state.db.quarantine"), "../../etc/passwd").unwrap();
    assert!(matches!(open_err(&dir), StateError::Quarantine(_)));
    assert!(!dir.db().exists());
}

#[test]
fn a_wal_without_its_main_file_is_set_aside_with_a_notice() {
    let dir = Dir::new("orphan-wal");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.0.join("state.db-wal"), b"committed?").unwrap();
    let opened = open(&dir);
    let notice = opened.notice.unwrap();
    assert_eq!(notice.files, [format!("state.db.broken-{STAMP}-wal")]);
}

#[test]
fn a_migration_failure_on_a_healthy_file_is_not_corruption_and_shows_no_sql() {
    // The judgement itself: a failure that is not corruption, on a file that
    // passes integrity_check, is a Migration error and not a quarantine.
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE t (x)").unwrap();
    let blocked = conn
        .execute_batch("CREATE TABLE t (x); -- CREATE TABLE secret_ddl")
        .unwrap_err();
    match super::judge_migration(&conn, &blocked) {
        super::Failure::Error(StateError::Migration(text)) => {
            assert!(!text.contains("secret_ddl"), "{text}");
            assert!(!text.contains("CREATE TABLE"), "{text}");
        }
        super::Failure::Error(other) => panic!("{other:?}"),
        super::Failure::Corrupt(why) => panic!("quarantined a healthy file: {why}"),
    }
}

#[test]
fn a_version_zero_file_that_already_holds_tables_is_foreign_and_quarantined() {
    let dir = Dir::new("foreign-v0");
    fs::create_dir_all(&dir.0).unwrap();
    {
        let conn = Connection::open(dir.db()).unwrap();
        conn.execute_batch(
            "CREATE TABLE workspaces (x TEXT); INSERT INTO workspaces VALUES ('theirs');",
        )
        .unwrap();
    }
    let opened = open(&dir);
    assert!(opened.notice.is_some());
    assert_eq!(futures_block(opened.store.workspaces()).unwrap().len(), 0);
    let kept = Connection::open(dir.0.join(format!("state.db.broken-{STAMP}"))).unwrap();
    let value: String = kept
        .query_row("SELECT x FROM workspaces", [], |r| r.get(0))
        .unwrap();
    assert_eq!(value, "theirs", "nothing of theirs is lost");
}

#[cfg(unix)]
#[test]
fn a_read_only_file_is_a_retryable_error_and_stays_in_place() {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = Dir::new("read-only");
    fs::create_dir_all(&dir.0).unwrap();
    // An empty file is a healthy version 0 database that must be migrated,
    // and the migration cannot write to it.
    fs::write(dir.db(), b"").unwrap();
    fs::set_permissions(dir.db(), fs::Permissions::from_mode(0o444)).unwrap();
    if fs::OpenOptions::new().write(true).open(dir.db()).is_ok() {
        return; // running as root: permissions do not apply
    }
    let error = open_err(&dir);
    assert!(
        matches!(error, StateError::Migration(_) | StateError::Unavailable(_)),
        "{error:?}"
    );
    assert!(dir.db().exists());
    assert!(
        dir.names().iter().all(|n| !n.contains("broken")),
        "{:?}",
        dir.names()
    );
    assert_eq!(fs::metadata(dir.db()).unwrap().len(), 0);
    // Once the cause is gone the next start succeeds.
    fs::set_permissions(dir.db(), fs::Permissions::from_mode(0o600)).unwrap();
    assert!(open(&dir).notice.is_none());
}

#[test]
fn only_corruption_codes_lead_to_quarantine() {
    for code in [ErrorCode::NotADatabase, ErrorCode::DatabaseCorrupt] {
        assert_eq!(files::classify(code), Cause::Corrupt, "{code:?}");
    }
    for code in [
        ErrorCode::DatabaseBusy,
        ErrorCode::DatabaseLocked,
        ErrorCode::DiskFull,
        ErrorCode::ReadOnly,
        ErrorCode::CannotOpen,
        ErrorCode::PermissionDenied,
        ErrorCode::SystemIoFailure,
        ErrorCode::OutOfMemory,
    ] {
        assert_eq!(files::classify(code), Cause::Retryable, "{code:?}");
    }
    for code in [
        ErrorCode::ConstraintViolation,
        ErrorCode::Unknown,
        ErrorCode::TooBig,
    ] {
        assert_eq!(files::classify(code), Cause::Other, "{code:?}");
    }
}

#[test]
fn a_migration_is_one_transaction_and_only_moves_forward() {
    let mut conn = Connection::open_in_memory().unwrap();
    let tables = |conn: &Connection| -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table'",
            [],
            |r| r.get(0),
        )
        .unwrap()
    };
    schema::migrate(&mut conn, &["CREATE TABLE a (x)"]).unwrap();
    assert_eq!((schema::version(&conn).unwrap(), tables(&conn)), (1, 1));

    // The second step succeeds and the third fails: neither is kept.
    let failing = [
        "CREATE TABLE a (x)",
        "CREATE TABLE b (x)",
        "CREATE TABLE b (x)",
    ];
    assert!(schema::migrate(&mut conn, &failing).is_err());
    assert_eq!((schema::version(&conn).unwrap(), tables(&conn)), (1, 1));

    // Steps that already ran are not run again.
    schema::migrate(&mut conn, &["CREATE TABLE a (x)", "CREATE TABLE b (x)"]).unwrap();
    assert_eq!((schema::version(&conn).unwrap(), tables(&conn)), (2, 2));

    // A version above the steps runs nothing and lowers nothing.
    schema::migrate(&mut conn, &["CREATE TABLE a (x)"]).unwrap();
    assert_eq!(schema::version(&conn).unwrap(), 2);
}

#[test]
fn the_stamp_is_utc_time() {
    assert_eq!(files::format_stamp(0), "19700101T000000Z");
    assert_eq!(files::format_stamp(NOW), STAMP);
    assert_eq!(
        files::format_stamp(951_782_400 + 86_399),
        "20000229T235959Z"
    );
    assert_eq!(files::format_stamp(4_102_444_800), "21000101T000000Z");
}

/// The bound is 50 ms in a release build. A debug build runs SQLite's
/// bundled C at -O0 and Rust unoptimised, so it gets 2 s: the check there
/// guards against an accidental O(n^2), not against the budget.
#[test]
fn ten_thousand_tab_rows_load_within_the_budget() {
    let dir = Dir::new("ten-thousand");
    drop(open(&dir));
    {
        let mut conn = Connection::open(dir.db()).unwrap();
        let tx = conn.transaction().unwrap();
        tx.execute(
            "INSERT INTO workspaces (id, name, position) VALUES ('w1', 'w1', 0)",
            [],
        )
        .unwrap();
        {
            let mut insert = tx
                .prepare(
                    "INSERT INTO tabs (id, workspace_id, position, host_id, project_id, folder, title, session_id)
                     VALUES (?1, 'w1', ?2, 'host-1', 'project-1', '/srv/app/some/folder', ?3, NULL)",
                )
                .unwrap();
            for i in 0..10_000_i64 {
                insert
                    .execute(rusqlite::params![
                        format!("tab-{i:05}"),
                        i,
                        format!("Tab {i}")
                    ])
                    .unwrap();
            }
        }
        tx.commit().unwrap();
    }
    // The decoder the port uses, with a limit above the 2 000-tab bound: the
    // public calls refuse a file this large (checked below).
    let conn = super::connect(&dir.db()).ok().unwrap();
    let started = Instant::now();
    let tabs = super::load_tabs(&conn, None, 20_000).unwrap();
    let took = started.elapsed();
    drop(conn);
    assert_eq!(tabs.len(), 10_000);
    assert_eq!(tabs[0].id, "tab-00000");
    assert_eq!(tabs[9_999].id, "tab-09999");
    let budget = if cfg!(debug_assertions) {
        std::time::Duration::from_secs(2)
    } else {
        std::time::Duration::from_millis(50)
    };
    assert!(took < budget, "{took:?} against {budget:?}");
    let opened = open(&dir);
    assert!(matches!(
        futures_block(opened.store.all_tabs()),
        Err(StateError::Limit { max: 2_000, .. })
    ));
}

#[test]
fn the_layout_class_check_rejects_an_unknown_class_in_the_file() {
    let dir = Dir::new("class");
    drop(open(&dir));
    let conn = Connection::open(dir.db()).unwrap();
    let refused = conn.execute("INSERT INTO device_layouts VALUES ('tablet', '{}')", []);
    assert!(refused.is_err());
}

#[test]
fn a_restart_right_after_the_final_rename_creates_the_fresh_database() {
    let dir = Dir::new("after-rename");
    fs::create_dir_all(&dir.0).unwrap();
    // Phase 1 record, every file already moved, no state.db yet.
    write_record(&dir, 1, &[]);
    fs::write(dir.0.join(format!("state.db.broken-{STAMP}")), garbage()).unwrap();
    fs::write(dir.0.join(format!("state.db.broken-{STAMP}-wal")), b"wal").unwrap();
    assert!(!dir.db().exists());

    let opened = open(&dir);
    let notice = opened.notice.clone().expect("the notice is pending");
    assert_eq!(
        notice.files,
        [
            format!("state.db.broken-{STAMP}"),
            format!("state.db.broken-{STAMP}-wal")
        ]
    );
    assert_eq!(futures_block(opened.store.workspaces()).unwrap().len(), 0);
    assert_eq!(
        fs::read(dir.0.join(format!("state.db.broken-{STAMP}"))).unwrap(),
        garbage()
    );
    // Read the record as JSON: a Windows path has backslashes, which the
    // record stores escaped.
    let record = fs::read_to_string(dir.0.join("state.db.quarantine")).unwrap();
    let value: serde_json::Value = serde_json::from_str(&record).unwrap();
    assert_eq!(value["phase"], 3, "{record}");
    let paths = value["paths"].as_array().expect("the record lists paths");
    assert!(paths.contains(&preserved(&dir, "-wal").into()), "{record}");
}

#[test]
fn a_restart_after_the_fresh_database_is_created_keeps_it_and_shows_the_notice() {
    let dir = Dir::new("after-create");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.db(), garbage()).unwrap();
    {
        let opened = open(&dir);
        futures_block(opened.store.put_workspace(workspace("fresh"))).unwrap();
    }
    // The process died after the fresh database was placed and before the
    // record moved to phase 3.
    write_record(&dir, 2, &[preserved(&dir, "")]);
    let opened = open(&dir);
    assert_eq!(
        opened.notice.expect("the notice is pending").files,
        [format!("state.db.broken-{STAMP}")]
    );
    assert_eq!(
        futures_block(opened.store.workspaces()).unwrap(),
        [workspace("fresh")],
        "the committed fresh database is kept"
    );
    assert!(
        fs::read_to_string(dir.0.join("state.db.quarantine"))
            .unwrap()
            .contains("\"phase\":3")
    );
}

#[test]
fn a_restart_in_phase_two_never_reuses_a_half_built_database() {
    let dir = Dir::new("half-built");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.0.join(format!("state.db.broken-{STAMP}")), garbage()).unwrap();
    write_record(&dir, 2, &[preserved(&dir, "")]);
    // Leftovers of a crashed creation, under the temporary name only.
    fs::write(dir.0.join("state.db.creating"), garbage()).unwrap();
    fs::write(dir.0.join("state.db.creating-wal"), b"half").unwrap();

    let opened = open(&dir);
    assert!(opened.notice.is_some());
    assert_eq!(futures_block(opened.store.workspaces()).unwrap().len(), 0);
    assert!(!dir.0.join("state.db.creating").exists());
    assert!(!dir.0.join("state.db.creating-wal").exists());
}

#[test]
fn a_restart_before_the_notice_is_dismissed_returns_it_with_the_files_untouched() {
    let dir = Dir::new("before-dismiss");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.db(), garbage()).unwrap();
    fs::write(dir.0.join("state.db-wal"), b"wal bytes").unwrap();
    let first = open(&dir).notice.unwrap();
    {
        let opened = open(&dir);
        futures_block(opened.store.put_workspace(workspace("after"))).unwrap();
    }
    for _ in 0..2 {
        let opened = open(&dir);
        assert_eq!(opened.notice.as_ref(), Some(&first));
        assert_eq!(
            futures_block(opened.store.workspaces()).unwrap(),
            [workspace("after")]
        );
        assert_eq!(
            fs::read(dir.0.join(format!("state.db.broken-{STAMP}"))).unwrap(),
            garbage()
        );
        assert_eq!(
            fs::read(dir.0.join(format!("state.db.broken-{STAMP}-wal"))).unwrap(),
            b"wal bytes"
        );
    }
    let opened = open(&dir);
    futures_block(opened.store.dismiss_notice()).unwrap();
    drop(opened);
    assert!(open(&dir).notice.is_none());
    assert!(
        dir.names().iter().any(|n| n.contains("broken")),
        "dismissing deletes nothing"
    );
}

/// Bytes and modification time of `state.db` and its sidecars, and the
/// folder's file set.
type Snapshot = (Vec<String>, Vec<(String, Vec<u8>, std::time::SystemTime)>);

fn snapshot(dir: &Dir) -> Snapshot {
    let files = ["state.db", "state.db-wal", "state.db-shm"]
        .iter()
        .filter_map(|name| {
            let path = dir.0.join(name);
            let bytes = fs::read(&path).ok()?;
            let modified = fs::metadata(&path).ok()?.modified().ok()?;
            Some(((*name).to_string(), bytes, modified))
        })
        .collect();
    // The lock file is the store's own and is created by every open.
    let names = dir
        .names()
        .into_iter()
        .filter(|n| n != "state.db.lock")
        .collect();
    (names, files)
}

/// A crash image: a database whose version 99 lives only in an uncheckpointed
/// WAL. `copy` names the files to carry into `dir`.
fn crash_image(dir: &Dir, copy: &[&str]) {
    let source = Dir::new("crash-source");
    fs::create_dir_all(&source.0).unwrap();
    let conn = Connection::open(source.db()).unwrap();
    conn.pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get::<_, String>(0))
        .unwrap();
    conn.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
    conn.execute_batch("CREATE TABLE t (x); INSERT INTO t VALUES (1);")
        .unwrap();
    conn.pragma_update(None, "user_version", 99).unwrap();
    fs::create_dir_all(&dir.0).unwrap();
    for name in copy {
        fs::copy(source.0.join(name), dir.0.join(name)).unwrap();
    }
    drop(conn);
}

fn refuse_and_compare(dir: &Dir) {
    let before = snapshot(dir);
    for _ in 0..2 {
        assert_eq!(
            open_err(dir),
            StateError::NewerVersion {
                found: 99,
                supported: schema::latest()
            }
        );
    }
    assert_eq!(
        snapshot(dir),
        before,
        "a refused file keeps its bytes, times and file set"
    );
}

#[test]
fn a_refused_newer_version_leaves_a_crash_image_untouched() {
    let dir = Dir::new("refuse-wal-shm");
    crash_image(&dir, &["state.db", "state.db-wal", "state.db-shm"]);
    assert!(dir.0.join("state.db-wal").exists());
    refuse_and_compare(&dir);
}

#[test]
fn a_refused_newer_version_in_a_wal_without_a_shm_creates_no_shm() {
    let dir = Dir::new("refuse-wal-only");
    crash_image(&dir, &["state.db", "state.db-wal"]);
    assert!(!dir.0.join("state.db-shm").exists());
    refuse_and_compare(&dir);
    assert!(!dir.0.join("state.db-shm").exists());
}

#[test]
fn a_refused_newer_version_in_a_checkpointed_file_creates_no_sidecar() {
    let dir = Dir::new("refuse-main-only");
    seeded(&dir);
    set_version(&dir, 99);
    assert_eq!(snapshot(&dir).0, ["state.db"]);
    refuse_and_compare(&dir);
    assert_eq!(snapshot(&dir).0, ["state.db"], "no sidecar appears");
}

#[test]
fn the_diagnosis_copy_is_private_and_removed() {
    let scratch = files::Scratch::new().unwrap();
    let path = scratch.0.clone();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }
    fs::write(path.join("state.db"), b"x").unwrap();
    drop(scratch);
    assert!(!path.exists());
}

fn aside(dir: &Dir, stamp: &str) -> PathBuf {
    dir.0.join(format!("state.db.quarantine.broken-{stamp}"))
}

#[test]
fn an_unusable_record_names_its_path_and_start_empty_moves_it_aside() {
    for (name, content) in [
        ("garbage", "{{ not json".to_string()),
        ("empty", String::new()),
        (
            "phase",
            r#"{"phase":9,"time":"20261201T000000Z","paths":[]}"#.into(),
        ),
        ("time", r#"{"phase":1,"time":"../../x","paths":[]}"#.into()),
    ] {
        let dir = Dir::new(&format!("bad-record-{name}"));
        seeded(&dir);
        fs::write(dir.0.join("state.db.quarantine"), &content).unwrap();
        let error = open_err(&dir);
        let StateError::Quarantine(text) = &error else {
            panic!("{name}: {error:?}")
        };
        assert!(
            text.contains("state.db.quarantine") && !text.contains(&dir.0.display().to_string()),
            "the file name, not the path: {name}: {text}"
        );

        let opened = SqliteStateStore::start_empty(&dir.0, NOW).unwrap();
        let notice = opened.notice.clone().expect("the notice is pending");
        assert!(
            notice
                .files
                .contains(&format!("state.db.quarantine.broken-{STAMP}")),
            "{name}: {notice:?}"
        );
        assert!(
            notice.files.contains(&format!("state.db.broken-{STAMP}")),
            "the old database is preserved too: {notice:?}"
        );
        assert_eq!(fs::read_to_string(aside(&dir, STAMP)).unwrap(), content);
        assert_eq!(futures_block(opened.store.workspaces()).unwrap().len(), 0);
        drop(opened);
        assert!(
            open(&dir).notice.is_some(),
            "the notice stays until dismissed"
        );
    }
}

#[test]
fn a_garbage_record_with_no_database_still_ends_in_a_notice() {
    let dir = Dir::new("bad-record-no-db");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.0.join("state.db.quarantine"), "garbage").unwrap();
    let opened = SqliteStateStore::start_empty(&dir.0, NOW).unwrap();
    assert_eq!(
        opened.notice.unwrap().files,
        [format!("state.db.quarantine.broken-{STAMP}")]
    );
}

#[test]
fn a_phase_one_conflict_names_both_files_and_start_empty_clears_it() {
    let dir = Dir::new("both-exist");
    fs::create_dir_all(&dir.0).unwrap();
    write_record(&dir, 1, &[]);
    fs::write(dir.db(), garbage()).unwrap();
    fs::write(dir.0.join(format!("state.db.broken-{STAMP}")), b"older").unwrap();
    let error = open_err(&dir);
    let StateError::Quarantine(text) = &error else {
        panic!("{error:?}")
    };
    assert!(text.contains("state.db and state.db.broken-"), "{text}");
    assert!(!text.contains(&dir.0.display().to_string()), "{text}");
    assert!(!dir.0.join("state.db.creating").exists());

    let opened = SqliteStateStore::start_empty(&dir.0, NOW).unwrap();
    let notice = opened.notice.unwrap();
    assert!(
        notice
            .files
            .contains(&"state.db.broken-20261201T000001Z".to_string())
    );
    assert!(
        notice
            .files
            .contains(&format!("state.db.quarantine.broken-{STAMP}"))
    );
    assert_eq!(
        fs::read(dir.0.join(format!("state.db.broken-{STAMP}"))).unwrap(),
        b"older"
    );
    assert_eq!(
        fs::read(dir.0.join("state.db.broken-20261201T000001Z")).unwrap(),
        garbage()
    );
}

#[test]
fn a_phase_two_record_over_a_corrupt_database_names_it_and_start_empty_clears_it() {
    let dir = Dir::new("phase-two-corrupt");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.0.join(format!("state.db.broken-{STAMP}")), b"older").unwrap();
    write_record(&dir, 2, &[preserved(&dir, "")]);
    fs::write(dir.db(), garbage()).unwrap();
    let error = open_err(&dir);
    let StateError::Quarantine(text) = &error else {
        panic!("{error:?}")
    };
    assert!(text.contains("state.db"), "{text}");
    assert!(!text.contains(&dir.0.display().to_string()), "{text}");

    let opened = SqliteStateStore::start_empty(&dir.0, NOW).unwrap();
    assert!(opened.notice.unwrap().files.len() >= 3);
    assert_eq!(futures_block(opened.store.workspaces()).unwrap().len(), 0);
}

#[test]
fn the_notice_lists_only_names_that_exist_in_the_folder() {
    let dir = Dir::new("notice-filter");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.0.join(format!("state.db.broken-{STAMP}")), garbage()).unwrap();
    write_record(
        &dir,
        3,
        &[
            preserved(&dir, ""),
            preserved(&dir, "-wal"),
            "/etc/passwd".into(),
            "../../elsewhere/secret".into(),
        ],
    );
    drop(open(&dir));
    let opened = open(&dir);
    assert_eq!(
        opened.notice.unwrap().files,
        [format!("state.db.broken-{STAMP}")]
    );
}

#[test]
fn a_stray_creation_file_is_removed_when_no_record_exists() {
    let dir = Dir::new("stray");
    seeded(&dir);
    for suffix in ["", "-wal", "-shm"] {
        fs::write(dir.0.join(format!("state.db.creating{suffix}")), b"half").unwrap();
    }
    let opened = open(&dir);
    assert!(opened.notice.is_none());
    assert!(
        dir.names().iter().all(|n| !n.contains("creating")),
        "{:?}",
        dir.names()
    );
    assert_eq!(futures_block(opened.store.workspaces()).unwrap().len(), 1);
}

// Security and bounds.

#[cfg(unix)]
fn mode(path: &std::path::Path) -> u32 {
    use std::os::unix::fs::PermissionsExt as _;
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[cfg(unix)]
#[test]
fn the_folder_is_private_and_every_file_the_store_creates_is_0600() {
    let dir = Dir::new("modes");
    let nested = Dir(dir.0.join("a").join("b"));
    let opened = SqliteStateStore::open_at(&nested.0, NOW).unwrap();
    futures_block(opened.store.put_workspace(workspace("w1"))).unwrap();
    assert_eq!(mode(&nested.0), 0o700);
    for name in ["state.db", "state.db-wal", "state.db.lock"] {
        assert_eq!(mode(&nested.0.join(name)), 0o600, "{name}");
    }
    drop(opened);

    let damaged = Dir::new("modes-quarantine");
    fs::create_dir_all(&damaged.0).unwrap();
    fs::write(damaged.db(), garbage()).unwrap();
    let opened = open(&damaged);
    assert!(opened.notice.is_some());
    for name in ["state.db", "state.db.quarantine", "state.db.lock"] {
        assert_eq!(mode(&damaged.0.join(name)), 0o600, "{name}");
    }
}

#[cfg(unix)]
#[test]
fn a_planted_link_at_a_temporary_name_never_receives_a_write() {
    use std::os::unix::fs::symlink;

    let dir = Dir::new("link-tmp");
    fs::create_dir_all(&dir.0).unwrap();
    let victim = dir.0.join("victim");
    fs::write(&victim, b"precious").unwrap();
    symlink(&victim, dir.0.join("state.db.quarantine.tmp")).unwrap();
    fs::write(dir.db(), garbage()).unwrap();
    let opened = open(&dir);
    assert!(opened.notice.is_some(), "the quarantine still ends");
    assert_eq!(fs::read(&victim).unwrap(), b"precious");
    drop(opened);

    let dir = Dir::new("link-creating");
    fs::create_dir_all(&dir.0).unwrap();
    let victim = dir.0.join("victim");
    fs::write(&victim, b"precious").unwrap();
    fs::write(dir.0.join(format!("state.db.broken-{STAMP}")), garbage()).unwrap();
    write_record(&dir, 2, &[preserved(&dir, "")]);
    symlink(&victim, dir.0.join("state.db.creating")).unwrap();
    let opened = open(&dir);
    assert!(opened.notice.is_some());
    assert_eq!(fs::read(&victim).unwrap(), b"precious");
}

#[cfg(unix)]
#[test]
fn a_link_at_a_store_name_is_refused() {
    use std::os::unix::fs::symlink;

    for name in [
        "state.db",
        "state.db.lock",
        "state.db.quarantine",
        "state.db-wal",
    ] {
        let dir = Dir::new("link-refused");
        fs::create_dir_all(&dir.0).unwrap();
        let victim = dir.0.join("victim");
        fs::write(&victim, b"precious").unwrap();
        symlink(&victim, dir.0.join(name)).unwrap();
        let error = open_err(&dir);
        assert!(
            matches!(error, StateError::Unavailable(_)),
            "{name}: {error:?}"
        );
        assert!(error.to_string().contains(name), "{error}");
        assert_eq!(fs::read(&victim).unwrap(), b"precious", "{name}");
    }
}

#[test]
fn a_second_open_of_one_folder_is_refused_as_in_use() {
    let dir = Dir::new("lock");
    let first = open(&dir);
    assert_eq!(open_err(&dir), StateError::InUse);
    assert_eq!(
        SqliteStateStore::start_empty(&dir.0, NOW).unwrap_err(),
        StateError::InUse
    );
    let from_thread = {
        let path = dir.0.clone();
        std::thread::spawn(move || SqliteStateStore::open_at(&path, NOW).map(|_| ()))
            .join()
            .unwrap()
    };
    assert_eq!(from_thread, Err(StateError::InUse));
    drop(first);
    assert!(
        SqliteStateStore::open_at(&dir.0, NOW).is_ok(),
        "the lock is released"
    );
}

#[cfg(unix)]
#[test]
fn a_move_that_stopped_between_the_link_and_the_removal_finishes() {
    let dir = Dir::new("half-move");
    fs::create_dir_all(&dir.0).unwrap();
    write_record(&dir, 1, &[]);
    fs::write(dir.db(), garbage()).unwrap();
    fs::hard_link(dir.db(), dir.0.join(format!("state.db.broken-{STAMP}"))).unwrap();
    let opened = open(&dir);
    assert_eq!(
        opened.notice.unwrap().files,
        [format!("state.db.broken-{STAMP}")]
    );
    assert_eq!(
        fs::read(dir.0.join(format!("state.db.broken-{STAMP}"))).unwrap(),
        garbage()
    );
}

#[test]
fn a_move_never_replaces_a_file() {
    let dir = Dir::new("no-replace");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.0.join("a"), b"a").unwrap();
    fs::write(dir.0.join("b"), b"b").unwrap();
    let error = files::move_no_replace(&dir.0.join("a"), &dir.0.join("b")).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read(dir.0.join("b")).unwrap(), b"b");
    files::move_no_replace(&dir.0.join("a"), &dir.0.join("c")).unwrap();
    assert!(!dir.0.join("a").exists());
    assert_eq!(fs::read(dir.0.join("c")).unwrap(), b"a");
}

fn hostile(dir: &Dir, sql: &str) {
    seeded(dir);
    let conn = Connection::open(dir.db()).unwrap();
    conn.execute_batch(sql).unwrap();
}

#[test]
fn a_file_with_a_view_a_trigger_or_an_extra_object_is_quarantined() {
    for (name, sql) in [
        ("view", "CREATE VIEW v AS SELECT 1"),
        (
            "trigger",
            "CREATE TRIGGER t AFTER INSERT ON device_settings BEGIN DELETE FROM sessions; END",
        ),
        ("table", "CREATE TABLE extra (x)"),
        (
            "index",
            "CREATE INDEX extra_index ON device_settings (value)",
        ),
    ] {
        let dir = Dir::new(&format!("hostile-{name}"));
        hostile(&dir, sql);
        let opened = open(&dir);
        assert!(opened.notice.is_some(), "{name}");
        assert_eq!(
            futures_block(opened.store.workspaces()).unwrap().len(),
            0,
            "{name}"
        );
        let kept = Connection::open(dir.0.join(format!("state.db.broken-{STAMP}"))).unwrap();
        let objects = schema::objects(&kept).unwrap();
        assert!(
            objects.iter().any(|(_, n, _)| n == "workspaces"),
            "{name}: kept whole"
        );
    }
}

#[test]
fn the_connection_is_hardened() {
    let dir = Dir::new("harden");
    drop(open(&dir));
    let conn = super::connect(&dir.db()).ok().unwrap();
    let flag = |pragma: &str| -> i64 { conn.query_row(pragma, [], |r| r.get(0)).unwrap() };
    assert_eq!(flag("PRAGMA trusted_schema"), 0);
    assert_eq!(flag("PRAGMA cell_size_check"), 1);
    assert_eq!(flag("PRAGMA foreign_keys"), 1);
    let pages = flag("PRAGMA max_page_count");
    let page_size = flag("PRAGMA page_size");
    assert_eq!(pages * page_size, schema::MAX_DB_BYTES);
    assert!(
        conn.db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_DEFENSIVE)
            .unwrap()
    );
}

#[test]
fn a_runaway_statement_is_interrupted_and_the_writer_keeps_working() {
    let dir = Dir::new("runaway");
    let opened = open(&dir);
    opened
        .store
        .set_job_budget(std::time::Duration::from_millis(200));
    let started = Instant::now();
    let result = futures_block(opened.store.run(|conn| {
        db_count(conn, "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) SELECT COUNT(*) FROM c")
    }));
    assert!(
        matches!(result, Err(StateError::Unavailable(_))),
        "{result:?}"
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    futures_block(opened.store.put_workspace(workspace("after"))).unwrap();
}

fn db_count(conn: &Connection, sql: &str) -> Result<i64, StateError> {
    conn.query_row(sql, [], |r| r.get(0))
        .map_err(|e| files::state_error(&e))
}

#[test]
fn a_full_queue_fails_with_busy_at_once() {
    let dir = Dir::new("busy");
    let opened = open(&dir);
    let store = opened.store;
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let blocker = store.run(move |_| {
        started_tx.send(()).unwrap();
        let _ = release_rx.recv();
        Ok(())
    });
    started_rx.recv().unwrap();
    let queued: Vec<_> = (0..super::QUEUE_JOBS)
        .map(|i| store.put_mapping(format!("k{i}"), "p".into()))
        .collect();
    let refused = futures_block(store.put_mapping("one-more".into(), "p".into()));
    assert_eq!(refused, Err(StateError::Busy));
    let refused_read = futures_block(store.workspaces());
    assert_eq!(refused_read, Err(StateError::Busy), "reads share the queue");
    release_tx.send(()).unwrap();
    futures_block(async {
        blocker.await.unwrap();
        for call in queued {
            call.await.unwrap();
        }
    });
    assert_eq!(
        futures_block(store.mappings()).unwrap().len(),
        super::QUEUE_JOBS
    );
}

fn raw(dir: &Dir) -> Connection {
    Connection::open(dir.db()).unwrap()
}

#[test]
fn a_value_over_its_bound_in_the_file_is_an_error_not_a_load() {
    let dir = Dir::new("over");
    seeded(&dir);
    {
        let conn = raw(&dir);
        conn.execute(
            "INSERT INTO tabs (id, workspace_id, position, title) VALUES ('t', 'w1', 0, ?1)",
            [&"x".repeat(2048)],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO device_settings VALUES ('big', ?1)",
            [&"x".repeat(20_000)],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pane_trees VALUES ('t', ?1)",
            [&"x".repeat(70_000)],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO device_layouts VALUES ('phone', ?1)",
            [&"x".repeat(70_000)],
        )
        .unwrap();
    }
    let opened = open(&dir);
    let store = &opened.store;
    assert!(matches!(
        futures_block(store.all_tabs()),
        Err(StateError::Corrupt(_))
    ));
    assert!(matches!(
        futures_block(store.tabs("w1".into())),
        Err(StateError::Corrupt(_))
    ));
    assert!(matches!(
        futures_block(store.setting("big".into())),
        Err(StateError::Corrupt(_))
    ));
    assert!(matches!(
        futures_block(store.settings()),
        Err(StateError::Corrupt(_))
    ));
    assert!(matches!(
        futures_block(store.pane_tree("t".into())),
        Err(StateError::Corrupt(_))
    ));
    assert!(matches!(
        futures_block(store.layout(tauminus_app::state::DeviceClass::Phone)),
        Err(StateError::Corrupt(_))
    ));
}

#[test]
fn a_list_with_more_rows_than_its_cap_is_refused() {
    let dir = Dir::new("rows-over");
    seeded(&dir);
    {
        let mut conn = raw(&dir);
        let tx = conn.transaction().unwrap();
        for i in 0..=tauminus_app::state::MAX_SETTINGS {
            tx.execute(
                "INSERT INTO device_settings VALUES (?1, 'v')",
                [format!("k{i:05}")],
            )
            .unwrap();
        }
        for i in 0..=tauminus_app::state::MAX_TABS {
            tx.execute(
                "INSERT INTO tabs (id, workspace_id, position, title) VALUES (?1, 'w1', 0, 't')",
                [format!("t{i:05}")],
            )
            .unwrap();
        }
        for i in 0..=tauminus_app::state::MAX_WORKSPACES {
            tx.execute(
                "INSERT OR IGNORE INTO workspaces (id, name, position) VALUES (?1, 'n', 0)",
                [format!("w{i:03}")],
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }
    let opened = open(&dir);
    let store = &opened.store;
    assert!(matches!(
        futures_block(store.settings()),
        Err(StateError::Limit { .. })
    ));
    assert!(matches!(
        futures_block(store.all_tabs()),
        Err(StateError::Limit { .. })
    ));
    assert!(matches!(
        futures_block(store.workspaces()),
        Err(StateError::Limit { .. })
    ));
}

// Review round: identity, foreign files, admission, startup budgets.

#[cfg(unix)]
#[test]
fn an_archive_name_that_links_to_the_active_file_is_not_a_finished_move() {
    use std::os::unix::fs::symlink;

    let dir = Dir::new("archive-symlink");
    fs::create_dir_all(&dir.0).unwrap();
    write_record(&dir, 1, &[]);
    fs::write(dir.db(), garbage()).unwrap();
    let archive = dir.0.join(format!("state.db.broken-{STAMP}"));
    symlink(dir.db(), &archive).unwrap();
    let error = open_err(&dir);
    assert!(matches!(error, StateError::Quarantine(_)), "{error:?}");
    assert_eq!(
        fs::read(dir.db()).unwrap(),
        garbage(),
        "the active file stays"
    );
    assert!(
        fs::symlink_metadata(&archive)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    // A dangling link at the archive name is a collision too, not free.
    fs::remove_file(&archive).unwrap();
    symlink(dir.0.join("nowhere"), &archive).unwrap();
    assert!(matches!(open_err(&dir), StateError::Quarantine(_)));
    assert_eq!(fs::read(dir.db()).unwrap(), garbage());
}

#[test]
fn two_distinct_files_under_both_names_are_a_collision_not_a_finished_move() {
    // Platform neutral: where no hard link is made, this is the only way
    // both names can exist, and recovery must keep both.
    let dir = Dir::new("both-distinct");
    fs::create_dir_all(&dir.0).unwrap();
    write_record(&dir, 1, &[]);
    fs::write(dir.db(), garbage()).unwrap();
    fs::write(dir.0.join(format!("state.db.broken-{STAMP}")), b"older").unwrap();
    assert!(matches!(open_err(&dir), StateError::Quarantine(_)));
    assert_eq!(fs::read(dir.db()).unwrap(), garbage());
    assert_eq!(
        fs::read(dir.0.join(format!("state.db.broken-{STAMP}"))).unwrap(),
        b"older"
    );
}

#[test]
fn a_table_named_like_sqlites_own_does_not_pass_as_one() {
    let dir = Dir::new("sqlitedata");
    fs::create_dir_all(&dir.0).unwrap();
    {
        let conn = Connection::open(dir.db()).unwrap();
        conn.execute_batch(
            "CREATE TABLE sqlitedata (x TEXT); INSERT INTO sqlitedata VALUES ('theirs');",
        )
        .unwrap();
    }
    let original = fs::read(dir.db()).unwrap();
    let opened = open(&dir);
    assert!(opened.notice.is_some(), "a foreign file is quarantined");
    assert_eq!(futures_block(opened.store.workspaces()).unwrap().len(), 0);
    assert_eq!(
        fs::read(dir.0.join(format!("state.db.broken-{STAMP}"))).unwrap(),
        original,
        "the preserved copy is byte-identical to what was found"
    );
}

#[test]
fn inspecting_a_foreign_wal_database_writes_nothing_to_it() {
    // A version 0 file in WAL mode with committed frames that are not
    // checkpointed. Closing a connection would checkpoint them into the main
    // file, so the connection must be set not to.
    let dir = Dir::new("foreign-wal");
    let source = Dir::new("foreign-wal-source");
    fs::create_dir_all(&source.0).unwrap();
    fs::create_dir_all(&dir.0).unwrap();
    let conn = Connection::open(source.db()).unwrap();
    conn.pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get::<_, String>(0))
        .unwrap();
    conn.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
    conn.execute_batch(
        "CREATE TABLE sqlitedata (x TEXT); INSERT INTO sqlitedata VALUES ('theirs');",
    )
    .unwrap();
    for name in ["state.db", "state.db-wal", "state.db-shm"] {
        fs::copy(source.0.join(name), dir.0.join(name)).unwrap();
    }
    drop(conn);
    let main = fs::read(dir.db()).unwrap();
    let wal = fs::read(dir.0.join("state.db-wal")).unwrap();
    assert_ne!(wal.len(), 0);

    match super::connect(&dir.db()) {
        Err(super::Failure::Corrupt(_)) => {}
        Err(super::Failure::Error(e)) => panic!("{e:?}"),
        Ok(_) => panic!("a foreign file was adopted"),
    }
    assert_eq!(
        fs::read(dir.db()).unwrap(),
        main,
        "the main file is untouched"
    );
    assert_eq!(fs::read(dir.0.join("state.db-wal")).unwrap(), wal);

    let opened = open(&dir);
    assert!(opened.notice.is_some());
    assert_eq!(
        fs::read(dir.0.join(format!("state.db.broken-{STAMP}"))).unwrap(),
        main
    );
    assert_eq!(
        fs::read(dir.0.join(format!("state.db.broken-{STAMP}-wal"))).unwrap(),
        wal
    );
}

#[test]
fn the_queue_holds_a_bounded_number_of_payload_bytes() {
    let dir = Dir::new("pending-bytes");
    let store = open(&dir).store;
    store.set_pending_budget(1024 * 1024);
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let blocker = store.run(move |_| {
        started_tx.send(()).unwrap();
        let _ = release_rx.recv();
        Ok(())
    });
    started_rx.recv().unwrap();

    let layout = "x".repeat(60_000);
    let mut queued = Vec::new();
    let mut first_busy = None;
    for i in 0..30 {
        let call = store.put_layout(tauminus_app::state::DeviceClass::Phone, layout.clone());
        // A refused call is already complete; a queued one waits for the
        // blocked writer.
        match poll_once(call) {
            Some(result) => {
                assert_eq!(result, Err(StateError::Busy));
                first_busy.get_or_insert(i);
            }
            None => queued.push(i),
        }
    }
    assert_eq!(
        first_busy,
        Some(17),
        "1 MiB holds 17 layouts of 60 000 bytes"
    );
    assert_eq!(store.pending.load(Ordering::Relaxed), 17 * 60_000);

    // A call that is alone over the budget is a limit, not a wait.
    store.set_pending_budget(1000);
    assert!(matches!(
        futures_block(store.put_layout(tauminus_app::state::DeviceClass::Desktop, layout.clone())),
        Err(StateError::Limit { .. })
    ));
    // A payload over its own bound is refused before it is queued.
    store.set_pending_budget(1024 * 1024);
    let over = "x".repeat(tauminus_app::state::MAX_LAYOUT_BYTES + 1);
    let before = store.pending.load(Ordering::Relaxed);
    assert!(matches!(
        futures_block(store.put_layout(tauminus_app::state::DeviceClass::Desktop, over)),
        Err(StateError::Limit {
            what: "device layout",
            ..
        })
    ));
    assert_eq!(store.pending.load(Ordering::Relaxed), before);

    release_tx.send(()).unwrap();
    futures_block(blocker).unwrap();
    // Drain: a call after the queue empties is admitted again.
    futures_block(store.workspaces()).unwrap();
    assert_eq!(store.pending.load(Ordering::Relaxed), 0);
    futures_block(store.put_layout(tauminus_app::state::DeviceClass::Desktop, layout)).unwrap();
}

/// Polls a future once: its output if it is already complete.
fn poll_once<T>(mut call: tauminus_app::ports::BoxFuture<'_, T>) -> Option<T> {
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    match call.as_mut().poll(&mut context) {
        std::task::Poll::Ready(value) => Some(value),
        std::task::Poll::Pending => None,
    }
}

fn sparse(path: &std::path::Path, len: u64) {
    fs::File::create(path).unwrap().set_len(len).unwrap();
}

#[test]
fn an_oversize_database_is_neither_copied_nor_read_and_start_empty_renames_it() {
    let dir = Dir::new("oversize-db");
    fs::create_dir_all(&dir.0).unwrap();
    let size = files::MAX_COPY_DB_BYTES + 1;
    sparse(&dir.db(), size);
    let error = open_err(&dir);
    assert_eq!(
        error,
        StateError::TooLarge {
            file: "state.db".into(),
            bytes: size,
            max: files::MAX_COPY_DB_BYTES
        }
    );
    assert_eq!(fs::metadata(dir.db()).unwrap().len(), size, "left in place");
    assert!(
        dir.names().iter().all(|n| !n.contains("broken")),
        "{:?}",
        dir.names()
    );

    let opened = SqliteStateStore::start_empty(&dir.0, NOW).unwrap();
    assert!(opened.notice.is_some());
    assert_eq!(
        fs::metadata(dir.0.join(format!("state.db.broken-{STAMP}")))
            .unwrap()
            .len(),
        size,
        "set aside by renaming, not read"
    );
}

#[test]
fn an_oversize_wal_is_refused_unread_and_start_empty_sets_it_aside() {
    let dir = Dir::new("oversize-wal");
    seeded(&dir);
    let size = files::MAX_COPY_WAL_BYTES + 1;
    sparse(&dir.0.join("state.db-wal"), size);
    let before = fs::read(dir.db()).unwrap();
    assert!(matches!(
        open_err(&dir),
        StateError::TooLarge { ref file, .. } if file == "state.db-wal"
    ));
    assert_eq!(fs::read(dir.db()).unwrap(), before);
    assert_eq!(
        fs::metadata(dir.0.join("state.db-wal")).unwrap().len(),
        size
    );

    let opened = SqliteStateStore::start_empty(&dir.0, NOW).unwrap();
    assert_eq!(opened.notice.unwrap().files.len(), 2);
    assert_eq!(
        fs::metadata(dir.0.join(format!("state.db.broken-{STAMP}-wal")))
            .unwrap()
            .len(),
        size
    );
}

#[test]
fn an_oversize_quarantine_record_is_not_read_and_start_empty_moves_it_aside() {
    let dir = Dir::new("oversize-record");
    fs::create_dir_all(&dir.0).unwrap();
    let size = files::MAX_RECORD_BYTES + 1;
    sparse(&dir.0.join("state.db.quarantine"), size);
    assert!(matches!(
        open_err(&dir),
        StateError::TooLarge { ref file, .. } if file == "state.db.quarantine"
    ));
    assert!(!dir.db().exists());
    let opened = SqliteStateStore::start_empty(&dir.0, NOW).unwrap();
    assert!(
        opened
            .notice
            .unwrap()
            .files
            .contains(&format!("state.db.quarantine.broken-{STAMP}"))
    );
    assert_eq!(fs::metadata(aside(&dir, STAMP)).unwrap().len(), size);
}

#[test]
fn a_record_keeps_only_its_latest_paths() {
    let dir = Dir::new("record-cap");
    fs::create_dir_all(&dir.0).unwrap();
    let paths: Vec<String> = (0..100)
        .map(|i| format!("/x/state.db.broken-{i}"))
        .collect();
    let record = files::Record {
        phase: files::Phase::Creating,
        stamp: STAMP.into(),
        paths,
    };
    files::notice_pending(&dir.0, record).unwrap();
    let read = files::read_record(&dir.0).unwrap().unwrap();
    assert_eq!(read.paths.len(), 64);
    assert_eq!(read.paths.last().unwrap(), "/x/state.db.broken-99");
    assert_eq!(read.paths[0], "/x/state.db.broken-36");
}

// Review round three: WAL budget, lookup charges, directory flush.

fn long_id(i: usize) -> String {
    format!("{i:0>256}")
}

/// The largest accepted write: 2 000 tabs, every field at its limit, each
/// with a full 64 KiB pane tree, in one `replace_workspace`.
fn max_replacement() -> (WorkspaceRecord, Vec<TabRecord>, Vec<(String, String)>) {
    let workspace = WorkspaceRecord {
        id: "w".repeat(256),
        name: "n".repeat(1024),
        position: 0,
        active_tab: None,
    };
    let tabs: Vec<TabRecord> = (0..tauminus_app::state::MAX_TABS)
        .map(|i| TabRecord {
            id: long_id(i),
            workspace_id: workspace.id.clone(),
            position: u32::try_from(i).unwrap(),
            host_id: Some("h".repeat(256)),
            project_id: Some("p".repeat(256)),
            kind: Some("k".repeat(256)),
            folder: Some("f".repeat(4096)),
            title: "t".repeat(1024),
            session_id: Some("s".repeat(256)),
        })
        .collect();
    let trees = tabs
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let filler = char::from(b'a' + u8::try_from(i % 26).unwrap());
            (
                t.id.clone(),
                filler
                    .to_string()
                    .repeat(tauminus_app::state::MAX_PANE_TREE_BYTES),
            )
        })
        .collect();
    (workspace, tabs, trees)
}

#[test]
fn the_wal_a_maximum_write_leaves_after_an_unclean_exit_is_within_the_startup_budget() {
    let dir = Dir::new("max-write");
    let crashed = Dir::new("max-write-crash");
    let (workspace, tabs, trees) = max_replacement();
    let store = open(&dir).store;
    futures_block(store.replace_workspace(workspace.clone(), tabs.clone(), trees.clone())).unwrap();

    // An unclean exit: the files as they are while the store is open, with
    // the WAL the write left and nothing checkpointed or closed.
    fs::create_dir_all(&crashed.0).unwrap();
    for name in ["state.db", "state.db-wal", "state.db-shm"] {
        if dir.0.join(name).exists() {
            fs::copy(dir.0.join(name), crashed.0.join(name)).unwrap();
        }
    }
    drop(store);
    let wal = fs::metadata(crashed.0.join("state.db-wal")).unwrap().len();
    assert!(
        wal > 100 * 1024 * 1024,
        "the write did leave a large WAL: {wal}"
    );
    assert!(
        wal < files::MAX_COPY_WAL_BYTES,
        "{wal} against {}",
        files::MAX_COPY_WAL_BYTES
    );

    let reopened = open(&crashed);
    assert!(reopened.notice.is_none(), "healthy, not quarantined");
    let loaded = futures_block(reopened.store.all_tabs()).unwrap();
    assert_eq!(loaded.len(), tauminus_app::state::MAX_TABS);
    assert_eq!(loaded[0], tabs[0]);
    assert_eq!(
        futures_block(reopened.store.pane_tree(tabs[1999].id.clone())).unwrap(),
        Some(trees[1999].1.clone())
    );
}

#[test]
fn the_wal_budget_follows_from_the_write_bounds() {
    let worst = files::WORST_TRANSACTION_BYTES;
    assert_eq!(worst, 2_000 * (65_536 + 5 * 256 + 4_096 + 1_024));
    assert_eq!(files::MAX_COPY_WAL_BYTES, 2 * worst + 32 * 1024 * 1024);
}

#[test]
fn keys_of_reads_and_deletes_are_charged_to_the_pending_budget() {
    let dir = Dir::new("lookup-charge");
    let store = open(&dir).store;
    store.set_pending_budget(1024);
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let blocker = store.run(move |_| {
        started_tx.send(()).unwrap();
        let _ = release_rx.recv();
        Ok(())
    });
    started_rx.recv().unwrap();

    let key = "k".repeat(256);
    let mut first_busy = None;
    for i in 0..8 {
        let outcome = if i % 2 == 0 {
            poll_once(store.setting(key.clone())).map(|r| r.map(drop))
        } else {
            poll_once(store.delete_setting(key.clone())).map(|r| r.map(drop))
        };
        if let Some(result) = outcome {
            assert_eq!(result, Err(StateError::Busy));
            first_busy.get_or_insert(i);
        }
    }
    assert_eq!(first_busy, Some(4), "1 024 bytes hold four 256-byte keys");
    assert_eq!(store.pending.load(Ordering::Relaxed), 1024);

    let over = "k".repeat(257);
    let before = store.pending.load(Ordering::Relaxed);
    for result in [
        poll_once(store.setting(over.clone())).unwrap().map(drop),
        poll_once(store.delete_setting(over.clone()))
            .unwrap()
            .map(drop),
        poll_once(store.pane_tree(over.clone())).unwrap().map(drop),
        poll_once(store.recents(over)).unwrap().map(drop),
    ] {
        assert!(
            matches!(result, Err(StateError::Limit { .. })),
            "{result:?}"
        );
    }
    assert_eq!(
        store.pending.load(Ordering::Relaxed),
        before,
        "refused calls are not queued"
    );

    release_tx.send(()).unwrap();
    futures_block(blocker).unwrap();
    futures_block(store.workspaces()).unwrap();
    assert_eq!(store.pending.load(Ordering::Relaxed), 0);
}

fn fail_flush_number(n: usize) {
    let mut calls = 0;
    files::FLUSH_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |_| {
            calls += 1;
            if calls == n {
                Err(std::io::Error::other("injected flush failure"))
            } else {
                Ok(())
            }
        }));
    });
}

/// Every flush fails until the hook is cleared.
fn fail_every_flush() {
    files::FLUSH_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(|_| {
            Err(std::io::Error::other("injected flush failure"))
        }));
    });
}

/// Fails the flushes whose numbers (1-based, counted from now) are listed.
fn fail_flush_numbers(numbers: &'static [usize]) {
    let mut calls = 0;
    files::FLUSH_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |_| {
            calls += 1;
            if numbers.contains(&calls) {
                Err(std::io::Error::other("injected flush failure"))
            } else {
                Ok(())
            }
        }));
    });
}

fn clear_flush_hook() {
    files::FLUSH_HOOK.with(|hook| *hook.borrow_mut() = None);
}

#[test]
fn a_failed_flush_before_the_moves_stops_the_quarantine_in_phase_one() {
    let dir = Dir::new("flush-first");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.db(), garbage()).unwrap();
    fail_flush_number(1); // after the record is written, before any move
    let error = open_err(&dir);
    clear_flush_hook();
    assert!(matches!(error, StateError::Quarantine(_)), "{error:?}");
    assert_eq!(fs::read(dir.db()).unwrap(), garbage(), "nothing moved");
    let record = fs::read_to_string(dir.0.join("state.db.quarantine")).unwrap();
    assert!(record.contains("\"phase\":1"), "{record}");
    assert!(dir.names().iter().all(|n| !n.contains("broken")));
    // The next start resumes from the record.
    let opened = open(&dir);
    assert!(opened.notice.is_some());
    assert_eq!(
        fs::read(dir.0.join(format!("state.db.broken-{STAMP}"))).unwrap(),
        garbage()
    );
}

#[test]
fn a_failed_flush_after_the_moves_keeps_the_record_in_phase_one() {
    let dir = Dir::new("flush-second");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.db(), garbage()).unwrap();
    fail_flush_number(3); // after the renames, before the record says so
    let error = open_err(&dir);
    clear_flush_hook();
    assert!(matches!(error, StateError::Quarantine(_)), "{error:?}");
    let record = fs::read_to_string(dir.0.join("state.db.quarantine")).unwrap();
    assert!(record.contains("\"phase\":1"), "{record}");
    assert!(
        !dir.db().exists(),
        "no fresh database before the record advances"
    );
    let opened = open(&dir);
    assert!(opened.notice.is_some());
    assert_eq!(
        fs::read(dir.0.join(format!("state.db.broken-{STAMP}"))).unwrap(),
        garbage()
    );
}

#[test]
fn a_failed_flush_after_the_fresh_database_keeps_the_record_in_phase_two() {
    let dir = Dir::new("flush-third");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.db(), garbage()).unwrap();
    fail_flush_number(6); // writing the phase 3 record
    let error = open_err(&dir);
    clear_flush_hook();
    assert!(matches!(error, StateError::Quarantine(_)), "{error:?}");
    let opened = open(&dir);
    assert!(opened.notice.is_some(), "the restart reaches the notice");
}

#[test]
fn a_flush_the_platform_does_not_support_is_skipped() {
    let dir = Dir::new("flush-unsupported");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.db(), garbage()).unwrap();
    files::FLUSH_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(|_| Err(std::io::ErrorKind::Unsupported.into())));
    });
    let result = SqliteStateStore::open_at(&dir.0, NOW);
    clear_flush_hook();
    assert!(result.unwrap().notice.is_some());
}

#[test]
fn a_failed_flush_when_dismissing_is_reported() {
    let dir = Dir::new("flush-dismiss");
    fs::create_dir_all(&dir.0).unwrap();
    write_record(&dir, 3, &[]);
    fail_flush_number(1);
    let error = files::done(&dir.0).unwrap_err();
    clear_flush_hook();
    assert!(matches!(error, StateError::Quarantine(_)));
    files::done(&dir.0).unwrap();
}

// Review round four.

#[test]
fn sqlites_own_objects_do_not_make_a_healthy_file_look_tampered() {
    let dir = Dir::new("analyze");
    seeded(&dir);
    {
        let conn = raw(&dir);
        conn.execute_batch("ANALYZE").unwrap();
        let stat: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name = 'sqlite_stat1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stat, 1, "ANALYZE made sqlite_stat1");
    }
    let opened = open(&dir);
    assert!(opened.notice.is_none(), "not quarantined");
    assert_eq!(futures_block(opened.store.workspaces()).unwrap().len(), 1);
    drop(opened);
    // A user table that only starts like SQLite's is still foreign.
    raw(&dir)
        .execute_batch("CREATE TABLE sqlitedata (x)")
        .unwrap();
    assert!(open(&dir).notice.is_some());
}

#[test]
fn a_negative_schema_version_is_foreign_and_quarantined() {
    let dir = Dir::new("negative");
    seeded(&dir);
    set_version(&dir, -5);
    let original = fs::read(dir.db()).unwrap();
    match super::connect(&dir.db()) {
        Err(super::Failure::Corrupt(_)) => {}
        Err(super::Failure::Error(e)) => panic!("{e:?}"),
        Ok(_) => panic!("a negative version was adopted"),
    }
    assert_eq!(
        fs::read(dir.db()).unwrap(),
        original,
        "connect wrote nothing"
    );
    let opened = open(&dir);
    assert!(opened.notice.is_some());
    assert_eq!(
        fs::read(dir.0.join(format!("state.db.broken-{STAMP}"))).unwrap(),
        original
    );
}

#[test]
fn connect_refuses_a_newer_version_without_writing() {
    let dir = Dir::new("connect-newer");
    seeded(&dir);
    set_version(&dir, 99);
    // Opening a WAL-mode file creates its -wal and -shm even to read, which
    // is why the diagnosis works on a copy; the guarantee here is that the
    // main file is not written.
    let main = || {
        let meta = fs::metadata(dir.db()).unwrap();
        (fs::read(dir.db()).unwrap(), meta.modified().unwrap())
    };
    let before = main();
    match super::connect(&dir.db()) {
        Err(super::Failure::Error(StateError::NewerVersion { found, supported })) => {
            assert_eq!((found, supported), (99, schema::latest()));
        }
        Err(super::Failure::Corrupt(why)) => panic!("wrong refusal: {why}"),
        Err(super::Failure::Error(other)) => panic!("wrong refusal: {other:?}"),
        Ok(_) => panic!("a newer file was opened for use"),
    }
    assert_eq!(
        main(),
        before,
        "the main file's bytes and time are unchanged"
    );
}

#[test]
fn a_failed_migration_leaves_the_main_file_byte_identical() {
    let dir = Dir::new("migration-bytes");
    fs::create_dir_all(&dir.0).unwrap();
    {
        // A healthy version 0 file with no objects, not an empty one.
        let conn = Connection::open(dir.db()).unwrap();
        conn.execute_batch("CREATE TABLE t (x); DROP TABLE t; VACUUM;")
            .unwrap();
    }
    let before = fs::read(dir.db()).unwrap();
    assert_ne!(before.len(), 0);
    let failing = ["CREATE TABLE a (x)", "CREATE TABLE a (x)"];
    match super::connect_with(&dir.db(), &failing) {
        Err(super::Failure::Error(StateError::Migration(_))) => {}
        Err(super::Failure::Error(other)) => panic!("{other:?}"),
        Err(super::Failure::Corrupt(why)) => panic!("quarantined a healthy file: {why}"),
        Ok(_) => panic!("the migration cannot succeed"),
    }
    assert_eq!(
        fs::read(dir.db()).unwrap(),
        before,
        "the header was not rewritten"
    );
    assert_eq!(snapshot(&dir).0, ["state.db"], "no WAL or shm appeared");
    // The same file migrates normally afterwards and ends in WAL mode.
    let conn = super::connect(&dir.db()).ok().unwrap();
    let mode: String = conn
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
}

#[test]
fn a_failed_migration_on_a_file_in_wal_mode_leaves_it_and_its_wal_untouched() {
    // A healthy version 0 file already in WAL mode, with committed frames
    // that are not checkpointed: closing a connection would fold them into
    // the main file.
    let dir = Dir::new("migration-wal");
    let source = Dir::new("migration-wal-source");
    fs::create_dir_all(&source.0).unwrap();
    fs::create_dir_all(&dir.0).unwrap();
    let conn = Connection::open(source.db()).unwrap();
    conn.pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get::<_, String>(0))
        .unwrap();
    conn.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
    conn.execute_batch("CREATE TABLE t (x); INSERT INTO t VALUES (1); DROP TABLE t;")
        .unwrap();
    for name in ["state.db", "state.db-wal", "state.db-shm"] {
        fs::copy(source.0.join(name), dir.0.join(name)).unwrap();
    }
    drop(conn);
    let main = fs::read(dir.db()).unwrap();
    let wal = fs::read(dir.0.join("state.db-wal")).unwrap();
    assert_ne!(wal.len(), 0, "committed frames wait in the WAL");

    let failing = ["CREATE TABLE a (x)", "CREATE TABLE a (x)"];
    match super::connect_with(&dir.db(), &failing) {
        Err(super::Failure::Error(StateError::Migration(_))) => {}
        Err(super::Failure::Error(other)) => panic!("{other:?}"),
        Err(super::Failure::Corrupt(why)) => panic!("quarantined a healthy file: {why}"),
        Ok(_) => panic!("the migration cannot succeed"),
    }
    assert_eq!(
        fs::read(dir.db()).unwrap(),
        main,
        "the main file is untouched"
    );
    assert_eq!(
        fs::read(dir.0.join("state.db-wal")).unwrap(),
        wal,
        "so is the WAL"
    );
}

#[test]
fn a_migration_that_commits_before_a_failed_schema_check_keeps_its_wal_and_is_quarantined_whole() {
    // A WAL-mode version 0 file with committed frames. The injected step
    // commits a table the schema does not have, so the migration succeeds
    // and the schema check fails.
    let dir = Dir::new("commit-then-verify");
    let source = Dir::new("commit-then-verify-source");
    fs::create_dir_all(&source.0).unwrap();
    fs::create_dir_all(&dir.0).unwrap();
    let conn = Connection::open(source.db()).unwrap();
    conn.pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get::<_, String>(0))
        .unwrap();
    conn.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
    conn.execute_batch("CREATE TABLE t (x); DROP TABLE t;")
        .unwrap();
    for name in ["state.db", "state.db-wal", "state.db-shm"] {
        fs::copy(source.0.join(name), dir.0.join(name)).unwrap();
    }
    drop(conn);
    let main = fs::read(dir.db()).unwrap();
    let wal_before = fs::metadata(dir.0.join("state.db-wal")).unwrap().len();

    match super::connect_with(&dir.db(), &["CREATE TABLE odd (x)"]) {
        Err(super::Failure::Corrupt(_)) => {}
        Err(super::Failure::Error(other)) => panic!("{other:?}"),
        Ok(_) => panic!("the schema check passed"),
    }
    assert_eq!(
        fs::read(dir.db()).unwrap(),
        main,
        "closing did not checkpoint the committed migration into the main file"
    );
    assert!(
        fs::metadata(dir.0.join("state.db-wal")).unwrap().len() > wal_before,
        "the migration's frames wait in the WAL"
    );

    // The file now has the migrated schema; the next start quarantines the
    // database with its WAL.
    let opened = open(&dir);
    assert!(opened.notice.is_some());
    assert_eq!(
        fs::read(dir.0.join(format!("state.db.broken-{STAMP}"))).unwrap(),
        main
    );
    assert!(dir.0.join(format!("state.db.broken-{STAMP}-wal")).exists());
}

#[test]
fn a_restart_flushes_before_the_first_move_and_moves_nothing_if_it_fails() {
    let dir = Dir::new("flush-restart");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.db(), garbage()).unwrap();
    fs::write(dir.0.join("state.db-wal"), b"wal bytes").unwrap();
    // First start: the flush after the marker's rename fails, so the marker
    // is visible and not known durable.
    fail_flush_number(1);
    assert!(matches!(open_err(&dir), StateError::Quarantine(_)));
    clear_flush_hook();

    // Restart: the flush fails again. The resume must not move anything.
    fail_every_flush();
    let error = open_err(&dir);
    clear_flush_hook();
    assert!(matches!(error, StateError::Quarantine(_)), "{error:?}");
    assert_eq!(
        fs::read(dir.db()).unwrap(),
        garbage(),
        "state.db did not move"
    );
    assert_eq!(fs::read(dir.0.join("state.db-wal")).unwrap(), b"wal bytes");
    assert!(
        dir.names().iter().all(|n| !n.contains("broken")),
        "{:?}",
        dir.names()
    );
    let record = fs::read_to_string(dir.0.join("state.db.quarantine")).unwrap();
    assert!(record.contains("\"phase\":1"), "{record}");

    // Once the flush works the resume moves the whole set.
    let opened = open(&dir);
    assert_eq!(opened.notice.unwrap().files.len(), 2);
    assert_eq!(
        fs::read(dir.0.join(format!("state.db.broken-{STAMP}-wal"))).unwrap(),
        b"wal bytes"
    );
}

#[test]
fn a_phase_two_restart_flushes_before_a_fresh_database_appears() {
    let dir = Dir::new("flush-phase-two");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.0.join(format!("state.db.broken-{STAMP}")), garbage()).unwrap();
    write_record(&dir, 2, &[preserved(&dir, "")]);
    fail_every_flush();
    let error = open_err(&dir);
    clear_flush_hook();
    assert!(matches!(error, StateError::Quarantine(_)), "{error:?}");
    assert!(
        !dir.db().exists(),
        "no fresh database before the record is durable"
    );
    assert!(!dir.0.join("state.db.creating").exists());
    assert!(open(&dir).notice.is_some());
}

#[test]
fn a_phase_three_restart_shows_the_notice_only_after_the_flush() {
    let dir = Dir::new("flush-phase-three");
    fs::create_dir_all(&dir.0).unwrap();
    drop(open(&dir));
    fs::write(dir.0.join(format!("state.db.broken-{STAMP}")), garbage()).unwrap();
    write_record(&dir, 3, &[preserved(&dir, "")]);
    fail_every_flush();
    let error = open_err(&dir);
    clear_flush_hook();
    assert!(matches!(error, StateError::Quarantine(_)), "{error:?}");
    assert!(open(&dir).notice.is_some());
}

#[test]
fn start_empty_after_a_failed_post_move_flush_lists_every_archived_file() {
    let dir = Dir::new("reset-after-moves");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.db(), garbage()).unwrap();
    fs::write(dir.0.join("state.db-wal"), b"wal bytes").unwrap();
    // Phase 1 moves the database and the WAL, then the flush after the
    // moves fails: the record still lists nothing.
    fail_flush_number(3);
    assert!(matches!(open_err(&dir), StateError::Quarantine(_)));
    clear_flush_hook();
    assert!(!dir.db().exists());
    assert!(dir.0.join(format!("state.db.broken-{STAMP}")).exists());

    // Start empty: its resume fails at its first flush and the marker is
    // archived. The notice must still name the files already moved.
    fail_flush_number(1);
    let opened = SqliteStateStore::start_empty(&dir.0, NOW).unwrap();
    clear_flush_hook();
    let notice = opened.notice.expect("the notice is pending");
    for name in [
        format!("state.db.broken-{STAMP}"),
        format!("state.db.broken-{STAMP}-wal"),
        format!("state.db.quarantine.broken-{STAMP}"),
    ] {
        assert!(
            notice.files.contains(&name),
            "{name} missing from {notice:?}"
        );
    }
    assert_eq!(
        fs::read(dir.0.join(format!("state.db.broken-{STAMP}"))).unwrap(),
        garbage()
    );
    assert_eq!(
        fs::read(dir.0.join(format!("state.db.broken-{STAMP}-wal"))).unwrap(),
        b"wal bytes"
    );
    assert_eq!(futures_block(opened.store.workspaces()).unwrap().len(), 0);
}

#[test]
fn start_empty_with_nothing_moved_yet_moves_the_files_and_lists_them() {
    let dir = Dir::new("reset-before-moves");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.db(), garbage()).unwrap();
    fs::write(dir.0.join("state.db-wal"), b"wal bytes").unwrap();
    fail_flush_number(1); // the marker is written, nothing moved
    assert!(matches!(open_err(&dir), StateError::Quarantine(_)));
    clear_flush_hook();
    assert!(dir.db().exists());

    fail_flush_number(1); // the resume inside start_empty fails before any move
    let opened = SqliteStateStore::start_empty(&dir.0, NOW).unwrap();
    clear_flush_hook();
    let notice = opened.notice.unwrap();
    assert_eq!(notice.files.len(), 3, "{notice:?}");
    assert_eq!(
        fs::read(dir.0.join(format!("state.db.broken-{STAMP}-wal"))).unwrap(),
        b"wal bytes",
        "the files at their original names were moved, not left unreferenced"
    );
    assert_eq!(futures_block(opened.store.workspaces()).unwrap().len(), 0);
}

/// The barrier runs after the writes queued before it: once it returns, the
/// main file alone (copied without its WAL, as after a power loss that kept
/// only synced pages) holds the marker and the value.
#[tokio::test]
async fn make_durable_puts_earlier_writes_into_the_main_file() {
    let dir = Dir::new("durable");
    let opened = SqliteStateStore::open(&dir.0).unwrap();
    let store = opened.store;
    let value = store.put_setting("vault.idleMinutes".into(), "1".into());
    let marker = store.put_setting("_import.legacy".into(), "k\tdigest\n".into());
    let barrier = store.make_durable();
    value.await.unwrap();
    marker.await.unwrap();
    barrier.await.unwrap();
    let copy = Dir::new("durable-copy");
    fs::create_dir_all(&copy.0).unwrap();
    fs::copy(dir.db(), copy.db()).unwrap();
    assert!(!copy.db().with_extension("db-wal").exists());
    let conn = Connection::open(copy.db()).unwrap();
    let rows: Vec<(String, String)> = conn
        .prepare("SELECT id, value FROM device_settings ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        rows,
        [
            ("_import.legacy".to_owned(), "k\tdigest\n".to_owned()),
            ("vault.idleMinutes".to_owned(), "1".to_owned())
        ]
    );
}

#[test]
fn a_flush_error_while_start_empty_archives_the_marker_never_leaves_a_silent_blank_database() {
    // Phase 1 moved the database and the WAL; the record does not list them.
    // start_empty then fails twice: once in its resume (which sends it to
    // archive the marker) and once at flush number `second`, which can land
    // on the marker's move. Whatever the pair, the next normal open must
    // refuse or show the notice with the preserved files: never create a
    // blank database without one.
    let pairs: [&'static [usize]; 12] = [
        &[1, 2],
        &[1, 3],
        &[1, 4],
        &[1, 5],
        &[2, 3],
        &[2, 4],
        &[2, 5],
        &[3, 4],
        &[3, 5],
        &[3, 6],
        &[4, 5],
        &[4, 6],
    ];
    for pair in pairs {
        let dir = Dir::new("marker-move");
        fs::create_dir_all(&dir.0).unwrap();
        fs::write(dir.db(), garbage()).unwrap();
        fs::write(dir.0.join("state.db-wal"), b"wal bytes").unwrap();
        fail_flush_number(3);
        assert!(matches!(open_err(&dir), StateError::Quarantine(_)));
        clear_flush_hook();

        fail_flush_numbers(pair);
        let reset = SqliteStateStore::start_empty(&dir.0, NOW);
        clear_flush_hook();
        drop(reset);

        match SqliteStateStore::open_at(&dir.0, NOW) {
            Err(_) => {}
            Ok(opened) => {
                let notice = opened
                    .notice
                    .unwrap_or_else(|| panic!("{pair:?}: a silent open"));
                for name in [
                    format!("state.db.broken-{STAMP}"),
                    format!("state.db.broken-{STAMP}-wal"),
                ] {
                    assert!(notice.files.contains(&name), "{pair:?}: {notice:?}");
                }
            }
        }
        assert_eq!(
            fs::read(dir.0.join(format!("state.db.broken-{STAMP}"))).unwrap(),
            garbage(),
            "{pair:?}"
        );
        assert_eq!(
            fs::read(dir.0.join(format!("state.db.broken-{STAMP}-wal"))).unwrap(),
            b"wal bytes",
            "{pair:?}"
        );
    }
}

#[test]
fn a_recovery_record_with_too_many_paths_is_unreadable_and_start_empty_handles_it() {
    let dir = Dir::new("many-paths");
    fs::create_dir_all(&dir.0).unwrap();
    let paths: Vec<String> = (0..20_000)
        .map(|i| format!("/x/state.db.broken-{i}"))
        .collect();
    let json = serde_json::json!({ "phase": 3, "time": STAMP, "paths": paths });
    fs::write(dir.0.join("state.db.quarantine"), json.to_string()).unwrap();
    assert!(matches!(open_err(&dir), StateError::Quarantine(_)));
    let opened = SqliteStateStore::start_empty(&dir.0, NOW).unwrap();
    let notice = opened.notice.unwrap();
    assert!(notice.files.len() <= 4, "{}", notice.files.len());
    assert!(
        notice
            .files
            .contains(&format!("state.db.quarantine.broken-{STAMP}"))
    );
}

#[test]
fn a_version_1_file_moves_to_version_2_with_its_workspaces() {
    let dir = Dir::new("v1-to-v2");
    fs::create_dir_all(&dir.0).unwrap();
    {
        // A file a version 1 build left: its schema and nothing newer.
        let mut conn = Connection::open(dir.db()).unwrap();
        schema::migrate(&mut conn, &schema::MIGRATIONS[..1]).unwrap();
        assert_eq!(schema::version(&conn).unwrap(), 1);
        conn.execute_batch(
            "INSERT INTO workspaces (id, name, position, active_tab) VALUES ('w1', 'Main', 0, 't1');
             INSERT INTO tabs (id, workspace_id, position, title) VALUES ('t1', 'w1', 0, 'Shell');
             INSERT INTO pane_trees (tab_id, tree) VALUES ('t1', '{}');",
        )
        .unwrap();
    }
    let opened = open(&dir);
    let store = opened.store;
    let workspaces = futures_block(store.workspaces()).unwrap();
    assert_eq!(workspaces.len(), 1);
    assert_eq!(workspaces[0].active_tab.as_deref(), Some("t1"));
    assert_eq!(futures_block(store.tabs("w1".into())).unwrap().len(), 1);
    assert_eq!(
        futures_block(store.pane_tree("t1".into()))
            .unwrap()
            .as_deref(),
        Some("{}")
    );
    assert_eq!(
        futures_block(store.project_selections("w1".into()))
            .unwrap()
            .len(),
        0
    );
    drop(store);
    let conn = Connection::open(dir.db()).unwrap();
    assert_eq!(schema::version(&conn).unwrap(), schema::latest());
    assert_eq!(schema::latest(), 14);
}

#[test]
fn a_version_2_file_puts_its_tabs_in_home_on_this_computer_as_terminals() {
    let dir = Dir::new("v2-to-v3");
    fs::create_dir_all(&dir.0).unwrap();
    {
        let mut conn = Connection::open(dir.db()).unwrap();
        schema::migrate(&mut conn, &schema::MIGRATIONS[..2]).unwrap();
        conn.execute_batch(
            "INSERT INTO workspaces (id, name, position) VALUES ('w1', 'Main', 0);
             INSERT INTO tabs (id, workspace_id, position, host_id, title)
                 VALUES ('local', 'w1', 0, NULL, 'Shell'), ('ssh', 'w1', 1, 'h1', 'web');
             INSERT INTO tabs (id, workspace_id, position, host_id, project_id, title)
                 VALUES ('placed', 'w1', 2, 'h1', 'api', 'api');",
        )
        .unwrap();
    }
    let store = open(&dir).store;
    let tabs = futures_block(store.tabs("w1".into())).unwrap();
    assert_eq!(tabs.len(), 3);
    for tab in &tabs[..2] {
        assert_eq!(tab.host_id, None, "{}", tab.id);
        assert_eq!(tab.project_id.as_deref(), Some("home"), "{}", tab.id);
        assert_eq!(tab.kind.as_deref(), Some("terminal"), "{}", tab.id);
    }
    // A tab that had a project keeps it and its host, and becomes a terminal.
    let placed = &tabs[2];
    assert_eq!(placed.id, "placed");
    assert_eq!(placed.host_id.as_deref(), Some("h1"));
    assert_eq!(placed.project_id.as_deref(), Some("api"));
    assert_eq!(placed.kind.as_deref(), Some("terminal"));
}

#[test]
fn a_version_2_file_without_tabs_moves_to_version_3() {
    let dir = Dir::new("v2-empty");
    fs::create_dir_all(&dir.0).unwrap();
    {
        let mut conn = Connection::open(dir.db()).unwrap();
        schema::migrate(&mut conn, &schema::MIGRATIONS[..2]).unwrap();
        conn.execute_batch("INSERT INTO workspaces (id, name, position) VALUES ('w1', 'Main', 0);")
            .unwrap();
    }
    let store = open(&dir).store;
    assert_eq!(futures_block(store.tabs("w1".into())).unwrap(), Vec::new());
    let conn = Connection::open(dir.db()).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, schema::latest());
}

#[test]
fn a_version_3_file_forgets_the_titles_it_saved_as_no_tab_was_renamed() {
    let dir = Dir::new("v3-to-v4");
    fs::create_dir_all(&dir.0).unwrap();
    {
        // As a version 3 build saved them: each title the label of what ran
        // in the tab's focused pane, never a name the user gave.
        let mut conn = Connection::open(dir.db()).unwrap();
        schema::migrate(&mut conn, &schema::MIGRATIONS[..3]).unwrap();
        conn.execute_batch(
            "INSERT INTO workspaces (id, name, position) VALUES ('w1', 'Main', 0);
             INSERT INTO tabs (id, workspace_id, position, host_id, project_id, kind, title)
                 VALUES ('local', 'w1', 0, NULL, 'home', 'terminal', 'Terminal'),
                        ('host', 'w1', 1, 'h1', 'api', 'terminal', 'web (old label)'),
                        ('typed', 'w1', 2, NULL, 'home', 'terminal',
                            'SSH connection typed in by hand'),
                        ('saved', 'w1', 3, NULL, 'home', 'terminal', 'Saved host');",
        )
        .unwrap();
    }
    let store = open(&dir).store;
    let tabs = futures_block(store.tabs("w1".into())).unwrap();
    assert_eq!(
        tabs.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
        ["local", "host", "typed", "saved"]
    );
    assert!(tabs.iter().all(|tab| tab.title.is_empty()), "{tabs:?}");
    drop(store);

    // Once: a name given after the step stays across a reopen.
    let conn = Connection::open(dir.db()).unwrap();
    conn.execute("UPDATE tabs SET title = 'build' WHERE id = 'local'", [])
        .unwrap();
    drop(conn);
    let store = open(&dir).store;
    let tabs = futures_block(store.tabs("w1".into())).unwrap();
    assert_eq!(tabs[0].title, "build");
}

#[test]
fn the_open_tree_branches_survive_a_restart() {
    use tauminus_app::layout::DeviceLayouts;
    use tauminus_app::state::DeviceClass;
    use tauminus_domain::tree::{OpenBranches, TreeNode};
    use tauminus_domain::{HostRef, ProjectId};

    let dir = Dir::new("tree-restart");
    let saved = OpenBranches::new(
        false,
        false,
        vec![
            TreeNode::Host(HostRef::Local),
            TreeNode::Project(ProjectId::parse("api").unwrap()),
        ],
    )
    .unwrap();
    {
        let opened = open(&dir);
        let layouts = DeviceLayouts::new(Arc::new(opened.store), Arc::new(crate::JsonLayouts));
        futures_block(layouts.save_open_branches(DeviceClass::Desktop, &saved)).unwrap();
    }
    let opened = open(&dir);
    let layouts = DeviceLayouts::new(Arc::new(opened.store), Arc::new(crate::JsonLayouts));
    assert_eq!(
        futures_block(layouts.open_branches(DeviceClass::Desktop)).unwrap(),
        saved
    );
}

#[test]
fn recents_past_the_cap_or_their_bounds_still_read_and_a_note_trims_them() {
    use tauminus_app::recents::{PROJECT_KIND, Recents};
    use tauminus_app::state::{MAX_PATH_BYTES, MAX_RECENTS_PER_KIND};
    use tauminus_domain::ProjectId;

    let dir = Dir::new("recents-over");
    seeded(&dir);
    {
        // Written by hand or by a newer build: one row more than a read allows.
        let conn = raw(&dir);
        for n in 0..=MAX_RECENTS_PER_KIND {
            conn.execute(
                "INSERT INTO recents (kind, item, used_ms) VALUES (?1, ?2, ?3)",
                rusqlite::params![
                    PROJECT_KIND,
                    format!("p{n}"),
                    100 + i64::try_from(n).unwrap()
                ],
            )
            .unwrap();
        }
    }
    {
        // And one item past its bound, newest of all.
        let conn = raw(&dir);
        conn.execute(
            "INSERT INTO recents (kind, item, used_ms) VALUES (?1, ?2, 1000000)",
            rusqlite::params![PROJECT_KIND, "x".repeat(MAX_PATH_BYTES + 1)],
        )
        .unwrap();
    }
    let store: Arc<dyn StateStore> = Arc::new(open(&dir).store);
    let recents = Recents::new(Arc::clone(&store));
    // The read skips the long row and stops at the cap: the newest 50.
    let before = futures_block(recents.projects()).unwrap();
    assert_eq!(before.len(), MAX_RECENTS_PER_KIND);
    assert_eq!(before[0].as_str(), format!("p{MAX_RECENTS_PER_KIND}"));
    futures_block(recents.note_project(&ProjectId::parse("api").unwrap())).unwrap();
    let kept = futures_block(recents.projects()).unwrap();
    assert_eq!(kept.len(), MAX_RECENTS_PER_KIND);
    assert_eq!(kept[0].as_str(), "api");
    // The note trimmed the table back to the cap.
    let rows: i64 = raw(&dir)
        .query_row("SELECT COUNT(*) FROM recents", [], |r| r.get(0))
        .unwrap();
    assert_eq!(usize::try_from(rows).unwrap(), MAX_RECENTS_PER_KIND);
}

#[test]
fn forgetting_a_recent_checks_both_bounds_and_only_removes_that_kind_and_item() {
    use tauminus_app::state::{MAX_ID_BYTES, MAX_PATH_BYTES, RecentRecord};
    let dir = Dir::new("recent-delete");
    let store = open(&dir).store;
    for (kind, item) in [("project", "alpha"), ("project", "beta"), ("host", "alpha")] {
        futures_block(store.push_recent(RecentRecord {
            kind: kind.into(),
            item: item.into(),
            used_ms: 1,
        }))
        .unwrap();
    }
    for (kind, item) in [
        ("x".repeat(MAX_ID_BYTES + 1), "alpha".into()),
        ("project".into(), "x".repeat(MAX_PATH_BYTES + 1)),
    ] {
        assert!(futures_block(store.forget_recent(kind, item)).is_err());
    }
    for _ in 0..2 {
        futures_block(store.forget_recent("project".into(), "alpha".into())).unwrap();
    }
    drop(store);
    let store = open(&dir).store;
    assert_eq!(
        futures_block(store.recents("project".into())).unwrap()[0].item,
        "beta"
    );
    assert_eq!(
        futures_block(store.recents("project".into()))
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        futures_block(store.recents("host".into())).unwrap()[0].item,
        "alpha"
    );
}

fn run_row(id: &str, phase: &str) -> tauminus_app::state::InstallRunRecord {
    let ended = phase == "ended";
    tauminus_app::state::InstallRunRecord {
        id: id.into(),
        host_id: "h1".into(),
        runtime: "tmux".into(),
        account: "deploy (uid 1000)".into(),
        argv: "[\"sudo\",\"-n\",\"true\"]".into(),
        argv_digest: "d".repeat(64),
        binding: Some("b1".into()),
        root: true,
        started_ms: 1_700_000_000_000,
        ended_ms: ended.then_some(1_700_000_000_500),
        phase: phase.into(),
        outcome: ended.then(|| "failed".to_owned()),
        why: None,
        inherits_since_ms: None,
        endpoint: "ops@web.example:22".into(),
        programs: "apt|apt-get|dpkg|/usr/bin/apt-get".into(),
        recovery: String::new(),
        step_token: String::new(),
        step_sent_ms: None,
        dispatched_ms: None,
    }
}

#[test]
fn a_version_4_file_gains_the_install_runs_table_and_keeps_its_data() {
    let dir = Dir::new("v4-to-v5");
    fs::create_dir_all(&dir.0).unwrap();
    {
        let mut conn = Connection::open(dir.db()).unwrap();
        schema::migrate(&mut conn, &schema::MIGRATIONS[..4]).unwrap();
        conn.execute_batch("INSERT INTO workspaces (id, name, position) VALUES ('w1', 'Main', 0);")
            .unwrap();
    }
    let opened = open(&dir);
    let store = opened.store;
    assert_eq!(futures_block(store.workspaces()).unwrap().len(), 1);
    assert_eq!(futures_block(store.open_install_runs()).unwrap().len(), 0);
}

#[test]
fn an_install_run_written_before_a_stop_is_there_when_the_file_is_opened_again() {
    let dir = Dir::new("install-run-reopen");
    {
        let opened = open(&dir);
        futures_block(opened.store.put_install_run(run_row("run-1", "running"))).unwrap();
        futures_block(opened.store.put_install_run(run_row("run-2", "ended"))).unwrap();
    }
    let opened = open(&dir);
    let open_runs = futures_block(opened.store.open_install_runs()).unwrap();
    assert_eq!(open_runs, vec![run_row("run-1", "running")]);
}

#[test]
fn a_row_with_a_phase_the_table_does_not_allow_is_never_written() {
    let dir = Dir::new("install-run-check");
    let opened = open(&dir);
    let mut bad = run_row("run-1", "running");
    bad.phase = "paused".into();
    assert!(futures_block(opened.store.put_install_run(bad)).is_err());
    assert_eq!(
        futures_block(opened.store.open_install_runs())
            .unwrap()
            .len(),
        0
    );
}

#[test]
fn a_version_6_file_gains_inherits_since_ms_and_keeps_its_install_runs() {
    let dir = Dir::new("v6-to-v7");
    fs::create_dir_all(&dir.0).unwrap();
    {
        let mut conn = Connection::open(dir.db()).unwrap();
        schema::migrate(&mut conn, &schema::MIGRATIONS[..6]).unwrap();
        assert_eq!(schema::version(&conn).unwrap(), 6);
        // A row as version 6 wrote it: no column for the inherited time yet.
        conn.execute_batch(
            "INSERT INTO install_runs (id, host_id, runtime, account, argv, argv_digest, binding,
                root, started_ms, ended_ms, phase, outcome, why)
             VALUES ('old', 'h1', 'tmux', 'deploy (uid 1000)', '[]', 'd', 'b1', 1, 1700000000000,
                1700000000500, 'held', 'interrupted', 'cancelled');",
        )
        .unwrap();
    }
    let opened = open(&dir);
    let store = opened.store;
    let rows = futures_block(store.open_install_runs()).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, "old");
    assert_eq!(rows[0].why.as_deref(), Some("cancelled"));
    // The old row reads as having inherited nothing, and a new row can carry a time.
    assert_eq!(rows[0].inherits_since_ms, None);
    let mut retry = run_row("retry", "running");
    retry.inherits_since_ms = Some(1_699_999_000_000);
    futures_block(store.put_install_run(retry.clone())).unwrap();
    let rows = futures_block(store.open_install_runs()).unwrap();
    assert!(rows.contains(&retry));
    drop(store);
    let conn = Connection::open(dir.db()).unwrap();
    assert_eq!(schema::version(&conn).unwrap(), 14);
}

#[test]
fn a_version_7_file_orders_its_open_runs_by_start_and_new_runs_after_them() {
    let dir = Dir::new("v7-to-v8");
    fs::create_dir_all(&dir.0).unwrap();
    {
        let mut conn = Connection::open(dir.db()).unwrap();
        schema::migrate(&mut conn, &schema::MIGRATIONS[..7]).unwrap();
        for (id, started) in [("late", 2_000), ("early", 1_000)] {
            conn.execute(
                "INSERT INTO install_runs (id, host_id, runtime, account, argv, argv_digest,
                    binding, root, started_ms, phase)
                 VALUES (?1, 'h1', 'tmux', 'deploy (uid 1000)', '[]', 'd', 'b1', 1, ?2, 'held')",
                rusqlite::params![id, started],
            )
            .unwrap();
        }
    }
    let opened = open(&dir);
    let store = opened.store;
    // A new run started with an earlier clock still comes after what the file held.
    let mut new = run_row("new", "running");
    new.started_ms = 500;
    futures_block(store.put_install_run(new)).unwrap();
    let ids: Vec<String> = futures_block(store.open_install_runs())
        .unwrap()
        .into_iter()
        .map(|r| r.id)
        .collect();
    assert_eq!(ids, ["early", "late", "new"]);
}

#[test]
fn a_version_8_file_gains_the_endpoint_column_and_old_rows_read_it_empty() {
    let dir = Dir::new("v8-to-v9");
    fs::create_dir_all(&dir.0).unwrap();
    {
        let mut conn = Connection::open(dir.db()).unwrap();
        schema::migrate(&mut conn, &schema::MIGRATIONS[..8]).unwrap();
        conn.execute_batch(
            "INSERT INTO install_runs (id, host_id, runtime, account, argv, argv_digest, binding,
                root, started_ms, phase, seq)
             VALUES ('old', 'h1', 'tmux', 'deploy (uid 1000)', '[]', 'd', 'b1', 1, 1700000000000,
                'running', 1);",
        )
        .unwrap();
    }
    let opened = open(&dir);
    let rows = futures_block(opened.store.open_install_runs()).unwrap();
    assert_eq!(rows[0].endpoint, "");
    let new = run_row("new", "running");
    futures_block(opened.store.put_install_run(new.clone())).unwrap();
    let rows = futures_block(opened.store.open_install_runs()).unwrap();
    assert_eq!(rows[1], new);
}

#[test]
fn a_version_9_file_gains_programs_and_old_rows_read_it_empty() {
    let dir = Dir::new("v9-to-v10");
    fs::create_dir_all(&dir.0).unwrap();
    {
        let mut conn = Connection::open(dir.db()).unwrap();
        schema::migrate(&mut conn, &schema::MIGRATIONS[..9]).unwrap();
        // A row as version 9 wrote it: no column for the programs yet.
        conn.execute_batch(
            "INSERT INTO install_runs (id, host_id, runtime, account, argv, argv_digest, binding,
                root, started_ms, phase, seq, endpoint)
             VALUES ('old', 'h1', 'tmux', 'deploy (uid 1000)', '[]', 'd', 'b1', 1, 1700000000000,
                'held', 1, 'ops@web.example:22');",
        )
        .unwrap();
    }
    let opened = open(&dir);
    let rows = futures_block(opened.store.open_install_runs()).unwrap();
    assert_eq!(rows[0].programs, "");
    // A new row keeps the names and the canonical path it was planned with, across a reopen.
    let mut new = run_row("new", "running");
    new.programs = "dnf|dnf5|rpm|yum|/usr/bin/dnf5".into();
    futures_block(opened.store.put_install_run(new.clone())).unwrap();
    drop(opened);
    let again = open(&dir);
    let rows = futures_block(again.store.open_install_runs()).unwrap();
    assert!(rows.contains(&new));
}

#[test]
fn a_version_10_file_reads_programs_and_gains_no_step() {
    let dir = Dir::new("v10-to-v12");
    fs::create_dir_all(&dir.0).unwrap();
    {
        let mut conn = Connection::open(dir.db()).unwrap();
        schema::migrate(&mut conn, &schema::MIGRATIONS[..10]).unwrap();
        conn.execute_batch(
            "INSERT INTO install_runs (id, host_id, runtime, account, argv, argv_digest, binding,
                root, started_ms, phase, seq, endpoint, programs)
             VALUES ('old', 'h1', 'tmux', 'deploy (uid 1000)', '[]', 'd', 'b1', 1, 1700000000000,
                'held', 1, 'ops@web.example:22', 'dnf|dnf5');",
        )
        .unwrap();
    }
    let opened = open(&dir);
    let rows = futures_block(opened.store.open_install_runs()).unwrap();
    assert_eq!(rows[0].step_token, "");
    assert_eq!(rows[0].step_sent_ms, None);
    assert_eq!(rows[0].dispatched_ms, None);
    let mut new = run_row("new", "held");
    new.step_token = "0123456789abcdef0123456789abcdef".into();
    new.step_sent_ms = Some(1_700_000_000_500);
    new.dispatched_ms = Some(1_700_000_000_900);
    futures_block(opened.store.put_install_run(new.clone())).unwrap();
    drop(opened);
    let again = open(&dir);
    let rows = futures_block(again.store.open_install_runs()).unwrap();
    assert!(rows.contains(&new));
}

#[test]
fn a_version_11_file_drops_the_unmarked_flag_and_keeps_its_rows() {
    let dir = Dir::new("v11-to-v12");
    fs::create_dir_all(&dir.0).unwrap();
    {
        let mut conn = Connection::open(dir.db()).unwrap();
        schema::migrate(&mut conn, &schema::MIGRATIONS[..11]).unwrap();
        conn.execute_batch(
            "INSERT INTO install_runs (id, host_id, runtime, account, argv, argv_digest, binding,
                root, started_ms, phase, seq, endpoint, programs, unmarked)
             VALUES ('old', 'h1', 'tmux', 'deploy (uid 1000)', '[]', 'd', 'b1', 1, 1700000000000,
                'held', 1, 'ops@web.example:22', 'dnf|dnf5', 1);",
        )
        .unwrap();
    }
    let opened = open(&dir);
    let rows = futures_block(opened.store.open_install_runs()).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].programs, "dnf|dnf5");
    assert_eq!(rows[0].step_token, "");
    // A token that is not 32 lowercase hex digits is damage, not a step to search for.
    let mut bad = run_row("bad", "held");
    bad.step_token = "XYZ".into();
    assert!(futures_block(opened.store.put_install_run(bad)).is_err());
}

#[test]
fn a_version_13_file_swaps_elevate_for_recovery_and_old_rows_read_it_empty() {
    let dir = Dir::new("v13-to-v14");
    fs::create_dir_all(&dir.0).unwrap();
    {
        let mut conn = Connection::open(dir.db()).unwrap();
        schema::migrate(&mut conn, &schema::MIGRATIONS[..13]).unwrap();
        conn.execute_batch(
            "INSERT INTO install_runs (id, host_id, runtime, account, argv, argv_digest, binding,
                root, started_ms, phase, seq, endpoint, programs, step_token, elevate)
             VALUES ('old', 'h1', 'tmux', 'deploy (uid 1000)', '[]', 'd', 'b1', 1, 1700000000000,
                'held', 1, 'ops@web.example:22', 'dnf|dnf5', '0123456789abcdef0123456789abcdef',
                '/usr/bin/sudo|/usr/bin/env');",
        )
        .unwrap();
    }
    let opened = open(&dir);
    let rows = futures_block(opened.store.open_install_runs()).unwrap();
    assert_eq!(rows[0].recovery, "");
    assert_eq!(rows[0].step_token, "0123456789abcdef0123456789abcdef");
    let mut new = run_row("new", "held");
    new.recovery = "sudo=/usr/bin/sudo|sh=/bin/bash|ps=/usr/bin/ps|awk=/usr/bin/awk|id=/usr/bin/id|sleep=/bin/sleep".into();
    futures_block(opened.store.put_install_run(new.clone())).unwrap();
    drop(opened);
    let again = open(&dir);
    let rows = futures_block(again.store.open_install_runs()).unwrap();
    assert!(rows.contains(&new));
}

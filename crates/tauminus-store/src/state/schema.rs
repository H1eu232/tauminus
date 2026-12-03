// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The `state.db` schema and its forward-only migrations.

use rusqlite::{Connection, TransactionBehavior};

/// One entry per schema version. `user_version` holds how many have run.
/// Migrations only append: an entry is never edited once shipped.
pub(super) const MIGRATIONS: &[&str] = &[V1, V2, V3, V4];

const V1: &str = "
CREATE TABLE workspaces (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    position INTEGER NOT NULL,
    active_tab TEXT
) WITHOUT ROWID;

CREATE TABLE tabs (
    id TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    position INTEGER NOT NULL,
    host_id TEXT,
    project_id TEXT,
    folder TEXT,
    title TEXT NOT NULL,
    session_id TEXT
) WITHOUT ROWID;
CREATE INDEX tabs_by_workspace ON tabs (workspace_id, position, id);

CREATE TABLE pane_trees (
    tab_id TEXT PRIMARY KEY REFERENCES tabs(id) ON DELETE CASCADE,
    tree TEXT NOT NULL
) WITHOUT ROWID;

CREATE TABLE device_layouts (
    class TEXT PRIMARY KEY CHECK (class IN ('desktop', 'phone')),
    layout TEXT NOT NULL
) WITHOUT ROWID;

CREATE TABLE device_settings (
    id TEXT PRIMARY KEY,
    value TEXT NOT NULL
) WITHOUT ROWID;

CREATE TABLE sessions (
    id TEXT PRIMARY KEY,
    host_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    status TEXT,
    created_ms INTEGER NOT NULL,
    updated_ms INTEGER NOT NULL
) WITHOUT ROWID;

CREATE TABLE seen_marks (
    session_id TEXT PRIMARY KEY,
    seq INTEGER NOT NULL
) WITHOUT ROWID;

CREATE TABLE mappings (
    session_id TEXT PRIMARY KEY,
    project_id TEXT NOT NULL
) WITHOUT ROWID;

CREATE TABLE inventory_cache (
    host_id TEXT PRIMARY KEY,
    payload TEXT NOT NULL,
    fetched_ms INTEGER NOT NULL
) WITHOUT ROWID;

CREATE TABLE recents (
    kind TEXT NOT NULL,
    item TEXT NOT NULL,
    used_ms INTEGER NOT NULL,
    PRIMARY KEY (kind, item)
) WITHOUT ROWID;
CREATE INDEX recents_by_time ON recents (kind, used_ms DESC, item);
";

/// The tab selected in each project of a workspace. A row goes with its
/// workspace and with its tab; the adapter removes one whose tab moves to
/// another project.
const V2: &str = "
CREATE TABLE project_selections (
    workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    project_id TEXT NOT NULL,
    tab_id TEXT NOT NULL REFERENCES tabs(id) ON DELETE CASCADE,
    PRIMARY KEY (workspace_id, project_id)
) WITHOUT ROWID;
CREATE INDEX project_selections_by_tab ON project_selections (tab_id);
";

/// What a tab shows: terminal, agent, preview or diff. Every tab before
/// this step was a terminal. One opened outside any project now belongs to
/// the Home project on This computer, where the app places such a tab; one
/// with a project keeps it and its host. A row written later without a
/// project or a kind fails to load.
const V3: &str = "
ALTER TABLE tabs ADD COLUMN kind TEXT;
UPDATE tabs SET kind = 'terminal', project_id = 'home', host_id = NULL
    WHERE project_id IS NULL;
UPDATE tabs SET kind = 'terminal' WHERE kind IS NULL;
";

/// A tab's title is now the name the user gave it, empty while it has none.
/// Before this step no tab could be renamed: every title was the label of
/// what ran in the tab when it was saved ("Terminal", a host's label then, a
/// serial port, "Saved host"), so none is a name the user gave. Kept, such a
/// label would pin the tab's name and hide the titles its programs set.
const V4: &str = "
UPDATE tabs SET title = '';
";

/// The largest file the store lets SQLite grow to. The bounds of ADR 0042 and
/// this port put the worst case near 250 MiB (2 000 tabs of 64 KiB pane trees
/// and their fields, 64 MiB of inventory cache, settings, sessions, marks);
/// twice that leaves room for free pages and indexes.
pub(super) const MAX_DB_BYTES: i64 = 512 * 1024 * 1024;

/// The version `MIGRATIONS` brings a file to.
pub(super) fn latest() -> i64 {
    i64::try_from(MIGRATIONS.len()).unwrap_or(i64::MAX)
}

/// The file's schema version.
pub(super) fn version(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row("PRAGMA user_version", [], |row| row.get(0))
}

/// Runs the steps after the file's version, all in one transaction that
/// also sets `user_version`. A failure rolls everything back, so the file
/// keeps its old version and tables. O(size of the steps).
///
/// A version above the steps is the caller's to refuse; here it runs nothing.
pub(super) fn migrate(conn: &mut Connection, steps: &[&str]) -> rusqlite::Result<()> {
    let target = i64::try_from(steps.len()).unwrap_or(i64::MAX);
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let current = version(&tx)?;
    if current >= target {
        return Ok(());
    }
    let from = usize::try_from(current.max(0)).unwrap_or(0);
    for step in &steps[from..] {
        tx.execute_batch(step)?;
    }
    tx.pragma_update(None, "user_version", target)?;
    tx.commit()
}

/// A schema object as `sqlite_master` lists it: type, name and the SQL.
pub(super) type Object = (String, String, Option<String>);

/// Every object the store or a user made, in name order, without SQLite's
/// own `sqlite_`-prefixed ones (`sqlite_stat1` after `ANALYZE` or
/// `PRAGMA optimize`, `sqlite_sequence`, automatic indexes). The prefix is
/// compared literally; in LIKE the underscore matches any character.
/// O(objects).
pub(super) fn objects(conn: &Connection) -> rusqlite::Result<Vec<Object>> {
    let mut statement = conn.prepare(
        "SELECT type, name, sql FROM sqlite_master
         WHERE substr(name, 1, 7) <> 'sqlite_' ORDER BY type, name",
    )?;
    let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
    rows.collect()
}

/// The objects `steps` create, built on an in-memory database.
fn built(steps: &[&str]) -> Vec<Object> {
    let built = Connection::open_in_memory().and_then(|mut conn| {
        migrate(&mut conn, steps)?;
        objects(&conn)
    });
    built.unwrap_or_default()
}

/// The objects the migrations create, built once.
fn expected() -> &'static [Object] {
    static EXPECTED: std::sync::OnceLock<Vec<Object>> = std::sync::OnceLock::new();
    EXPECTED.get_or_init(|| built(MIGRATIONS))
}

/// A file at the latest version must hold exactly the objects the migrations
/// create: no view, no trigger, no extra table or index, and the same SQL.
/// A file from an attacker or another program fails here. Returns what
/// differs, or `None`. O(objects).
pub(super) fn verify(conn: &Connection) -> rusqlite::Result<Option<String>> {
    Ok(differs(&objects(conn)?, expected()))
}

/// A file at an older version must hold exactly what the first `version` of
/// `steps` create before the rest run on it: a step that changes a table
/// would otherwise fail on a file that lacks it, and report a failed
/// migration where the file is foreign. Builds that schema once per
/// upgrade. O(objects + size of the steps).
pub(super) fn verify_before(
    conn: &Connection,
    steps: &[&str],
    version: usize,
) -> rusqlite::Result<Option<String>> {
    let expected = built(&steps[..version.min(steps.len())]);
    Ok(differs(&objects(conn)?, &expected))
}

fn differs(found: &[Object], expected: &[Object]) -> Option<String> {
    if found == expected {
        return None;
    }
    let unknown = found.iter().find(|object| !expected.contains(object));
    let missing = expected.iter().find(|object| !found.contains(object));
    Some(match (unknown, missing) {
        (Some((kind, name, _)), _) => format!("unexpected {kind} {name} in the schema"),
        (None, Some((kind, name, _))) => format!("the schema lacks {kind} {name}"),
        (None, None) => "the schema differs".to_string(),
    })
}

/// A file at version 0 that already holds objects was not made by this
/// store.
pub(super) fn foreign(conn: &Connection) -> rusqlite::Result<bool> {
    let user_objects: i64 = conn.query_row(
        // The reserved prefix is matched literally: in LIKE the underscore
        // matches any character, so a table named `sqlitedata` would pass
        // as one of SQLite's own.
        "SELECT COUNT(*) FROM sqlite_master WHERE substr(name, 1, 7) <> 'sqlite_'",
        [],
        |row| row.get(0),
    )?;
    Ok(user_objects > 0)
}

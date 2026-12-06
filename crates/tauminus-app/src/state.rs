// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The port for `state.db`: workspaces, tabs, pane trees, the device layout,
//! device settings, session records, seen marks, confirmed mappings, the
//! inventory cache and recents (ADR 0042).
//!
//! The file holds device state only and never syncs. One writer owns it: the
//! adapter applies calls in the order they were made, so two writes to one
//! key end with the later call's value, and a call that reads then writes
//! (`note_seen`, `push_recent`) is one step, never a lost update.
//!
//! Every method starts its work when it is called, not when the returned
//! future is first polled. Futures that were created in some order therefore
//! apply in that order whichever one is awaited first.
//!
//! Pane trees, layouts, settings values and the inventory cache are opaque
//! text here. Checking their fields and repairing a layout belongs to the
//! restore path that reads them back; the store only bounds their size, so an
//! empty pane tree or layout is accepted, and `active_tab` may name a tab that
//! does not exist. Ids are refused when empty, whitespace only, holding a NUL
//! character, or over `MAX_ID_BYTES`.
//!
//! Complexity: a read or write by key is O(log n) in the rows of its table.
//! A write that adds a row to a capped table also counts that table, which
//! costs O(cap) with the cap at most 10 000. A list load is O(rows returned).
//! A workspace delete costs O(log n + tabs it owned).

use crate::ports::BoxFuture;

#[cfg(any(test, feature = "testing"))]
pub mod contract;
#[cfg(any(test, feature = "testing"))]
mod memory;
#[cfg(any(test, feature = "testing"))]
pub use memory::MemoryStateStore;

/// Named workspaces a device keeps (ADR 0042).
pub const MAX_WORKSPACES: usize = 50;
/// Tab rows available for snapshots, leaving room for a full active workspace.
pub const MAX_NAMED_TABS: usize = MAX_TABS - tauminus_domain::workspace::MAX_PANES;
/// Tabs in all workspaces.
pub const MAX_TABS: usize = 2_000;
/// Bytes of one pane tree.
pub const MAX_PANE_TREE_BYTES: usize = 64 * 1024;
/// Bytes of one device layout.
pub const MAX_LAYOUT_BYTES: usize = 64 * 1024;
/// Bytes of an id (workspace, tab, host, project, session, setting).
pub const MAX_ID_BYTES: usize = 256;
/// Bytes of a name, title, kind or status.
pub const MAX_NAME_BYTES: usize = 1024;
/// Bytes of a folder path (spec: a path up to 4 KiB).
pub const MAX_PATH_BYTES: usize = 4 * 1024;
/// Device settings in all.
pub const MAX_SETTINGS: usize = 1_000;
/// Bytes of one device setting value.
pub const MAX_SETTING_BYTES: usize = 16 * 1024;
/// Session records in all.
pub const MAX_SESSIONS: usize = 2_000;
/// Seen marks in all.
pub const MAX_SEEN_MARKS: usize = 10_000;
/// Confirmed session-to-project mappings in all.
pub const MAX_MAPPINGS: usize = 10_000;
/// Rows of the inventory cache: per host one preflight row and one session
/// row (key prefix [`SESSION_ROWS`]). With the two byte limits below the
/// cache takes at most 2 000 x (32 KiB + 256 KiB) = 576 MiB, and far less in
/// practice: a session row of a host with a few dozen sessions is a few KiB.
pub const MAX_INVENTORY_HOSTS: usize = 4_000;
/// Bytes of one cached preflight inventory.
pub const MAX_INVENTORY_BYTES: usize = 32 * 1024;
/// Key prefix of the rows that hold a host's discovered sessions.
pub const SESSION_ROWS: &str = "sessions:";
/// Bytes of one session row. A session with ten windows is about 4 KiB.
pub const MAX_SESSION_ROW_BYTES: usize = 256 * 1024;
/// Install runs kept in all (ADR 0042 amendment). A write over the cap drops the oldest ended
/// rows; a row that is still open is never dropped.
pub const MAX_INSTALL_RUNS: usize = 200;
/// Bytes of the argv of one install run, as the JSON the row holds.
pub const MAX_INSTALL_ARGV_BYTES: usize = 16 * 1024;
/// Recents kept per kind; the oldest drop first.
pub const MAX_RECENTS_PER_KIND: usize = 50;
/// Distinct recents kinds.
pub const MAX_RECENT_KINDS: usize = 32;

/// Why a state call failed.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum StateError {
    /// The file was written by a newer build. It was left as it is, not
    /// opened for writing, and no state is read or saved until a build that
    /// reads `found` is installed or the user starts empty.
    #[error(
        "the workspace file was written by a newer version of Tauminus (schema {found}, this build reads up to {supported})"
    )]
    NewerVersion { found: i64, supported: i64 },
    /// A bound from ADR 0042 would be exceeded; nothing was written.
    #[error("{what} is over its limit of {max}")]
    Limit { what: &'static str, max: usize },
    /// A field is empty where it must not be, or too long.
    #[error("invalid {what}: {why}")]
    Invalid {
        what: &'static str,
        why: &'static str,
    },
    /// The row a record belongs to does not exist.
    #[error("no such {0}")]
    Missing(&'static str),
    /// A migration failed on a file that is still healthy. The file stays in
    /// place, unchanged, and the next start retries.
    #[error("the workspace file could not be upgraded and was left as it was: {0}")]
    Migration(String),
    /// The file is busy, locked, read-only, or the disk is full. Nothing is
    /// quarantined; trying again later works.
    #[error("the workspace file is unavailable: {0}")]
    Unavailable(String),
    /// The file is damaged.
    #[error("the workspace file is damaged: {0}")]
    Corrupt(String),
    /// A damaged file could not be moved aside. The store stays closed and
    /// nothing was deleted.
    #[error("the damaged workspace file could not be set aside: {0}")]
    Quarantine(String),
    /// Any other database failure.
    #[error("the workspace file: {0}")]
    Database(String),
    /// The store's writer is gone.
    #[error("the workspace store is closed")]
    Closed,
    /// A file is over the size the store reads or copies at startup. It was
    /// left as it is, unread; starting empty sets it aside by renaming it.
    #[error("{file} is {bytes} bytes, over the limit of {max}")]
    TooLarge { file: String, bytes: u64, max: u64 },
    /// Another window or process has the workspace file open.
    #[error("the workspace file is open in another window")]
    InUse,
    /// The writer's queue is full; nothing was queued. Try again.
    #[error("the workspace store is busy")]
    Busy,
}

/// A named workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceRecord {
    pub id: String,
    pub name: String,
    pub position: u32,
    pub active_tab: Option<String>,
}

/// A tab. It stores the host's id and the project, never an endpoint, a jump
/// host or a proxy command: a connection is read from `hosts.json` when the
/// tab opens (ADR 0042).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabRecord {
    pub id: String,
    pub workspace_id: String,
    pub position: u32,
    /// A saved host's id; `None` for This computer.
    pub host_id: Option<String>,
    /// Every tab the app writes has a project and a kind. A row without
    /// them, or with values the app does not know, fails to load.
    pub project_id: Option<String>,
    pub kind: Option<String>,
    pub folder: Option<String>,
    /// The name the user gave the tab; empty while it has none.
    pub title: String,
    pub session_id: Option<String>,
}

/// The tab selected in one project of a workspace. The tab belongs to that
/// workspace and to that project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectSelectionRecord {
    pub project_id: String,
    pub tab_id: String,
}

/// One workspace with everything it owns, written as one step: its row, its
/// tabs, their pane trees by tab id, and the tab selected in each project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceSet {
    pub workspace: WorkspaceRecord,
    pub tabs: Vec<TabRecord>,
    pub pane_trees: Vec<(String, String)>,
    pub selections: Vec<ProjectSelectionRecord>,
}

/// The class a layout is stored for, so desktop sizes never reach a phone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DeviceClass {
    Desktop,
    Phone,
}

impl DeviceClass {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Desktop => "desktop",
            Self::Phone => "phone",
        }
    }
}

/// A session this device holds a record of. It lives as long as a tab or an
/// Agents row refers to it (ADR 0042).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRecord {
    pub id: String,
    pub host_id: String,
    pub kind: String,
    /// Last known status, as text the status layer wrote.
    pub status: Option<String>,
    pub created_ms: i64,
    pub updated_ms: i64,
}

/// The inventory last fetched from a host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InventoryCacheRecord {
    pub payload: String,
    pub fetched_ms: i64,
}

/// One install the user confirmed on a host (ADR 0042 amendment, ADR 0043): written before the
/// first command, updated when the run is held or ends. It holds no log text and never syncs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallRunRecord {
    pub id: String,
    pub host_id: String,
    pub runtime: String,
    /// The effective user the commands ran as.
    pub account: String,
    /// The ordered argv list as the dialog showed it, as JSON.
    pub argv: String,
    pub argv_digest: String,
    /// The endpoint identity the run was claimed under; a later check must read this one.
    pub binding: Option<String>,
    /// `user@host:port` of that endpoint, for the panel. Empty for This computer.
    pub endpoint: String,
    /// The names and the canonical path of the manager the plan ran, joined by `|`.
    pub programs: String,
    /// What the stop check of the run goes by, as text: `sudo` and the absolute path of each
    /// program the check runs. Empty for a row from before it was kept.
    pub recovery: String,
    /// The token of the step the run recorded as possibly running: carried in that step's command
    /// line, so a restart finds the step in the process list. Empty before any step.
    pub step_token: String,
    /// When the record of that step was acknowledged, before the step was sent.
    pub step_sent_ms: Option<i64>,
    /// When the step was seen to start (its marker arrived).
    pub dispatched_ms: Option<i64>,
    /// The installer ran as root or through `sudo`, so a check must see root's processes.
    pub root: bool,
    pub started_ms: i64,
    pub ended_ms: Option<i64>,
    /// `running`, `held` (interrupted, the installer not yet known to be gone) or `ended`.
    pub phase: String,
    /// `succeeded`, `failed` or `interrupted`; set when the phase is `ended`, and for a `held`
    /// run whose installer is gone but whose host has not been checked since (it stays open).
    pub outcome: Option<String>,
    /// Why the run was interrupted, as a closed code, for a `held` run with an outcome.
    pub why: Option<String>,
    /// When the interruption this run inherited started, if it was started while an earlier
    /// interrupted run still awaited a check of its host. While such a run is open or awaits a
    /// check, the host is unknown since this time, not since the run's own start.
    pub inherits_since_ms: Option<i64>,
}

/// One recent item of a kind (hosts, folders, commands).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentRecord {
    pub kind: String,
    pub item: String,
    pub used_ms: i64,
}

/// What the user is told after a quarantine: the folder and the preserved
/// names. The notice stays pending, at each window, until it is dismissed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuarantineNotice {
    pub folder: String,
    pub files: Vec<String>,
}

/// The device state store. See the module docs for ordering and cost.
pub trait StateStore: Send + Sync + 'static {
    // At most `MAX_WORKSPACES` named rows, plus the current workspace.
    /// Adds or replaces a workspace by id.
    fn put_workspace(&self, workspace: WorkspaceRecord) -> BoxFuture<'_, Result<(), StateError>>;
    /// In position order, then id.
    fn workspaces(&self) -> BoxFuture<'_, Result<Vec<WorkspaceRecord>, StateError>>;
    /// Removes a workspace with its tabs and their pane trees. True when it existed.
    fn delete_workspace(&self, id: String) -> BoxFuture<'_, Result<bool, StateError>>;

    // Tabs. At most `MAX_TABS` in all.
    /// Adds or replaces a tab by id. The workspace must exist.
    fn put_tab(&self, tab: TabRecord) -> BoxFuture<'_, Result<(), StateError>>;
    /// One workspace's tabs, in position order, then id.
    fn tabs(&self, workspace_id: String) -> BoxFuture<'_, Result<Vec<TabRecord>, StateError>>;
    /// Every tab, by workspace id, position, id. A file that holds more than
    /// `MAX_TABS` is refused with `Limit`, so the restore path sees a bounded
    /// list (ADR 0042).
    fn all_tabs(&self) -> BoxFuture<'_, Result<Vec<TabRecord>, StateError>>;
    /// Replaces one workspace in a single transaction: the workspace row, all
    /// its tabs (the old ones are removed), the pane trees given by tab id
    /// and the tab selected in each project (the old selections are
    /// removed). All or nothing. Every tab must carry `workspace.id`, tab ids
    /// must be unique and not used by another workspace, a tree must name one
    /// of the tabs, and a selection must name a tab of its project. A restore
    /// or a layout save is this one call, not one per tab.
    fn save_workspace(&self, set: WorkspaceSet) -> BoxFuture<'_, Result<(), StateError>>;
    /// Appends a new named snapshot atomically. Rejects duplicate names and IDs,
    /// and reserves enough tab rows for a full current layout.
    fn create_named_workspace(&self, set: WorkspaceSet) -> BoxFuture<'_, Result<(), StateError>>;
    /// [`save_workspace`](Self::save_workspace) with no project selections.
    fn replace_workspace(
        &self,
        workspace: WorkspaceRecord,
        tabs: Vec<TabRecord>,
        pane_trees: Vec<(String, String)>,
    ) -> BoxFuture<'_, Result<(), StateError>> {
        self.save_workspace(WorkspaceSet {
            workspace,
            tabs,
            pane_trees,
            selections: Vec::new(),
        })
    }
    /// The tab selected in each project of a workspace, in project id order.
    fn project_selections(
        &self,
        workspace_id: String,
    ) -> BoxFuture<'_, Result<Vec<ProjectSelectionRecord>, StateError>>;
    /// Adds new workspaces and one device setting (an import's marker) in a
    /// single transaction. All or nothing. The marker must not exist yet: it
    /// is checked in the same transaction, so of two overlapping imports
    /// only one commits. Each workspace id and tab id must be new, and the
    /// bounds hold for the store as a whole afterwards.
    fn import_workspaces(
        &self,
        sets: Vec<WorkspaceSet>,
        marker: (String, String),
    ) -> BoxFuture<'_, Result<(), StateError>>;
    /// Removes a tab and its pane tree. True when it existed.
    fn delete_tab(&self, id: String) -> BoxFuture<'_, Result<bool, StateError>>;

    // Pane trees, one per tab, at most `MAX_PANE_TREE_BYTES`.
    /// Sets a tab's pane tree. The tab must exist.
    fn put_pane_tree(&self, tab_id: String, tree: String) -> BoxFuture<'_, Result<(), StateError>>;
    fn pane_tree(&self, tab_id: String) -> BoxFuture<'_, Result<Option<String>, StateError>>;

    // Device layouts, one per class, at most `MAX_LAYOUT_BYTES`.
    fn put_layout(
        &self,
        class: DeviceClass,
        layout: String,
    ) -> BoxFuture<'_, Result<(), StateError>>;
    fn layout(&self, class: DeviceClass) -> BoxFuture<'_, Result<Option<String>, StateError>>;

    // Device settings, by setting id. At most `MAX_SETTINGS`.
    fn put_setting(&self, id: String, value: String) -> BoxFuture<'_, Result<(), StateError>>;
    fn setting(&self, id: String) -> BoxFuture<'_, Result<Option<String>, StateError>>;
    /// Writes `value` only if the setting holds exactly `expected` now
    /// (`None`: it is absent), in one step with the comparison: a compare and
    /// set. `true` when it wrote. Callers that read a value and write one
    /// derived from it use it, so a change made in between is never lost.
    fn swap_setting(
        &self,
        id: String,
        expected: Option<String>,
        value: String,
    ) -> BoxFuture<'_, Result<bool, StateError>>;
    /// In id order.
    fn settings(&self) -> BoxFuture<'_, Result<Vec<(String, String)>, StateError>>;
    fn delete_setting(&self, id: String) -> BoxFuture<'_, Result<bool, StateError>>;
    /// A barrier: when it returns `Ok`, every write that was queued before
    /// it is on disk and survives a power loss. Ordinary writes are atomic
    /// but may be lost with the last moments before a power loss. Callers
    /// that delete the only other copy of a value (the settings migration)
    /// call it first. Queued behind earlier writes like any call.
    fn make_durable(&self) -> BoxFuture<'_, Result<(), StateError>>;

    // Session records. At most `MAX_SESSIONS`.
    fn put_session(&self, session: SessionRecord) -> BoxFuture<'_, Result<(), StateError>>;
    fn session(&self, id: String) -> BoxFuture<'_, Result<Option<SessionRecord>, StateError>>;
    /// In id order.
    fn sessions(&self) -> BoxFuture<'_, Result<Vec<SessionRecord>, StateError>>;
    fn delete_session(&self, id: String) -> BoxFuture<'_, Result<bool, StateError>>;

    // Seen marks: the last result sequence seen per session on this device.
    /// Raises the mark to `seq` when `seq` is higher and returns the mark
    /// now stored. A mark never decreases. At most `MAX_SEEN_MARKS`.
    fn note_seen(&self, session_id: String, seq: u64) -> BoxFuture<'_, Result<u64, StateError>>;
    fn seen(&self, session_id: String) -> BoxFuture<'_, Result<Option<u64>, StateError>>;
    fn forget_seen(&self, session_id: String) -> BoxFuture<'_, Result<bool, StateError>>;

    // Confirmed session-to-project mappings. At most `MAX_MAPPINGS`.
    fn put_mapping(
        &self,
        session_id: String,
        project_id: String,
    ) -> BoxFuture<'_, Result<(), StateError>>;
    fn mapping(&self, session_id: String) -> BoxFuture<'_, Result<Option<String>, StateError>>;
    /// In session id order.
    fn mappings(&self) -> BoxFuture<'_, Result<Vec<(String, String)>, StateError>>;
    fn delete_mapping(&self, session_id: String) -> BoxFuture<'_, Result<bool, StateError>>;

    // Inventory cache, one entry per host. At most `MAX_INVENTORY_HOSTS`.
    fn put_inventory(
        &self,
        host_id: String,
        entry: InventoryCacheRecord,
    ) -> BoxFuture<'_, Result<(), StateError>>;
    fn inventory(
        &self,
        host_id: String,
    ) -> BoxFuture<'_, Result<Option<InventoryCacheRecord>, StateError>>;
    fn delete_inventory(&self, host_id: String) -> BoxFuture<'_, Result<bool, StateError>>;

    // Install runs. At most `MAX_INSTALL_RUNS`; see `InstallRunRecord`.
    /// Adds or replaces a run by id. A write over the cap drops the oldest ended rows.
    fn put_install_run(&self, run: InstallRunRecord) -> BoxFuture<'_, Result<(), StateError>>;
    /// Adds or replaces several runs in one transaction: all of them or none. A new run's first
    /// write and the close of the run it supersedes are one call, so a stop between them cannot
    /// lose the older interruption or resurrect a closed one.
    fn put_install_runs(
        &self,
        runs: Vec<InstallRunRecord>,
    ) -> BoxFuture<'_, Result<(), StateError>>;
    /// Every run whose phase is not `ended`, in the order they were first written (never by the clock). A start reads this to recover.
    fn open_install_runs(&self) -> BoxFuture<'_, Result<Vec<InstallRunRecord>, StateError>>;
    /// Removes every run of a host. Returns how many rows went.
    fn delete_install_runs(&self, host_id: String) -> BoxFuture<'_, Result<usize, StateError>>;

    // Recents. Pushing an item that is already there moves it to the front
    // with the new time; a kind keeps `MAX_RECENTS_PER_KIND` items.
    fn push_recent(&self, recent: RecentRecord) -> BoxFuture<'_, Result<(), StateError>>;
    /// Forgets a single entry, including when it is already absent.
    fn forget_recent(&self, kind: String, item: String) -> BoxFuture<'_, Result<(), StateError>>;
    /// Newest first, then item.
    fn recents(&self, kind: String) -> BoxFuture<'_, Result<Vec<RecentRecord>, StateError>>;

    // The quarantine notice.
    /// The notice a finished quarantine left. It is returned each time until
    /// [`dismiss_notice`](Self::dismiss_notice).
    fn pending_notice(&self) -> BoxFuture<'_, Result<Option<QuarantineNotice>, StateError>>;
    /// Clears the notice and ends the quarantine record. Does nothing when
    /// none is pending.
    fn dismiss_notice(&self) -> BoxFuture<'_, Result<(), StateError>>;
}

// Checks shared by every implementation, so a fake and an adapter refuse the
// same input. Each is O(length of the field).

fn text(what: &'static str, value: &str, max: usize) -> Result<(), StateError> {
    if value.len() > max {
        return Err(StateError::Limit { what, max });
    }
    Ok(())
}

fn id(what: &'static str, value: &str) -> Result<(), StateError> {
    if value.trim().is_empty() {
        return Err(StateError::Invalid {
            what,
            why: "it is empty or only whitespace",
        });
    }
    if value.contains('\0') {
        return Err(StateError::Invalid {
            what,
            why: "it holds a NUL character",
        });
    }
    text(what, value, MAX_ID_BYTES)
}

fn opt_text(what: &'static str, value: Option<&str>, max: usize) -> Result<(), StateError> {
    value.map_or(Ok(()), |v| text(what, v, max))
}

fn opt_id(what: &'static str, value: Option<&str>) -> Result<(), StateError> {
    value.map_or(Ok(()), |v| id(what, v))
}

/// Checks a key given to a read or a delete: only its length, so a lookup of
/// a key nothing was stored under is `None`, not an error.
///
/// # Errors
/// Over [`MAX_ID_BYTES`].
pub fn check_lookup(what: &'static str, value: &str) -> Result<(), StateError> {
    text(what, value, MAX_ID_BYTES)
}

/// Checks both parts of a recent-item lookup before it is queued.
///
/// # Errors
/// Either part exceeds its stored byte limit.
pub fn check_recent_lookup(kind: &str, item: &str) -> Result<(), StateError> {
    check_lookup("recent kind", kind)?;
    text("recent item", item, MAX_PATH_BYTES)
}

/// Checks a key of a keyed table: not empty, at most [`MAX_ID_BYTES`].
///
/// # Errors
/// Empty or over [`MAX_ID_BYTES`].
pub fn check_key(what: &'static str, value: &str) -> Result<(), StateError> {
    id(what, value)
}

impl WorkspaceRecord {
    /// # Errors
    /// An empty or oversized field.
    pub fn check(&self) -> Result<(), StateError> {
        id("workspace id", &self.id)?;
        text("workspace name", &self.name, MAX_NAME_BYTES)?;
        opt_id("active tab id", self.active_tab.as_deref())
    }
}

impl TabRecord {
    /// # Errors
    /// An empty or oversized field.
    pub fn check(&self) -> Result<(), StateError> {
        id("tab id", &self.id)?;
        id("workspace id", &self.workspace_id)?;
        opt_id("host id", self.host_id.as_deref())?;
        opt_id("project id", self.project_id.as_deref())?;
        opt_id("tab kind", self.kind.as_deref())?;
        opt_id("session id", self.session_id.as_deref())?;
        if let Some(folder) = &self.folder {
            text("folder", folder, MAX_PATH_BYTES)?;
        }
        text("tab title", &self.title, MAX_NAME_BYTES)
    }
}

impl SessionRecord {
    /// # Errors
    /// An empty or oversized field.
    pub fn check(&self) -> Result<(), StateError> {
        id("session id", &self.id)?;
        id("host id", &self.host_id)?;
        id("session kind", &self.kind)?;
        if let Some(status) = &self.status {
            text("session status", status, MAX_NAME_BYTES)?;
        }
        Ok(())
    }
}

impl RecentRecord {
    /// # Errors
    /// An empty or oversized field.
    pub fn check(&self) -> Result<(), StateError> {
        id("recent kind", &self.kind)?;
        if self.item.is_empty() {
            return Err(StateError::Invalid {
                what: "recent item",
                why: "it is empty",
            });
        }
        text("recent item", &self.item, MAX_PATH_BYTES)
    }
}

/// Checks what [`StateStore::save_workspace`] takes, before anything is
/// written: [`check_replacement`], then that each project has at most one
/// selection and that it names a tab of the set that belongs to the project.
/// O(t + s).
///
/// # Errors
/// The first problem found.
pub fn check_set(set: &WorkspaceSet) -> Result<(), StateError> {
    check_replacement(&set.workspace, &set.tabs, &set.pane_trees)?;
    let project_of: std::collections::HashMap<&str, Option<&str>> = set
        .tabs
        .iter()
        .map(|t| (t.id.as_str(), t.project_id.as_deref()))
        .collect();
    let mut projects = std::collections::HashSet::with_capacity(set.selections.len());
    for selection in &set.selections {
        id("project id", &selection.project_id)?;
        id("tab id", &selection.tab_id)?;
        if !projects.insert(selection.project_id.as_str()) {
            return Err(StateError::Invalid {
                what: "project selection",
                why: "a project has two",
            });
        }
        match project_of.get(selection.tab_id.as_str()) {
            None => return Err(StateError::Missing("tab")),
            Some(project) if *project != Some(selection.project_id.as_str()) => {
                return Err(StateError::Invalid {
                    what: "project selection",
                    why: "its tab belongs to another project",
                });
            }
            Some(_) => {}
        }
    }
    Ok(())
}

/// Checks what [`StateStore::import_workspaces`] takes: each set, that no
/// workspace or tab id appears twice across them, and the marker setting.
/// O(total tabs + selections).
///
/// # Errors
/// The first problem found.
pub fn check_import(sets: &[WorkspaceSet], marker: &(String, String)) -> Result<(), StateError> {
    if sets.len() > MAX_WORKSPACES {
        return Err(StateError::Limit {
            what: "workspaces",
            max: MAX_WORKSPACES,
        });
    }
    let mut workspaces = std::collections::HashSet::with_capacity(sets.len());
    let mut tabs = std::collections::HashSet::new();
    for set in sets {
        check_set(set)?;
        if !workspaces.insert(set.workspace.id.as_str()) {
            return Err(StateError::Invalid {
                what: "workspace id",
                why: "it appears twice",
            });
        }
        for tab in &set.tabs {
            if !tabs.insert(tab.id.as_str()) {
                return Err(StateError::Invalid {
                    what: "tab id",
                    why: "it appears twice",
                });
            }
        }
    }
    if tabs.len() > MAX_TABS {
        return Err(StateError::Limit {
            what: "tabs",
            max: MAX_TABS,
        });
    }
    check_setting(&marker.0, &marker.1)
}

/// Checks what [`StateStore::replace_workspace`] takes, before anything is
/// written: each record, that the tabs belong to the workspace and are
/// unique, and that each tree names a tab and fits.
///
/// # Errors
/// The first problem found.
pub fn check_replacement(
    workspace: &WorkspaceRecord,
    tabs: &[TabRecord],
    pane_trees: &[(String, String)],
) -> Result<(), StateError> {
    workspace.check()?;
    if tabs.len() > MAX_TABS {
        return Err(StateError::Limit {
            what: "tabs",
            max: MAX_TABS,
        });
    }
    let mut ids = std::collections::HashSet::with_capacity(tabs.len());
    for tab in tabs {
        tab.check()?;
        if tab.workspace_id != workspace.id {
            return Err(StateError::Invalid {
                what: "tab",
                why: "it belongs to another workspace",
            });
        }
        if !ids.insert(tab.id.as_str()) {
            return Err(StateError::Invalid {
                what: "tab id",
                why: "it appears twice",
            });
        }
    }
    let mut with_tree = std::collections::HashSet::with_capacity(pane_trees.len());
    for (tab_id, tree) in pane_trees {
        check_pane_tree(tree)?;
        if !ids.contains(tab_id.as_str()) {
            return Err(StateError::Missing("tab"));
        }
        if !with_tree.insert(tab_id.as_str()) {
            return Err(StateError::Invalid {
                what: "pane tree",
                why: "a tab has two",
            });
        }
    }
    Ok(())
}

/// # Errors
/// Over [`MAX_PANE_TREE_BYTES`].
pub fn check_pane_tree(tree: &str) -> Result<(), StateError> {
    text("pane tree", tree, MAX_PANE_TREE_BYTES)
}

/// # Errors
/// Over [`MAX_LAYOUT_BYTES`].
pub fn check_layout(layout: &str) -> Result<(), StateError> {
    text("device layout", layout, MAX_LAYOUT_BYTES)
}

/// # Errors
/// An empty id or a value over [`MAX_SETTING_BYTES`].
pub fn check_setting(setting_id: &str, value: &str) -> Result<(), StateError> {
    id("setting id", setting_id)?;
    text("setting value", value, MAX_SETTING_BYTES)
}

/// # Errors
/// An empty id or a payload over [`MAX_INVENTORY_BYTES`], or over
/// [`MAX_SESSION_ROW_BYTES`] for a row keyed with [`SESSION_ROWS`].
pub fn check_inventory(host_id: &str, entry: &InventoryCacheRecord) -> Result<(), StateError> {
    id("host id", host_id)?;
    let max = if host_id.starts_with(SESSION_ROWS) {
        MAX_SESSION_ROW_BYTES
    } else {
        MAX_INVENTORY_BYTES
    };
    text("inventory", &entry.payload, max)
}

/// The phases and outcomes an install run row may hold.
const RUN_PHASES: [&str; 3] = ["running", "held", "ended"];
const RUN_OUTCOMES: [&str; 3] = ["succeeded", "failed", "interrupted"];

impl InstallRunRecord {
    /// # Errors
    /// An empty or oversized field, a phase or outcome outside the sets, or an ended row with no
    /// outcome and end time (or an open row with either).
    pub fn check(&self) -> Result<(), StateError> {
        id("install run id", &self.id)?;
        id("host id", &self.host_id)?;
        text("install runtime", &self.runtime, MAX_NAME_BYTES)?;
        text("install account", &self.account, MAX_NAME_BYTES)?;
        text("install argv", &self.argv, MAX_INSTALL_ARGV_BYTES)?;
        text("install digest", &self.argv_digest, MAX_NAME_BYTES)?;
        opt_text("install binding", self.binding.as_deref(), MAX_NAME_BYTES)?;
        text("install endpoint", &self.endpoint, MAX_NAME_BYTES)?;
        text("install programs", &self.programs, MAX_INSTALL_ARGV_BYTES)?;
        text("install recovery", &self.recovery, MAX_INSTALL_ARGV_BYTES)?;
        if !(self.step_token.is_empty()
            || self.step_token.len() == 32
                && self
                    .step_token
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
        {
            return Err(StateError::Invalid {
                what: "install step token",
                why: "it is not 32 lowercase hex digits",
            });
        }
        let bad = |why| StateError::Invalid {
            what: "install run",
            why,
        };
        if !RUN_PHASES.contains(&self.phase.as_str()) {
            return Err(bad("the phase is not one of running, held, ended"));
        }
        if let Some(outcome) = &self.outcome
            && !RUN_OUTCOMES.contains(&outcome.as_str())
        {
            return Err(bad(
                "the outcome is not one of succeeded, failed, interrupted",
            ));
        }
        opt_text("install reason", self.why.as_deref(), MAX_NAME_BYTES)?;
        let finished = self.outcome.is_some() && self.ended_ms.is_some();
        if (self.outcome.is_some() || self.ended_ms.is_some()) != finished {
            return Err(bad("an outcome and an end time come together"));
        }
        match self.phase.as_str() {
            "ended" if !finished => Err(bad("an ended run has an outcome and an end time")),
            "running" if finished => Err(bad("a running run has no outcome or end time")),
            // A held run is open; with an outcome it is one whose installer is gone and whose
            // host is waiting for a check, and it carries the reason.
            "held" if finished != self.why.is_some() => Err(bad(
                "a held run has a reason exactly when it has an outcome",
            )),
            "running" | "ended" if self.why.is_some() => Err(bad("only a held run has a reason")),
            _ => Ok(()),
        }
    }
}

/// A mark is stored as a signed 64-bit integer.
///
/// # Errors
/// An empty id or a sequence over `i64::MAX`.
pub fn check_seen(session_id: &str, seq: u64) -> Result<i64, StateError> {
    id("session id", session_id)?;
    i64::try_from(seq).map_err(|_| StateError::Invalid {
        what: "seen sequence",
        why: "it is over i64::MAX",
    })
}

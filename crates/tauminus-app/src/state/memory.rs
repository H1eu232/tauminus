// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! An in-memory [`StateStore`] for tests. It passes the same contract suite
//! as the SQLite adapter ([`super::contract`]).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use super::{
    DeviceClass, InstallRunRecord, InventoryCacheRecord, MAX_INSTALL_RUNS, MAX_INVENTORY_HOSTS,
    MAX_MAPPINGS, MAX_RECENT_KINDS, MAX_RECENTS_PER_KIND, MAX_SEEN_MARKS, MAX_SESSIONS,
    MAX_SETTINGS, MAX_TABS, MAX_WORKSPACES, ProjectSelectionRecord, QuarantineNotice, RecentRecord,
    SessionRecord, StateError, StateStore, TabRecord, WorkspaceRecord, WorkspaceSet, check_import,
    check_inventory, check_key, check_layout, check_lookup, check_pane_tree, check_seen, check_set,
    check_setting,
};
use crate::ports::BoxFuture;
use crate::workspaces::CURRENT_WORKSPACE;

#[derive(Debug, Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "one test hook per call that can be made to fail"
)]
struct Inner {
    workspaces: BTreeMap<String, WorkspaceRecord>,
    tabs: BTreeMap<String, TabRecord>,
    pane_trees: BTreeMap<String, String>,
    /// (workspace id, project id) to the selected tab.
    selections: BTreeMap<(String, String), String>,
    layouts: BTreeMap<DeviceClass, String>,
    settings: BTreeMap<String, String>,
    sessions: BTreeMap<String, SessionRecord>,
    seen: BTreeMap<String, u64>,
    mappings: BTreeMap<String, String>,
    inventory: BTreeMap<String, InventoryCacheRecord>,
    recents: BTreeMap<String, Vec<RecentRecord>>,
    install_runs: BTreeMap<String, InstallRunRecord>,
    /// The order each run was first written in, which is the order open runs are read back.
    install_seq: BTreeMap<String, u64>,
    install_next: u64,
    notice: Option<QuarantineNotice>,
    /// Test hooks: calls to these fail with `Unavailable` while set.
    fail_setting_deletes: bool,
    fail_settings_reads: bool,
    fail_make_durable: bool,
    fail_workspace_saves: bool,
    /// The settings as they were at the last `make_durable` call.
    settings_at_barrier: Option<BTreeMap<String, String>>,
    /// `put_setting` commits this long after it is called, on a task the
    /// caller cannot cancel, as a slow disk finishing after a timeout would.
    put_setting_delay: std::time::Duration,
    /// Runs once, right after the next `setting` read has taken its value:
    /// another writer acting between a caller's read and its write.
    after_setting_read: ReadHook,
    /// Calls to `save_workspace` that wrote.
    workspace_saves: usize,
}

/// What a test hook does to the settings.
type SettingsHook = Box<dyn FnOnce(&mut BTreeMap<String, String>) + Send>;

/// A one-shot test hook on the settings, taken when it runs.
#[derive(Default)]
struct ReadHook(Option<SettingsHook>);

impl std::fmt::Debug for ReadHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ReadHook")
    }
}

/// The state store held in memory. Calls apply when made, under one lock.
#[derive(Debug, Default)]
pub struct MemoryStateStore {
    inner: Arc<Mutex<Inner>>,
}

impl MemoryStateStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A store that starts with a quarantine notice pending.
    #[must_use]
    pub fn with_notice(notice: QuarantineNotice) -> Self {
        let store = Self::default();
        store.lock().notice = Some(notice);
        store
    }

    /// Makes `delete_setting` fail, to test a failure between two writes.
    pub fn fail_setting_deletes(&self, fail: bool) {
        self.lock().fail_setting_deletes = fail;
    }

    /// Makes `make_durable` fail, to test a barrier that cannot be reached.
    pub fn fail_make_durable(&self, fail: bool) {
        self.lock().fail_make_durable = fail;
    }

    /// The device settings as they were when `make_durable` last ran, to
    /// check what the barrier covered.
    pub fn settings_at_barrier(&self) -> Option<BTreeMap<String, String>> {
        self.lock().settings_at_barrier.clone()
    }

    /// Makes `put_setting` commit `delay` after the call, even when the caller
    /// stops waiting for it.
    pub fn set_put_setting_delay(&self, delay: std::time::Duration) {
        self.lock().put_setting_delay = delay;
    }

    /// Makes `hook` run once, right after the next `setting` read took its
    /// value and before it returns it: a write by someone else between a
    /// caller's read and its write.
    pub fn after_next_setting_read(
        &self,
        hook: impl FnOnce(&mut BTreeMap<String, String>) + Send + 'static,
    ) {
        self.lock().after_setting_read = ReadHook(Some(Box::new(hook)));
    }

    /// How many times `save_workspace` wrote, to test how often a caller
    /// writes.
    pub fn workspace_saves(&self) -> usize {
        self.lock().workspace_saves
    }

    /// Makes `save_workspace` fail, to test a write the store refuses for a
    /// while (busy, locked, a full disk).
    pub fn fail_workspace_saves(&self, fail: bool) {
        self.lock().fail_workspace_saves = fail;
    }

    /// Makes `settings` fail, to test a device store that cannot be read.
    pub fn fail_settings_reads(&self, fail: bool) {
        self.lock().fail_settings_reads = fail;
    }

    /// Stores `tab` without checking it, as a row an older build or a
    /// damaged file left would read back.
    pub fn put_tab_unchecked(&self, tab: TabRecord) {
        self.lock().tabs.insert(tab.id.clone(), tab);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn run<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Inner) -> Result<T, StateError>,
    ) -> BoxFuture<'_, Result<T, StateError>> {
        let result = f(&mut self.lock());
        Box::pin(std::future::ready(result))
    }
}

fn named_tab_room(s: &Inner, adding: usize) -> Result<(), StateError> {
    let named_tabs = s
        .tabs
        .values()
        .filter(|t| t.workspace_id != CURRENT_WORKSPACE)
        .count();
    if named_tabs + adding > super::MAX_NAMED_TABS {
        return Err(StateError::Limit {
            what: "stored tabs in named workspaces",
            max: super::MAX_NAMED_TABS,
        });
    }
    if s.tabs.len() + adding > MAX_TABS {
        return Err(StateError::Limit {
            what: "tabs",
            max: MAX_TABS,
        });
    }
    Ok(())
}

fn workspace_room(s: &Inner, id: &str) -> Result<(), StateError> {
    if id != CURRENT_WORKSPACE
        && !s.workspaces.contains_key(id)
        && s.workspaces
            .keys()
            .filter(|key| key.as_str() != CURRENT_WORKSPACE)
            .count()
            >= MAX_WORKSPACES
    {
        return Err(StateError::Limit {
            what: "workspaces",
            max: MAX_WORKSPACES,
        });
    }
    Ok(())
}

fn full<V>(
    map: &BTreeMap<String, V>,
    key: &str,
    max: usize,
    what: &'static str,
) -> Result<(), StateError> {
    if !map.contains_key(key) && map.len() >= max {
        return Err(StateError::Limit { what, max });
    }
    Ok(())
}

/// Replaces a workspace's row, tabs, trees and selections. The caller has
/// checked the set and the bounds.
fn insert_set(s: &mut Inner, set: WorkspaceSet) {
    let id = set.workspace.id.clone();
    let old: Vec<String> = s
        .tabs
        .values()
        .filter(|t| t.workspace_id == id)
        .map(|t| t.id.clone())
        .collect();
    for tab in old {
        s.tabs.remove(&tab);
        s.pane_trees.remove(&tab);
    }
    s.selections.retain(|(workspace, _), _| *workspace != id);
    for tab in set.tabs {
        s.tabs.insert(tab.id.clone(), tab);
    }
    for (tab_id, tree) in set.pane_trees {
        s.pane_trees.insert(tab_id, tree);
    }
    for selection in set.selections {
        s.selections
            .insert((id.clone(), selection.project_id), selection.tab_id);
    }
    s.workspaces.insert(id, set.workspace);
}

impl StateStore for MemoryStateStore {
    fn put_workspace(&self, workspace: WorkspaceRecord) -> BoxFuture<'_, Result<(), StateError>> {
        self.run(|s| {
            workspace.check()?;
            workspace_room(s, &workspace.id)?;
            s.workspaces.insert(workspace.id.clone(), workspace);
            Ok(())
        })
    }

    fn workspaces(&self) -> BoxFuture<'_, Result<Vec<WorkspaceRecord>, StateError>> {
        self.run(|s| {
            let mut all: Vec<_> = s.workspaces.values().cloned().collect();
            all.sort_by(|a, b| (a.position, &a.id).cmp(&(b.position, &b.id)));
            Ok(all)
        })
    }

    fn delete_workspace(&self, id: String) -> BoxFuture<'_, Result<bool, StateError>> {
        self.run(|s| {
            check_lookup("key", &id)?;
            let existed = s.workspaces.remove(&id).is_some();
            let gone: Vec<String> = s
                .tabs
                .values()
                .filter(|t| t.workspace_id == id)
                .map(|t| t.id.clone())
                .collect();
            for tab in gone {
                s.tabs.remove(&tab);
                s.pane_trees.remove(&tab);
            }
            s.selections.retain(|(workspace, _), _| *workspace != id);
            Ok(existed)
        })
    }

    fn put_tab(&self, tab: TabRecord) -> BoxFuture<'_, Result<(), StateError>> {
        self.run(|s| {
            tab.check()?;
            if !s.workspaces.contains_key(&tab.workspace_id) {
                return Err(StateError::Missing("workspace"));
            }
            full(&s.tabs, &tab.id, MAX_TABS, "tabs")?;
            // A selection names a tab of its project in its workspace; a tab
            // that moves to another project or workspace, or out of a
            // project, is no longer selected where it was.
            s.selections.retain(|(workspace, project), selected| {
                *selected != tab.id
                    || (tab.project_id.as_deref() == Some(project.as_str())
                        && tab.workspace_id == *workspace)
            });
            s.tabs.insert(tab.id.clone(), tab);
            Ok(())
        })
    }

    fn tabs(&self, workspace_id: String) -> BoxFuture<'_, Result<Vec<TabRecord>, StateError>> {
        self.run(|s| {
            check_lookup("key", &workspace_id)?;
            let mut all: Vec<_> = s
                .tabs
                .values()
                .filter(|t| t.workspace_id == workspace_id)
                .cloned()
                .collect();
            all.sort_by(|a, b| (a.position, &a.id).cmp(&(b.position, &b.id)));
            Ok(all)
        })
    }

    fn all_tabs(&self) -> BoxFuture<'_, Result<Vec<TabRecord>, StateError>> {
        self.run(|s| {
            let mut all: Vec<_> = s.tabs.values().cloned().collect();
            all.sort_by(|a, b| {
                (&a.workspace_id, a.position, &a.id).cmp(&(&b.workspace_id, b.position, &b.id))
            });
            Ok(all)
        })
    }

    fn save_workspace(&self, set: WorkspaceSet) -> BoxFuture<'_, Result<(), StateError>> {
        self.run(|s| {
            if s.fail_workspace_saves {
                return Err(StateError::Unavailable(
                    "workspace saves are failing".to_owned(),
                ));
            }
            check_set(&set)?;
            workspace_room(s, &set.workspace.id)?;
            if set.tabs.iter().any(|t| {
                s.tabs
                    .get(&t.id)
                    .is_some_and(|old| old.workspace_id != set.workspace.id)
            }) {
                return Err(StateError::Invalid {
                    what: "tab id",
                    why: "another workspace uses it",
                });
            }
            let others = s
                .tabs
                .values()
                .filter(|t| t.workspace_id != set.workspace.id)
                .count();
            if others + set.tabs.len() > MAX_TABS {
                return Err(StateError::Limit {
                    what: "tabs",
                    max: MAX_TABS,
                });
            }
            s.workspace_saves += 1;
            insert_set(s, set);
            Ok(())
        })
    }

    fn create_named_workspace(
        &self,
        mut set: WorkspaceSet,
    ) -> BoxFuture<'_, Result<(), StateError>> {
        self.run(|s| {
            check_set(&set)?;
            if set.workspace.id == CURRENT_WORKSPACE || s.workspaces.contains_key(&set.workspace.id)
            {
                return Err(StateError::Invalid {
                    what: "workspace id",
                    why: "it already exists or is reserved",
                });
            }
            if s.workspaces
                .values()
                .any(|r| r.id != CURRENT_WORKSPACE && r.name == set.workspace.name)
            {
                return Err(StateError::Invalid {
                    what: "workspace name",
                    why: "a workspace already uses this name",
                });
            }
            workspace_room(s, &set.workspace.id)?;
            named_tab_room(s, set.tabs.len())?;
            if set.tabs.iter().any(|t| s.tabs.contains_key(&t.id)) {
                return Err(StateError::Invalid {
                    what: "tab id",
                    why: "another workspace uses it",
                });
            }
            set.workspace.position = s
                .workspaces
                .values()
                .map(|r| r.position)
                .max()
                .unwrap_or(0)
                .saturating_add(1);
            insert_set(s, set);
            Ok(())
        })
    }

    fn project_selections(
        &self,
        workspace_id: String,
    ) -> BoxFuture<'_, Result<Vec<ProjectSelectionRecord>, StateError>> {
        self.run(|s| {
            check_lookup("key", &workspace_id)?;
            Ok(s.selections
                .iter()
                .filter(|((workspace, _), _)| *workspace == workspace_id)
                .map(|((_, project), tab)| ProjectSelectionRecord {
                    project_id: project.clone(),
                    tab_id: tab.clone(),
                })
                .collect())
        })
    }

    fn import_workspaces(
        &self,
        sets: Vec<WorkspaceSet>,
        marker: (String, String),
    ) -> BoxFuture<'_, Result<(), StateError>> {
        self.run(|s| {
            check_import(&sets, &marker)?;
            if s.settings.contains_key(&marker.0) {
                return Err(StateError::Invalid {
                    what: "import marker",
                    why: "an import already ran",
                });
            }
            if sets
                .iter()
                .any(|set| s.workspaces.contains_key(&set.workspace.id))
            {
                return Err(StateError::Invalid {
                    what: "workspace id",
                    why: "it already exists",
                });
            }
            if sets
                .iter()
                .flat_map(|set| &set.tabs)
                .any(|t| s.tabs.contains_key(&t.id))
            {
                return Err(StateError::Invalid {
                    what: "tab id",
                    why: "another workspace uses it",
                });
            }
            if s.workspaces
                .keys()
                .filter(|id| id.as_str() != CURRENT_WORKSPACE)
                .count()
                + sets.len()
                > MAX_WORKSPACES
            {
                return Err(StateError::Limit {
                    what: "workspaces",
                    max: MAX_WORKSPACES,
                });
            }
            let adding: usize = sets.iter().map(|set| set.tabs.len()).sum();
            named_tab_room(s, adding)?;
            full(&s.settings, &marker.0, MAX_SETTINGS, "settings")?;
            for set in sets {
                insert_set(s, set);
            }
            s.settings.insert(marker.0, marker.1);
            Ok(())
        })
    }

    fn delete_tab(&self, id: String) -> BoxFuture<'_, Result<bool, StateError>> {
        self.run(|s| {
            check_lookup("key", &id)?;
            s.pane_trees.remove(&id);
            s.selections.retain(|_, tab| *tab != id);
            Ok(s.tabs.remove(&id).is_some())
        })
    }

    fn put_pane_tree(&self, tab_id: String, tree: String) -> BoxFuture<'_, Result<(), StateError>> {
        self.run(|s| {
            check_key("tab id", &tab_id)?;
            check_pane_tree(&tree)?;
            if !s.tabs.contains_key(&tab_id) {
                return Err(StateError::Missing("tab"));
            }
            s.pane_trees.insert(tab_id, tree);
            Ok(())
        })
    }

    fn pane_tree(&self, tab_id: String) -> BoxFuture<'_, Result<Option<String>, StateError>> {
        self.run(|s| {
            check_lookup("key", &tab_id)?;
            Ok(s.pane_trees.get(&tab_id).cloned())
        })
    }

    fn put_layout(
        &self,
        class: DeviceClass,
        layout: String,
    ) -> BoxFuture<'_, Result<(), StateError>> {
        self.run(|s| {
            check_layout(&layout)?;
            s.layouts.insert(class, layout);
            Ok(())
        })
    }

    fn layout(&self, class: DeviceClass) -> BoxFuture<'_, Result<Option<String>, StateError>> {
        self.run(|s| Ok(s.layouts.get(&class).cloned()))
    }

    fn put_setting(&self, id: String, value: String) -> BoxFuture<'_, Result<(), StateError>> {
        let delay = self.lock().put_setting_delay;
        if !delay.is_zero() {
            let inner = Arc::clone(&self.inner);
            let task = tokio::spawn(async move {
                tokio::time::sleep(delay).await;
                let mut s = inner.lock().unwrap_or_else(PoisonError::into_inner);
                check_setting(&id, &value)?;
                full(&s.settings, &id, MAX_SETTINGS, "settings")?;
                s.settings.insert(id, value);
                Ok(())
            });
            return Box::pin(async move {
                task.await
                    .map_err(|e| StateError::Database(e.to_string()))?
            });
        }
        self.run(|s| {
            check_setting(&id, &value)?;
            full(&s.settings, &id, MAX_SETTINGS, "settings")?;
            s.settings.insert(id, value);
            Ok(())
        })
    }

    fn swap_setting(
        &self,
        id: String,
        expected: Option<String>,
        value: String,
    ) -> BoxFuture<'_, Result<bool, StateError>> {
        self.run(|s| {
            check_setting(&id, &value)?;
            if s.settings.get(&id) != expected.as_ref() {
                return Ok(false);
            }
            full(&s.settings, &id, MAX_SETTINGS, "settings")?;
            s.settings.insert(id, value);
            Ok(true)
        })
    }

    fn setting(&self, id: String) -> BoxFuture<'_, Result<Option<String>, StateError>> {
        self.run(|s| {
            check_lookup("key", &id)?;
            let value = s.settings.get(&id).cloned();
            // A test makes a writer act right after this read.
            if let Some(hook) = s.after_setting_read.0.take() {
                hook(&mut s.settings);
            }
            Ok(value)
        })
    }

    fn settings(&self) -> BoxFuture<'_, Result<Vec<(String, String)>, StateError>> {
        self.run(|s| {
            if s.fail_settings_reads {
                return Err(StateError::Unavailable("reads are failing".to_owned()));
            }
            Ok(s.settings
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect())
        })
    }

    fn delete_setting(&self, id: String) -> BoxFuture<'_, Result<bool, StateError>> {
        self.run(|s| {
            check_lookup("key", &id)?;
            if s.fail_setting_deletes {
                return Err(StateError::Unavailable("deletes are failing".to_owned()));
            }
            Ok(s.settings.remove(&id).is_some())
        })
    }

    fn make_durable(&self) -> BoxFuture<'_, Result<(), StateError>> {
        self.run(|s| {
            s.settings_at_barrier = Some(s.settings.clone());
            if s.fail_make_durable {
                return Err(StateError::Unavailable("the barrier is failing".to_owned()));
            }
            Ok(())
        })
    }

    fn put_session(&self, session: SessionRecord) -> BoxFuture<'_, Result<(), StateError>> {
        self.run(|s| {
            session.check()?;
            full(&s.sessions, &session.id, MAX_SESSIONS, "session records")?;
            s.sessions.insert(session.id.clone(), session);
            Ok(())
        })
    }

    fn session(&self, id: String) -> BoxFuture<'_, Result<Option<SessionRecord>, StateError>> {
        self.run(|s| {
            check_lookup("key", &id)?;
            Ok(s.sessions.get(&id).cloned())
        })
    }

    fn sessions(&self) -> BoxFuture<'_, Result<Vec<SessionRecord>, StateError>> {
        self.run(|s| Ok(s.sessions.values().cloned().collect()))
    }

    fn delete_session(&self, id: String) -> BoxFuture<'_, Result<bool, StateError>> {
        self.run(|s| {
            check_lookup("key", &id)?;
            Ok(s.sessions.remove(&id).is_some())
        })
    }

    fn note_seen(&self, session_id: String, seq: u64) -> BoxFuture<'_, Result<u64, StateError>> {
        self.run(|s| {
            check_seen(&session_id, seq)?;
            full(&s.seen, &session_id, MAX_SEEN_MARKS, "seen marks")?;
            let mark = s.seen.entry(session_id).or_insert(seq);
            *mark = (*mark).max(seq);
            Ok(*mark)
        })
    }

    fn seen(&self, session_id: String) -> BoxFuture<'_, Result<Option<u64>, StateError>> {
        self.run(|s| {
            check_lookup("key", &session_id)?;
            Ok(s.seen.get(&session_id).copied())
        })
    }

    fn forget_seen(&self, session_id: String) -> BoxFuture<'_, Result<bool, StateError>> {
        self.run(|s| {
            check_lookup("key", &session_id)?;
            Ok(s.seen.remove(&session_id).is_some())
        })
    }

    fn put_mapping(
        &self,
        session_id: String,
        project_id: String,
    ) -> BoxFuture<'_, Result<(), StateError>> {
        self.run(|s| {
            check_key("session id", &session_id)?;
            check_key("project id", &project_id)?;
            full(&s.mappings, &session_id, MAX_MAPPINGS, "mappings")?;
            s.mappings.insert(session_id, project_id);
            Ok(())
        })
    }

    fn mapping(&self, session_id: String) -> BoxFuture<'_, Result<Option<String>, StateError>> {
        self.run(|s| {
            check_lookup("key", &session_id)?;
            Ok(s.mappings.get(&session_id).cloned())
        })
    }

    fn mappings(&self) -> BoxFuture<'_, Result<Vec<(String, String)>, StateError>> {
        self.run(|s| {
            Ok(s.mappings
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect())
        })
    }

    fn delete_mapping(&self, session_id: String) -> BoxFuture<'_, Result<bool, StateError>> {
        self.run(|s| {
            check_lookup("key", &session_id)?;
            Ok(s.mappings.remove(&session_id).is_some())
        })
    }

    fn put_inventory(
        &self,
        host_id: String,
        entry: InventoryCacheRecord,
    ) -> BoxFuture<'_, Result<(), StateError>> {
        self.run(|s| {
            check_inventory(&host_id, &entry)?;
            full(
                &s.inventory,
                &host_id,
                MAX_INVENTORY_HOSTS,
                "cached inventories",
            )?;
            s.inventory.insert(host_id, entry);
            Ok(())
        })
    }

    fn inventory(
        &self,
        host_id: String,
    ) -> BoxFuture<'_, Result<Option<InventoryCacheRecord>, StateError>> {
        self.run(|s| {
            check_lookup("key", &host_id)?;
            Ok(s.inventory.get(&host_id).cloned())
        })
    }

    fn delete_inventory(&self, host_id: String) -> BoxFuture<'_, Result<bool, StateError>> {
        self.run(|s| {
            check_lookup("key", &host_id)?;
            Ok(s.inventory.remove(&host_id).is_some())
        })
    }

    fn put_install_run(&self, run: InstallRunRecord) -> BoxFuture<'_, Result<(), StateError>> {
        self.run(|s| {
            run.check()?;
            keep_install_run(s, run);
            // Over the cap, the oldest ended rows go first; an open row is never dropped.
            while s.install_runs.len() > MAX_INSTALL_RUNS {
                let oldest = s
                    .install_runs
                    .values()
                    .filter(|r| r.phase == "ended")
                    .min_by_key(|r| (r.started_ms, r.id.clone()))
                    .map(|r| r.id.clone());
                match oldest {
                    Some(id) => {
                        s.install_runs.remove(&id);
                        s.install_seq.remove(&id);
                    }
                    None => break,
                }
            }
            Ok(())
        })
    }

    fn put_install_runs(
        &self,
        runs: Vec<InstallRunRecord>,
    ) -> BoxFuture<'_, Result<(), StateError>> {
        self.run(|s| {
            // All or none: every row is checked before the first is stored.
            for run in &runs {
                run.check()?;
            }
            for run in runs {
                keep_install_run(s, run);
            }
            while s.install_runs.len() > MAX_INSTALL_RUNS {
                let oldest = s
                    .install_runs
                    .values()
                    .filter(|r| r.phase == "ended")
                    .min_by_key(|r| (r.started_ms, r.id.clone()))
                    .map(|r| r.id.clone());
                match oldest {
                    Some(id) => {
                        s.install_runs.remove(&id);
                        s.install_seq.remove(&id);
                    }
                    None => break,
                }
            }
            Ok(())
        })
    }

    fn open_install_runs(&self) -> BoxFuture<'_, Result<Vec<InstallRunRecord>, StateError>> {
        self.run(|s| {
            let mut open: Vec<_> = s
                .install_runs
                .values()
                .filter(|r| r.phase != "ended")
                .cloned()
                .collect();
            open.sort_by_key(|r| s.install_seq.get(&r.id).copied());
            Ok(open)
        })
    }

    fn delete_install_runs(&self, host_id: String) -> BoxFuture<'_, Result<usize, StateError>> {
        self.run(|s| {
            check_lookup("key", &host_id)?;
            let before = s.install_runs.len();
            s.install_runs.retain(|_, r| r.host_id != host_id);
            let kept = &s.install_runs;
            s.install_seq.retain(|id, _| kept.contains_key(id));
            Ok(before - s.install_runs.len())
        })
    }

    fn push_recent(&self, recent: RecentRecord) -> BoxFuture<'_, Result<(), StateError>> {
        self.run(|s| {
            recent.check()?;
            if !s.recents.contains_key(&recent.kind) && s.recents.len() >= MAX_RECENT_KINDS {
                return Err(StateError::Limit {
                    what: "recent kinds",
                    max: MAX_RECENT_KINDS,
                });
            }
            let list = s.recents.entry(recent.kind.clone()).or_default();
            list.retain(|r| r.item != recent.item);
            list.push(recent);
            list.sort_by(|a, b| b.used_ms.cmp(&a.used_ms).then_with(|| a.item.cmp(&b.item)));
            list.truncate(MAX_RECENTS_PER_KIND);
            Ok(())
        })
    }

    fn forget_recent(&self, kind: String, item: String) -> BoxFuture<'_, Result<(), StateError>> {
        self.run(move |s| {
            super::check_recent_lookup(&kind, &item)?;
            if let Some(list) = s.recents.get_mut(&kind) {
                list.retain(|row| row.item != item);
                if list.is_empty() {
                    s.recents.remove(&kind);
                }
            }
            Ok(())
        })
    }

    fn recents(&self, kind: String) -> BoxFuture<'_, Result<Vec<RecentRecord>, StateError>> {
        self.run(|s| {
            check_lookup("key", &kind)?;
            Ok(s.recents.get(&kind).cloned().unwrap_or_default())
        })
    }

    fn pending_notice(&self) -> BoxFuture<'_, Result<Option<QuarantineNotice>, StateError>> {
        self.run(|s| Ok(s.notice.clone()))
    }

    fn dismiss_notice(&self) -> BoxFuture<'_, Result<(), StateError>> {
        self.run(|s| {
            s.notice = None;
            Ok(())
        })
    }
}

/// Stores a run. A run keeps the place it was first written in.
fn keep_install_run(s: &mut Inner, run: InstallRunRecord) {
    if !s.install_seq.contains_key(&run.id) {
        s.install_seq.insert(run.id.clone(), s.install_next);
        s.install_next += 1;
    }
    s.install_runs.insert(run.id.clone(), run);
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::state::contract::Fixture;

    fn make() -> Fixture {
        (Arc::new(MemoryStateStore::new()), Box::new(()))
    }

    crate::state_store_contract_tests!(make);

    #[tokio::test]
    async fn a_pending_notice_stays_until_it_is_dismissed() {
        let notice = QuarantineNotice {
            folder: "/data".into(),
            files: vec!["state.db.broken-20261201T000000Z".into()],
        };
        let store = MemoryStateStore::with_notice(notice.clone());
        assert_eq!(store.pending_notice().await.unwrap(), Some(notice.clone()));
        assert_eq!(store.pending_notice().await.unwrap(), Some(notice));
        store.dismiss_notice().await.unwrap();
        assert_eq!(store.pending_notice().await.unwrap(), None);
    }
}

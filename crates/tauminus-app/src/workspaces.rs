// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The current workspace in `state.db`, and the one-time import of the
//! workspaces the webview kept in its own storage (ADR 0042).
//!
//! The view sends the whole workspace on every change. [`Workspaces::save`]
//! checks it at once and keeps only the newest copy; a writer task stores
//! that copy at most once per [`SAVE_DELAY`], so a burst of changes costs at
//! most two writes a second and the last change is always written. A copy
//! the store refuses stays pending for the next save or [`Workspaces::flush`].
//! [`Workspaces::flush`] writes what is pending now, for a window that closes.
//!
//! Loading reads the workspace back and checks it field by field. A pane
//! whose saved host is gone stays a pane of that host: the view shows it in
//! an error state from [`LoadedWorkspace::missing_hosts`] and never opens a
//! local shell in its place. A tab whose tree cannot be read becomes one
//! placeholder pane and is listed, so the rest of the workspace loads. A tab
//! stored without a project or a kind, or with a host, project or kind that
//! does not parse, does not load: it is listed with the reason in
//! [`LoadedWorkspace::failed_tabs`]. Its rows stay as they are: every
//! save after that load writes them back after the view's tabs.
//!
//! The import reads the old key's text once, commits every valid workspace
//! and an import marker (the import's id, its time and a digest of that
//! exact text) in one transaction, reads them back, and only then tells the
//! view to delete the key. The marker makes a repeat safe: the same text
//! again deletes the key and adds nothing; different text was written after
//! the import and stays where it is, reported.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex as StdMutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};
use tauminus_domain::workspace::{
    Direction, MAX_PANES, MAX_SPLIT_DEPTH, PaneLaunch, PaneTree, ProjectSelection, SavedTab,
    TabKind, Transport, UnavailableReason, WorkspaceDoc, WorkspaceError,
};
use tauminus_domain::{HostId, HostRef, ProjectId, SerialSettings};
use thiserror::Error;
use tokio::sync::Mutex;

use crate::HostBook;
use crate::state::{
    MAX_TABS, MAX_WORKSPACES, ProjectSelectionRecord, StateError, StateStore, TabRecord,
    WorkspaceRecord, WorkspaceSet,
};

/// The id of the workspace the window shows. Named workspaces use others.
pub const CURRENT_WORKSPACE: &str = "current";
/// The shortest time between two writes of the current workspace.
pub const SAVE_DELAY: Duration = Duration::from_millis(500);
/// The `state.db` row that records the import of the webview's old key. It
/// is not a setting; the settings book skips ids it does not know.
pub const LEGACY_MARKER: &str = "_import.workspaces";
/// What a pane opened over a typed-in SSH connection is called once it is a
/// placeholder. The endpoint itself is never stored.
pub const CONNECTION_NOT_SAVED: &str = "SSH connection typed in by hand";
/// What a tab whose tree could not be read is called.
pub const UNREADABLE_TAB: &str = "This tab could not be read";

/// Turns a pane tree into the text `state.db` holds, and back.
pub trait PaneTreeCodec: Send + Sync + 'static {
    fn encode(&self, tree: &PaneTree) -> String;
    /// # Errors
    /// Text that does not hold a pane tree, with a reason fit to show.
    fn decode(&self, text: &str) -> Result<PaneTree, String>;
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum WorkspacesError {
    #[error(transparent)]
    Workspace(#[from] WorkspaceError),
    #[error(transparent)]
    State(#[from] StateError),
}

/// The current workspace as loaded.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LoadedWorkspace {
    pub doc: WorkspaceDoc,
    /// Saved hosts the panes name that are no longer saved. Their panes
    /// open nothing; the view shows them in an error state.
    pub missing_hosts: Vec<String>,
    /// Tabs whose pane tree could not be read; each holds one placeholder.
    pub unreadable_tabs: Vec<String>,
    /// Stored tabs left out of `doc`, each with the reason.
    pub failed_tabs: Vec<FailedTab>,
}

/// A stored tab that did not load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedTab {
    pub id: String,
    pub why: String,
    /// Whether every save after the load writes the tab back as stored.
    /// `false` when the store would refuse its row or its tree: the next
    /// save drops it.
    pub kept: bool,
}

/// A pane as the webview's old saved workspaces held it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LegacyPane {
    Local,
    Host(String),
    /// A connection typed in by hand, described as `user@host:port via jump`.
    /// The description is reported once and never stored.
    Ssh {
        endpoint: String,
    },
    Serial(SerialSettings),
}

/// A tab of an old saved workspace.
#[derive(Debug, Clone, PartialEq)]
pub enum LegacyTree {
    Pane(LegacyPane),
    Split {
        direction: Direction,
        sizes: Vec<f64>,
        children: Vec<LegacyTree>,
    },
}

/// An old saved workspace that parsed.
#[derive(Debug, Clone, PartialEq)]
pub struct LegacyWorkspace {
    pub name: String,
    pub tabs: Vec<LegacyTree>,
}

/// The old key's text as read: what parsed, and what did not.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LegacyPayload {
    pub workspaces: Vec<LegacyWorkspace>,
    pub skipped: Vec<LegacySkip>,
}

/// A workspace left out of an import, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacySkip {
    pub workspace: String,
    pub why: String,
}

/// A typed-in connection that became a placeholder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyConversion {
    pub workspace: String,
    pub endpoint: String,
}

/// What an import did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LegacyReport {
    /// The view may delete the key: its exact text is committed and read
    /// back, or was imported before.
    pub delete_key: bool,
    /// Names of the workspaces imported now.
    pub imported: Vec<String>,
    pub skipped: Vec<LegacySkip>,
    pub converted: Vec<LegacyConversion>,
    /// Why the key stays, when it does.
    pub kept: Option<String>,
}

struct Saver {
    pending: Option<WorkspaceSet>,
    running: bool,
}

/// A stored tab that did not load, as read, so a save keeps it.
#[derive(Debug, Clone)]
struct KeptTab {
    record: TabRecord,
    tree: Option<String>,
}

struct Inner {
    state: Arc<dyn StateStore>,
    codec: Arc<dyn PaneTreeCodec>,
    hosts: Option<Arc<HostBook>>,
    delay: Duration,
    saver: StdMutex<Saver>,
    /// The tabs the last load left out. Saves write them back.
    kept: StdMutex<Vec<KeptTab>>,
    /// Held across taking the pending copy and writing it, so an older copy
    /// never lands after a newer one.
    writer: Mutex<()>,
}

/// The use case. See the module documentation.
#[derive(Clone)]
pub struct Workspaces {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for Workspaces {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Workspaces").finish_non_exhaustive()
    }
}

impl Workspaces {
    /// `hosts` tells which saved hosts exist; without it no pane is marked
    /// as missing its host.
    #[must_use]
    pub fn new(
        state: Arc<dyn StateStore>,
        codec: Arc<dyn PaneTreeCodec>,
        hosts: Option<Arc<HostBook>>,
    ) -> Self {
        Self::with_delay(state, codec, hosts, SAVE_DELAY)
    }

    /// [`new`](Self::new) with another shortest time between writes.
    #[must_use]
    pub fn with_delay(
        state: Arc<dyn StateStore>,
        codec: Arc<dyn PaneTreeCodec>,
        hosts: Option<Arc<HostBook>>,
        delay: Duration,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                state,
                codec,
                hosts,
                delay,
                saver: StdMutex::new(Saver {
                    pending: None,
                    running: false,
                }),
                kept: StdMutex::new(Vec::new()),
                writer: Mutex::new(()),
            }),
        }
    }

    /// Checks `doc` and keeps it as the copy to write next, replacing an
    /// older one not written yet. The write happens on a task, at most once
    /// per delay. Must be called inside a Tokio runtime.
    ///
    /// Cost: O(size of `doc`) now; one write per delay later.
    ///
    /// # Errors
    /// A workspace over a bound or with a field that is not valid; nothing
    /// is kept then.
    pub fn save(&self, doc: WorkspaceDoc) -> Result<(), WorkspacesError> {
        let mut set = self.set_of(doc.check(MAX_PANES)?);
        self.add_kept(&mut set);
        crate::state::check_set(&set)?;
        let start = {
            let mut saver = self.inner.saver();
            saver.pending = Some(set);
            !std::mem::replace(&mut saver.running, true)
        };
        if start {
            tokio::spawn(Inner::run(Arc::clone(&self.inner)));
        }
        Ok(())
    }

    /// Writes the copy waiting for its turn, if any, and returns when it is
    /// stored.
    ///
    /// # Errors
    /// The store's error; the copy is then dropped, and the next save
    /// writes the whole workspace again.
    pub async fn flush(&self) -> Result<(), WorkspacesError> {
        self.inner.write_pending().await
    }

    /// The current workspace, checked. An empty one when nothing was saved.
    /// A copy waiting to be written is written first.
    ///
    /// Cost: O(t) store reads for t tabs, at most `MAX_TABS`.
    ///
    /// # Errors
    /// The store's error, or a stored workspace over a bound (it is left as
    /// it is; the view must not save over it).
    pub async fn load(&self) -> Result<LoadedWorkspace, WorkspacesError> {
        self.flush().await?;
        let state = &self.inner.state;
        let Some(record) = state
            .workspaces()
            .await?
            .into_iter()
            .find(|w| w.id == CURRENT_WORKSPACE)
        else {
            self.inner.kept().clear();
            return Ok(LoadedWorkspace::default());
        };
        let tabs = state.tabs(CURRENT_WORKSPACE.to_owned()).await?;
        let mut unreadable_tabs = Vec::new();
        let mut failed_tabs = Vec::new();
        let mut kept = Vec::new();
        let mut saved = Vec::with_capacity(tabs.len());
        for tab in tabs {
            let text = state.pane_tree(tab.id.clone()).await?;
            let (host, project, kind) = match placement(&tab) {
                Ok(placement) => placement,
                Err(why) => {
                    tracing::warn!(tab = %tab.id, %why, "a saved tab did not load");
                    let id = tab.id.clone();
                    let kept_back = keep(&mut kept, tab, text);
                    failed_tabs.push(FailedTab {
                        id,
                        why,
                        kept: kept_back,
                    });
                    continue;
                }
            };
            let record = tab.clone();
            let tree = text
                .clone()
                .ok_or_else(|| "it has no pane tree".to_owned())
                .and_then(|t| self.inner.codec.decode(&t))
                .and_then(|t| t.check().map_err(|e| e.to_string()));
            let readable = tree.is_ok();
            let tree = tree.unwrap_or_else(|why| {
                tracing::warn!(tab = %tab.id, %why, "a saved tab could not be read");
                PaneTree::Pane(PaneLaunch::Unavailable {
                    label: UNREADABLE_TAB.to_owned(),
                    reason: UnavailableReason::NotRestorable,
                })
            });
            let tab = SavedTab {
                id: tab.id,
                title: tab.title,
                host,
                project,
                kind,
                folder: tab.folder,
                tree,
            };
            match tab.check_fields() {
                Ok(()) => {
                    // Only a placeholder that enters the workspace counts:
                    // a tab that failed is kept as stored, tree and all.
                    if !readable {
                        unreadable_tabs.push(tab.id.clone());
                    }
                    saved.push(tab);
                }
                Err(why) => {
                    let kept_back = keep(&mut kept, record, text);
                    failed_tabs.push(FailedTab {
                        id: tab.id,
                        why: why.to_string(),
                        kept: kept_back,
                    });
                }
            }
        }
        // A selection goes with its tab when the tab did not load. O(s + f).
        let failed: HashSet<&str> = failed_tabs.iter().map(|f| f.id.as_str()).collect();
        let selections = state
            .project_selections(CURRENT_WORKSPACE.to_owned())
            .await?
            .into_iter()
            .filter(|s| !failed.contains(s.tab_id.as_str()))
            .map(|s| ProjectSelection {
                project: s.project_id,
                tab: s.tab_id,
            })
            .collect();
        let doc = WorkspaceDoc {
            tabs: saved,
            active_tab: record.active_tab,
            selections,
        }
        .check(MAX_PANES)?;
        let missing_hosts = self.missing_hosts(&doc).await;
        *self.inner.kept() = kept;
        Ok(LoadedWorkspace {
            doc,
            missing_hosts,
            unreadable_tabs,
            failed_tabs,
        })
    }

    async fn missing_hosts(&self, doc: &WorkspaceDoc) -> Vec<String> {
        let Some(hosts) = &self.inner.hosts else {
            return Vec::new();
        };
        let inventory = hosts.reading().await;
        doc.hosts()
            .into_iter()
            .filter(|h| HostId::parse(h).map_or(true, |id| inventory.host(&id).is_none()))
            .map(str::to_owned)
            .collect()
    }

    /// What an import answers when the marker says one ran: the same text
    /// may go once a barrier says the import is on disk (it may have
    /// committed without reaching it); other text stays. None without a
    /// marker.
    async fn imported_before(&self, digest: &str) -> Result<Option<LegacyReport>, WorkspacesError> {
        let state = &self.inner.state;
        let Some(marker) = state.setting(LEGACY_MARKER.to_owned()).await? else {
            return Ok(None);
        };
        let mut report = repeat_report(&marker, digest);
        if report.delete_key
            && let Err(error) = state.make_durable().await
        {
            report.delete_key = false;
            report.kept = Some(format!("the import could not be made durable: {error}"));
        }
        Ok(Some(report))
    }

    /// The rows of the view's tabs in the current workspace. O(t) for t
    /// tabs. It reads nothing the last load kept, so an import may build
    /// its workspaces with it.
    fn set_of(&self, doc: WorkspaceDoc) -> WorkspaceSet {
        let mut tabs = Vec::with_capacity(doc.tabs.len());
        let mut pane_trees = Vec::with_capacity(doc.tabs.len());
        for (position, tab) in doc.tabs.into_iter().enumerate() {
            pane_trees.push((tab.id.clone(), self.inner.codec.encode(&tab.tree)));
            tabs.push(TabRecord {
                id: tab.id,
                workspace_id: CURRENT_WORKSPACE.to_owned(),
                position: u32::try_from(position).unwrap_or(u32::MAX),
                host_id: match tab.host {
                    HostRef::Local => None,
                    HostRef::Saved(id) => Some(id.to_string()),
                },
                project_id: Some(tab.project.to_string()),
                kind: Some(tab.kind.as_str().to_owned()),
                folder: tab.folder,
                title: tab.title,
                session_id: None,
            });
        }
        WorkspaceSet {
            workspace: WorkspaceRecord {
                id: CURRENT_WORKSPACE.to_owned(),
                name: "Current".to_owned(),
                position: 0,
                active_tab: doc.active_tab,
            },
            tabs,
            pane_trees,
            selections: doc
                .selections
                .into_iter()
                .map(|s| ProjectSelectionRecord {
                    project_id: s.project,
                    tab_id: s.tab,
                })
                .collect(),
        }
    }

    /// Appends the tabs the last load left out to a save of the current
    /// workspace. A kept tab whose id the view now uses for another tab gets
    /// a free `kept-N` id. O(t + k) for t tabs and k kept ones, plus the
    /// probes for free ids, at most k + t.
    fn add_kept(&self, set: &mut WorkspaceSet) {
        let kept = self.inner.kept().clone();
        let views: HashSet<String> = set.tabs.iter().map(|t| t.id.clone()).collect();
        let mut used = views.clone();
        used.extend(kept.iter().map(|k| k.record.id.clone()));
        let mut next = 0_usize;
        for KeptTab { mut record, tree } in kept {
            if views.contains(&record.id) {
                record.id = loop {
                    next += 1;
                    let id = format!("kept-{next}");
                    if used.insert(id.clone()) {
                        break id;
                    }
                };
            }
            record.position = u32::try_from(set.tabs.len()).unwrap_or(u32::MAX);
            if let Some(tree) = tree {
                set.pane_trees.push((record.id.clone(), tree));
            }
            set.tabs.push(record);
        }
    }

    /// Imports the old saved workspaces. `raw` is the key's exact text,
    /// `payload` what the caller parsed from it, or why it could not.
    ///
    /// Each workspace that converts is imported as a named workspace with
    /// new ids. A pane opened over a typed-in connection becomes a
    /// placeholder and is reported with its endpoint, which is not stored. A
    /// workspace that does not convert is skipped and reported. When the
    /// valid workspaces do not fit the store's bounds, nothing is imported
    /// and the key stays. See the module documentation for the marker.
    ///
    /// Cost: O(size of the payload), one transaction, O(w) reads back.
    ///
    /// # Errors
    /// The store's error; the key stays then.
    pub async fn import_legacy(
        &self,
        raw: &str,
        payload: Result<LegacyPayload, String>,
    ) -> Result<LegacyReport, WorkspacesError> {
        let state = &self.inner.state;
        let digest = digest(raw);
        if let Some(report) = self.imported_before(&digest).await? {
            return Ok(report);
        }
        let payload = match payload {
            Ok(payload) => payload,
            Err(why) => {
                return Ok(LegacyReport {
                    kept: Some(format!("the saved workspaces could not be read: {why}")),
                    ..LegacyReport::default()
                });
            }
        };
        let mut report = LegacyReport {
            skipped: payload.skipped,
            ..LegacyReport::default()
        };
        let existing = state.workspaces().await?;
        let mut next_position = existing
            .iter()
            .map(|w| w.position)
            .max()
            .map_or(0, |p| p + 1);
        let id = &digest[..16];
        let mut sets = Vec::new();
        for (index, legacy) in payload.workspaces.into_iter().enumerate() {
            let workspace_id = format!("imported-{id}-{index}");
            match convert(&workspace_id, &legacy) {
                Ok((doc, endpoints)) => {
                    let mut set = self.set_of(doc);
                    for (tab, record) in set.tabs.iter_mut().enumerate() {
                        record.workspace_id.clone_from(&workspace_id);
                        record.position = u32::try_from(tab).unwrap_or(u32::MAX);
                    }
                    set.workspace = WorkspaceRecord {
                        id: workspace_id,
                        name: legacy.name.clone(),
                        position: next_position,
                        active_tab: None,
                    };
                    next_position += 1;
                    report
                        .converted
                        .extend(endpoints.into_iter().map(|endpoint| LegacyConversion {
                            workspace: legacy.name.clone(),
                            endpoint,
                        }));
                    report.imported.push(legacy.name);
                    sets.push(set);
                }
                Err(why) => report.skipped.push(LegacySkip {
                    workspace: legacy.name,
                    why,
                }),
            }
        }
        // The current workspace keeps its room whether it was written yet or
        // not: one workspace and as many tabs as it can hold.
        let named = existing
            .iter()
            .filter(|w| w.id != CURRENT_WORKSPACE)
            .count();
        let tabs_named = state
            .all_tabs()
            .await?
            .iter()
            .filter(|t| t.workspace_id != CURRENT_WORKSPACE)
            .count();
        if let Some(why) = over_bounds(named, tabs_named, &sets) {
            return Ok(LegacyReport {
                kept: Some(why),
                skipped: report.skipped,
                ..LegacyReport::default()
            });
        }
        let marker = format!("1\t{id}\t{}\t{digest}", now_ms());
        self.commit_import(sets, marker, &digest, report).await
    }

    /// Commits an import with its marker, reads both back and reaches a
    /// barrier; only then may the key go.
    async fn commit_import(
        &self,
        sets: Vec<WorkspaceSet>,
        marker: String,
        digest: &str,
        mut report: LegacyReport,
    ) -> Result<LegacyReport, WorkspacesError> {
        let state = &self.inner.state;
        let ids: Vec<String> = sets.iter().map(|s| s.workspace.id.clone()).collect();
        match state
            .import_workspaces(sets, (LEGACY_MARKER.to_owned(), marker.clone()))
            .await
        {
            Ok(()) => {}
            // Another import committed since the marker was read: answer as
            // for a repeat.
            Err(StateError::Invalid {
                what: "import marker",
                ..
            }) => {
                if let Some(report) = self.imported_before(digest).await? {
                    return Ok(report);
                }
                report.kept = Some("another import ran at the same time".to_owned());
                return Ok(report);
            }
            Err(error) => return Err(error.into()),
        }
        // Read back from the store before the key may go.
        let stored = state.workspaces().await?;
        let all_back = ids.iter().all(|id| stored.iter().any(|w| &w.id == id));
        let marker_back = state.setting(LEGACY_MARKER.to_owned()).await?;
        if !all_back || marker_back.as_deref() != Some(marker.as_str()) {
            report.kept = Some("the imported workspaces did not read back".to_owned());
            return Ok(report);
        }
        if let Err(error) = state.make_durable().await {
            report.kept = Some(format!("the import could not be made durable: {error}"));
            return Ok(report);
        }
        report.delete_key = true;
        Ok(report)
    }
}

/// Keeps a stored tab that did not load so a save writes it back, unless the
/// store would refuse its row or its tree: written back, it would make every
/// save fail. Such a tab is reported as failed and left out. Returns whether
/// the tab is kept.
fn keep(kept: &mut Vec<KeptTab>, record: TabRecord, tree: Option<String>) -> bool {
    let tree_fits = tree
        .as_deref()
        .is_none_or(|t| crate::state::check_pane_tree(t).is_ok());
    match record.check() {
        Ok(()) if tree_fits => {
            kept.push(KeptTab { record, tree });
            true
        }
        Ok(()) => {
            tracing::warn!(tab = %record.id, "a saved tab's pane tree is not valid; it is left out");
            false
        }
        Err(error) => {
            tracing::warn!(tab = %record.id, %error, "a saved tab is not valid; it is left out");
            false
        }
    }
}

/// The host, project and kind a stored tab names, or why it names none.
fn placement(tab: &TabRecord) -> Result<(HostRef, ProjectId, TabKind), String> {
    let project = tab
        .project_id
        .as_deref()
        .ok_or_else(|| "it has no project".to_owned())?;
    let project = ProjectId::parse(project).map_err(|e| e.to_string())?;
    let kind = tab
        .kind
        .as_deref()
        .ok_or_else(|| "it has no kind".to_owned())?;
    let kind = TabKind::parse(kind).ok_or_else(|| format!("its kind {kind:?} is not known"))?;
    let host = match tab.host_id.as_deref() {
        None => HostRef::Local,
        Some(id) => HostRef::Saved(HostId::parse(id).map_err(|e| e.to_string())?),
    };
    Ok((host, project, kind))
}

/// What an import does when one ran before: the same text may go; other
/// text stays.
fn repeat_report(marker: &str, digest: &str) -> LegacyReport {
    if marker_digest(marker) == Some(digest) {
        LegacyReport {
            delete_key: true,
            ..LegacyReport::default()
        }
    } else {
        LegacyReport {
            kept: Some(
                "the saved workspaces changed after they were imported; \
                 they were left as they are"
                    .to_owned(),
            ),
            ..LegacyReport::default()
        }
    }
}

/// Why `sets` do not fit next to the named workspaces the store holds and
/// the room the current workspace keeps (one workspace, `MAX_PANES` tabs,
/// since each tab holds a pane), if they do not.
fn over_bounds(named: usize, tabs_named: usize, sets: &[WorkspaceSet]) -> Option<String> {
    let tabs_adding: usize = sets.iter().map(|s| s.tabs.len()).sum();
    let workspaces_left = MAX_WORKSPACES - 1;
    let tabs_left = MAX_TABS - MAX_PANES;
    let over = named + sets.len() > workspaces_left || tabs_named + tabs_adding > tabs_left;
    over.then(|| {
        format!(
            "the saved workspaces do not fit: {} workspaces with {tabs_adding} tabs would \
             join {named} with {tabs_named} tabs, over the {workspaces_left} workspaces and \
             {tabs_left} tabs left beside the open tabs; they stay where they are",
            sets.len(),
        )
    })
}

/// One old workspace as a document, and the endpoints it held.
fn convert(
    workspace_id: &str,
    legacy: &LegacyWorkspace,
) -> Result<(WorkspaceDoc, Vec<String>), String> {
    if legacy.tabs.is_empty() {
        return Err("it has no tabs".to_owned());
    }
    let mut endpoints = Vec::new();
    let mut tabs = Vec::with_capacity(legacy.tabs.len());
    for (index, tab) in legacy.tabs.iter().enumerate() {
        let tree = tree_of(tab, &mut endpoints, 0)?;
        // These tabs were opened outside any project, so they belong to the
        // Home project on This computer, as a tab opened so now does.
        tabs.push(SavedTab {
            id: format!("{workspace_id}-{index}"),
            // Named by what runs in it until the user renames it.
            title: String::new(),
            host: HostRef::Local,
            project: ProjectId::home(),
            kind: TabKind::Terminal,
            folder: None,
            tree,
        });
    }
    let doc = WorkspaceDoc {
        tabs,
        active_tab: None,
        selections: Vec::new(),
    }
    .check(MAX_PANES)
    .map_err(|e| e.to_string())?;
    Ok((doc, endpoints))
}

fn tree_of(
    tree: &LegacyTree,
    endpoints: &mut Vec<String>,
    depth: usize,
) -> Result<PaneTree, String> {
    if depth > MAX_SPLIT_DEPTH {
        return Err(format!("it nests more than {MAX_SPLIT_DEPTH} splits"));
    }
    Ok(match tree {
        LegacyTree::Pane(LegacyPane::Local) => PaneTree::Pane(PaneLaunch::Local { folder: None }),
        LegacyTree::Pane(LegacyPane::Host(host)) => PaneTree::Pane(PaneLaunch::Host {
            host: host.clone(),
            transport: Transport::Ssh,
        }),
        LegacyTree::Pane(LegacyPane::Serial(port)) => {
            PaneTree::Pane(PaneLaunch::Serial(port.clone()))
        }
        LegacyTree::Pane(LegacyPane::Ssh { endpoint }) => {
            endpoints.push(endpoint.clone());
            PaneTree::Pane(PaneLaunch::Unavailable {
                label: CONNECTION_NOT_SAVED.to_owned(),
                reason: UnavailableReason::ConnectionNotSaved,
            })
        }
        LegacyTree::Split {
            direction,
            sizes,
            children,
        } => PaneTree::Split {
            direction: *direction,
            sizes: sizes.clone(),
            children: children
                .iter()
                .map(|c| tree_of(c, endpoints, depth + 1))
                .collect::<Result<_, _>>()?,
        },
    })
}

fn digest(raw: &str) -> String {
    Sha256::digest(raw.as_bytes())
        .iter()
        .fold(String::new(), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        })
}

/// The digest a marker holds: `version \t id \t time \t digest`.
fn marker_digest(marker: &str) -> Option<&str> {
    marker.split('\t').nth(3)
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis())
}

impl Inner {
    fn saver(&self) -> std::sync::MutexGuard<'_, Saver> {
        self.saver.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn kept(&self) -> std::sync::MutexGuard<'_, Vec<KeptTab>> {
        self.kept.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Writes the newest copy once per delay until none is left.
    ///
    /// A copy the store refuses is put back unless a newer one came in
    /// meanwhile, and the writer stops: the next save starts it again, and
    /// a closing window's flush writes the copy. Stopping, rather than
    /// trying every delay, keeps a store that stays down (a full disk) from
    /// being asked twice a second.
    async fn run(self: Arc<Self>) {
        loop {
            tokio::time::sleep(self.delay).await;
            let _writing = self.writer.lock().await;
            let next = {
                let mut saver = self.saver();
                let Some(set) = saver.pending.take() else {
                    saver.running = false;
                    return;
                };
                set
            };
            if let Err(error) = self.state.save_workspace(next.clone()).await {
                tracing::warn!(%error, "the workspace could not be saved; it is kept for the next save");
                let mut saver = self.saver();
                if saver.pending.is_none() {
                    saver.pending = Some(next);
                    saver.running = false;
                    return;
                }
            }
        }
    }

    async fn write_pending(&self) -> Result<(), WorkspacesError> {
        let _writing = self.writer.lock().await;
        let next = self.saver().pending.take();
        if let Some(set) = next {
            self.state.save_workspace(set).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;

// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The current workspace over IPC (ADR 0042). The view sends the whole
//! workspace on each change and the backend writes it at most twice a
//! second; it loads it once at start. The saved workspaces the webview
//! kept in its own storage are imported once, and the view deletes its key
//! only when the import says so.

use serde::{Deserialize, Serialize};
use specta::Type;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;
use tauminus_app::workspaces::{LegacyReport, LoadedWorkspace, Workspaces, WorkspacesError};
use tauminus_domain::workspace::{
    Direction, PaneLaunch, PaneTree, ProjectSelection, SavedTab, TabKind, Transport,
    UnavailableReason, WorkspaceDoc, WorkspaceError,
};
use tauminus_domain::{HostId, HostRef, Parity, ProjectId, SerialFlow, StopBits};

use tauri::State;
use tauri::ipc::Channel;
use tokio::sync::Notify;

use crate::ipc::{CommandError, ErrorCode};
use crate::projects::invalid;
use crate::serial::{FlowSpec, ParitySpec, SerialSpec};

/// The workspaces, or why `state.db` could not be opened.
pub(crate) enum WorkspacesState {
    Ready(Workspaces),
    Unavailable(String),
}

impl WorkspacesState {
    pub(crate) fn workspaces(&self) -> Result<&Workspaces, CommandError> {
        match self {
            Self::Ready(workspaces) => Ok(workspaces),
            Self::Unavailable(reason) => {
                Err(CommandError::new(ErrorCode::StoreFailed, reason.clone()))
            }
        }
    }
}

/// How long a closing window waits for the view to hand over its last
/// change before it writes what it has and closes anyway.
pub(crate) const CLOSE_WAIT: Duration = Duration::from_secs(2);

/// The handshake that lets the view send its last change before the window
/// closes: the backend asks over `ask`, the view saves and answers with
/// `workspace_closed`.
#[derive(Default)]
pub(crate) struct CloseGate {
    ask: Mutex<Option<Channel<()>>>,
    answered: Notify,
    closing: AtomicBool,
}

impl CloseGate {
    /// Starts a close once: true when the view was asked and the caller must
    /// wait for [`Self::answered`] before it closes the window.
    pub(crate) fn begin(&self) -> Option<bool> {
        if self.closing.swap(true, Ordering::SeqCst) {
            return None;
        }
        let ask = self.ask.lock().unwrap_or_else(PoisonError::into_inner);
        Some(ask.as_ref().is_some_and(|channel| channel.send(()).is_ok()))
    }

    /// Waits for the view's answer, at most `wait`.
    pub(crate) async fn answered(&self, wait: Duration) {
        let _ = tokio::time::timeout(wait, self.answered.notified()).await;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum SplitDirectionSpec {
    Row,
    Column,
}

/// What a tab shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum TabKindSpec {
    Terminal,
    Agent,
    Preview,
    Diff,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum TransportSpec {
    Ssh,
    PlainSsh,
    Telnet,
    Mosh,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum UnavailableReasonSpec {
    /// The pane was opened over a connection typed in by hand, which is not
    /// kept. Re-select a saved host to open it.
    ConnectionNotSaved,
    /// The pane cannot be opened again, or its saved form did not read.
    NotRestorable,
}

/// What a pane opens when the workspace is restored. Never a command line,
/// an endpoint, a jump host, or a proxy command.
#[derive(Debug, Clone, Serialize, Deserialize, Type)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub(crate) enum PaneLaunchSpec {
    #[serde(rename_all = "camelCase")]
    Diff {
        path: String,
        root: String,
        #[serde(default)]
        scope: Option<String>,
        #[serde(default)]
        opener: Option<String>,
        #[serde(default)]
        editor_path: Option<String>,
    },
    Local {
        #[serde(default)]
        folder: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    Host {
        host_id: String,
        transport: TransportSpec,
        #[serde(default)]
        folder: Option<String>,
    },
    /// A persistent session by its key (ADR 0044). The witness is the
    /// creation second, below 2^53.
    #[serde(rename_all = "camelCase")]
    Session {
        host_id: String,
        instance: String,
        runtime_id: String,
        witness: f64,
        /// The person detached the tab: a restore shows it detached.
        #[serde(default)]
        detached: bool,
    },
    Serial {
        port: SerialSpec,
    },
    /// Shown in an error state; opens nothing.
    Unavailable {
        label: String,
        reason: UnavailableReasonSpec,
    },
}

/// A tab's panes: a pane, or a split of panes. `sizes` are shares of the
/// split, one per child.
#[derive(Debug, Clone, Serialize, Deserialize, Type)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub(crate) enum PaneTreeSpec {
    Pane {
        launch: PaneLaunchSpec,
    },
    Split {
        direction: SplitDirectionSpec,
        sizes: Vec<f64>,
        children: Vec<PaneTreeSpec>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SavedTabSpec {
    pub(crate) id: String,
    /// The name the user gave the tab; empty while it is named by what
    /// runs in it.
    pub(crate) title: String,
    /// The saved host the tab belongs to; `null` for This computer.
    pub(crate) host_id: Option<String>,
    /// The project the tab belongs to; `home` is This computer's Home.
    pub(crate) project_id: String,
    pub(crate) kind: TabKindSpec,
    #[serde(default)]
    pub(crate) folder: Option<String>,
    pub(crate) tree: PaneTreeSpec,
}

/// The tab selected in one project.
#[derive(Debug, Clone, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProjectSelectionSpec {
    pub(crate) project_id: String,
    pub(crate) tab_id: String,
}

/// The current workspace: its tabs in order, the selected tab, and the tab
/// selected in each project. At most 64 panes in all, 16 per tab.
#[derive(Debug, Clone, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WorkspaceSpec {
    pub(crate) tabs: Vec<SavedTabSpec>,
    #[serde(default)]
    pub(crate) active_tab: Option<String>,
    #[serde(default)]
    pub(crate) selections: Vec<ProjectSelectionSpec>,
}

#[derive(Debug, Clone, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LoadedWorkspaceView {
    pub(crate) workspace: WorkspaceSpec,
    /// Saved hosts that panes name but that are gone. Show those panes in
    /// an error state; never open a local shell in their place.
    pub(crate) missing_hosts: Vec<String>,
    /// Tabs whose saved panes did not read; each holds one unavailable pane.
    pub(crate) unreadable_tabs: Vec<String>,
    /// Saved tabs that did not load, left out of `workspace`, each with the
    /// reason: a tab without a project or a kind, or with one that is not
    /// valid. Every save after the load writes the kept ones back as they
    /// are and drops the others.
    pub(crate) failed_tabs: Vec<FailedTabView>,
}

#[derive(Debug, Clone, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FailedTabView {
    pub(crate) id: String,
    pub(crate) why: String,
    /// `true` when saves write the tab back as stored; `false` when the
    /// store would refuse it, so the next save drops it.
    pub(crate) kept: bool,
}

#[derive(Debug, Clone, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LegacySkipView {
    pub(crate) workspace: String,
    pub(crate) why: String,
}

/// A connection typed in by hand that became an unavailable pane. The
/// endpoint is shown once and not stored.
#[derive(Debug, Clone, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LegacyConversionView {
    pub(crate) workspace: String,
    pub(crate) endpoint: String,
}

/// What the import of the old saved workspaces did.
#[derive(Debug, Clone, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LegacyImportView {
    /// Delete the old key now: its exact text is stored and read back.
    pub(crate) delete_key: bool,
    pub(crate) imported: Vec<String>,
    pub(crate) skipped: Vec<LegacySkipView>,
    pub(crate) converted: Vec<LegacyConversionView>,
    /// Why the key stays, when it does.
    pub(crate) kept: Option<String>,
}

impl From<WorkspacesError> for CommandError {
    fn from(error: WorkspacesError) -> Self {
        let code = match &error {
            WorkspacesError::Workspace(WorkspaceError::Limit { .. }) => ErrorCode::LimitReached,
            WorkspacesError::Workspace(WorkspaceError::Invalid { .. }) => {
                ErrorCode::InvalidArgument
            }
            WorkspacesError::State(tauminus_app::state::StateError::Missing(_)) => {
                ErrorCode::NotFound
            }
            WorkspacesError::State(tauminus_app::state::StateError::Limit { .. }) => {
                ErrorCode::LimitReached
            }
            WorkspacesError::State(tauminus_app::state::StateError::Invalid { .. }) => {
                ErrorCode::InvalidArgument
            }
            WorkspacesError::State(_) => ErrorCode::StoreFailed,
        };
        Self::new(code, error.to_string())
    }
}

fn launch_of(spec: PaneLaunchSpec) -> Result<PaneLaunch, CommandError> {
    Ok(match spec {
        PaneLaunchSpec::Diff {
            path,
            root,
            scope,
            opener,
            editor_path,
        } => PaneLaunch::Diff {
            path,
            root,
            scope,
            opener,
            editor_path,
        },
        PaneLaunchSpec::Local { folder } => PaneLaunch::Local { folder },
        PaneLaunchSpec::Host {
            host_id,
            transport,
            folder,
        } => PaneLaunch::Host {
            folder,
            host: host_id,
            transport: match transport {
                TransportSpec::Ssh => Transport::Ssh,
                TransportSpec::PlainSsh => Transport::PlainSsh,
                TransportSpec::Telnet => Transport::Telnet,
                TransportSpec::Mosh => Transport::Mosh,
            },
        },
        PaneLaunchSpec::Session {
            host_id,
            instance,
            runtime_id,
            witness,
            detached,
        } => PaneLaunch::Session {
            host: host_id,
            instance,
            runtime_id,
            witness: crate::runtime_sessions::witness_of(witness)?,
            detached,
        },
        PaneLaunchSpec::Serial { port } => PaneLaunch::Serial(crate::serial::settings(&port)?),
        PaneLaunchSpec::Unavailable { label, reason } => PaneLaunch::Unavailable {
            label,
            reason: match reason {
                UnavailableReasonSpec::ConnectionNotSaved => UnavailableReason::ConnectionNotSaved,
                UnavailableReasonSpec::NotRestorable => UnavailableReason::NotRestorable,
            },
        },
    })
}

/// Depth is checked by the domain after this; serde's own recursion limit
/// bounds what reaches here.
fn tree_of(spec: PaneTreeSpec) -> Result<PaneTree, CommandError> {
    Ok(match spec {
        PaneTreeSpec::Pane { launch } => PaneTree::Pane(launch_of(launch)?),
        PaneTreeSpec::Split {
            direction,
            sizes,
            children,
        } => PaneTree::Split {
            direction: match direction {
                SplitDirectionSpec::Row => Direction::Row,
                SplitDirectionSpec::Column => Direction::Column,
            },
            sizes,
            children: children
                .into_iter()
                .map(tree_of)
                .collect::<Result<_, _>>()?,
        },
    })
}

fn doc_of(spec: WorkspaceSpec) -> Result<WorkspaceDoc, CommandError> {
    let tabs = spec
        .tabs
        .into_iter()
        .map(|tab| {
            Ok(SavedTab {
                id: tab.id,
                title: tab.title,
                host: match tab.host_id {
                    None => HostRef::Local,
                    Some(id) => HostRef::Saved(HostId::parse(&id).map_err(invalid)?),
                },
                project: ProjectId::parse(&tab.project_id).map_err(invalid)?,
                kind: match tab.kind {
                    TabKindSpec::Terminal => TabKind::Terminal,
                    TabKindSpec::Agent => TabKind::Agent,
                    TabKindSpec::Preview => TabKind::Preview,
                    TabKindSpec::Diff => TabKind::Diff,
                },
                folder: tab.folder,
                tree: tree_of(tab.tree)?,
            })
        })
        .collect::<Result<_, CommandError>>()?;
    Ok(WorkspaceDoc {
        tabs,
        active_tab: spec.active_tab,
        selections: spec
            .selections
            .into_iter()
            .map(|s| ProjectSelection {
                project: s.project_id,
                tab: s.tab_id,
            })
            .collect(),
    })
}

fn launch_spec(launch: PaneLaunch) -> PaneLaunchSpec {
    match launch {
        PaneLaunch::Diff {
            path,
            root,
            scope,
            opener,
            editor_path,
        } => PaneLaunchSpec::Diff {
            path,
            root,
            scope,
            opener,
            editor_path,
        },
        PaneLaunch::Local { folder } => PaneLaunchSpec::Local { folder },
        PaneLaunch::Host {
            host,
            transport,
            folder,
        } => PaneLaunchSpec::Host {
            folder,
            host_id: host,
            transport: match transport {
                Transport::Ssh => TransportSpec::Ssh,
                Transport::PlainSsh => TransportSpec::PlainSsh,
                Transport::Telnet => TransportSpec::Telnet,
                Transport::Mosh => TransportSpec::Mosh,
            },
        },
        PaneLaunch::Session {
            host,
            instance,
            runtime_id,
            witness,
            detached,
        } => PaneLaunchSpec::Session {
            host_id: host,
            instance,
            runtime_id,
            witness: crate::runtime_sessions::witness_f64(witness),
            detached,
        },
        PaneLaunch::Serial(port) => PaneLaunchSpec::Serial {
            port: SerialSpec {
                path: port.path().to_owned(),
                baud: port.baud(),
                data_bits: port.data_bits(),
                parity: match port.parity {
                    Parity::None => ParitySpec::None,
                    Parity::Odd => ParitySpec::Odd,
                    Parity::Even => ParitySpec::Even,
                },
                stop_bits: match port.stop_bits {
                    StopBits::One => 1,
                    StopBits::Two => 2,
                },
                flow: match port.flow {
                    SerialFlow::None => FlowSpec::None,
                    SerialFlow::Software => FlowSpec::Software,
                    SerialFlow::Hardware => FlowSpec::Hardware,
                },
                encoding: Some(port.encoding.into()),
            },
        },
        PaneLaunch::Unavailable { label, reason } => PaneLaunchSpec::Unavailable {
            label,
            reason: match reason {
                UnavailableReason::ConnectionNotSaved => UnavailableReasonSpec::ConnectionNotSaved,
                UnavailableReason::NotRestorable => UnavailableReasonSpec::NotRestorable,
            },
        },
    }
}

fn tree_spec(tree: PaneTree) -> PaneTreeSpec {
    match tree {
        PaneTree::Pane(launch) => PaneTreeSpec::Pane {
            launch: launch_spec(launch),
        },
        PaneTree::Split {
            direction,
            sizes,
            children,
        } => PaneTreeSpec::Split {
            direction: match direction {
                Direction::Row => SplitDirectionSpec::Row,
                Direction::Column => SplitDirectionSpec::Column,
            },
            sizes,
            children: children.into_iter().map(tree_spec).collect(),
        },
    }
}

fn workspace_spec(doc: WorkspaceDoc) -> WorkspaceSpec {
    WorkspaceSpec {
        tabs: doc
            .tabs
            .into_iter()
            .map(|tab| SavedTabSpec {
                id: tab.id,
                title: tab.title,
                host_id: match tab.host {
                    HostRef::Local => None,
                    HostRef::Saved(id) => Some(id.to_string()),
                },
                project_id: tab.project.to_string(),
                kind: match tab.kind {
                    TabKind::Terminal => TabKindSpec::Terminal,
                    TabKind::Agent => TabKindSpec::Agent,
                    TabKind::Preview => TabKindSpec::Preview,
                    TabKind::Diff => TabKindSpec::Diff,
                },
                folder: tab.folder,
                tree: tree_spec(tab.tree),
            })
            .collect(),
        active_tab: doc.active_tab,
        selections: doc
            .selections
            .into_iter()
            .map(|s| ProjectSelectionSpec {
                project_id: s.project,
                tab_id: s.tab,
            })
            .collect(),
    }
}

fn loaded_view(loaded: LoadedWorkspace) -> LoadedWorkspaceView {
    LoadedWorkspaceView {
        workspace: workspace_spec(loaded.doc),
        missing_hosts: loaded.missing_hosts,
        unreadable_tabs: loaded.unreadable_tabs,
        failed_tabs: loaded
            .failed_tabs
            .into_iter()
            .map(|f| FailedTabView {
                id: f.id,
                why: f.why,
                kept: f.kept,
            })
            .collect(),
    }
}

fn import_view(report: LegacyReport) -> LegacyImportView {
    LegacyImportView {
        delete_key: report.delete_key,
        imported: report.imported,
        skipped: report
            .skipped
            .into_iter()
            .map(|s| LegacySkipView {
                workspace: s.workspace,
                why: s.why,
            })
            .collect(),
        converted: report
            .converted
            .into_iter()
            .map(|c| LegacyConversionView {
                workspace: c.workspace,
                endpoint: c.endpoint,
            })
            .collect(),
        kept: report.kept,
    }
}

/// The current workspace; empty when none was saved.
#[tauri::command]
#[specta::specta]
pub(crate) async fn workspace_load(
    state: State<'_, WorkspacesState>,
) -> Result<LoadedWorkspaceView, CommandError> {
    Ok(loaded_view(state.workspaces()?.load().await?))
}

/// Keeps `workspace` as the current one. It is checked now and written
/// within half a second; a newer save replaces one not written yet.
#[tauri::command]
#[specta::specta]
pub(crate) async fn workspace_save(
    state: State<'_, WorkspacesState>,
    workspace: WorkspaceSpec,
) -> Result<(), CommandError> {
    let doc = doc_of(workspace)?;
    state.workspaces()?.save(doc)?;
    Ok(())
}

#[derive(Debug, Serialize, Type)]
pub(crate) struct NamedWorkspaceView {
    pub(crate) id: String,
    pub(crate) name: String,
}

/// Named snapshots, including previously imported workspaces, in saved order.
#[tauri::command]
#[specta::specta]
pub(crate) async fn workspace_named_list(
    state: State<'_, WorkspacesState>,
) -> Result<Vec<NamedWorkspaceView>, CommandError> {
    Ok(state
        .workspaces()?
        .list_named()
        .await?
        .into_iter()
        .map(|row| NamedWorkspaceView {
            id: row.id,
            name: row.name,
        })
        .collect())
}

/// Saves this layout as a new named snapshot.
#[tauri::command]
#[specta::specta]
pub(crate) async fn workspace_named_save(
    state: State<'_, WorkspacesState>,
    name: String,
    workspace: WorkspaceSpec,
) -> Result<(), CommandError> {
    state
        .workspaces()?
        .save_named(&name, doc_of(workspace)?)
        .await?;
    Ok(())
}

/// Reads a snapshot with fresh tab IDs for the active workspace.
#[tauri::command]
#[specta::specta]
pub(crate) async fn workspace_named_load(
    state: State<'_, WorkspacesState>,
    id: String,
) -> Result<LoadedWorkspaceView, CommandError> {
    Ok(loaded_view(state.workspaces()?.load_named(&id).await?))
}

/// Deletes a named snapshot by ID.
#[tauri::command]
#[specta::specta]
pub(crate) async fn workspace_named_delete(
    state: State<'_, WorkspacesState>,
    id: String,
) -> Result<(), CommandError> {
    state.workspaces()?.delete_named(&id).await?;
    Ok(())
}

/// Imports the old saved workspaces, `raw` being the exact text of the
/// webview's old saved-workspaces key. Delete the key only when `deleteKey` is true.
#[tauri::command]
#[specta::specta]
pub(crate) async fn workspace_import_legacy(
    state: State<'_, WorkspacesState>,
    raw: String,
) -> Result<LegacyImportView, CommandError> {
    let workspaces = state.workspaces()?;
    let payload = tauminus_store::parse_legacy_workspaces(&raw);
    Ok(import_view(
        workspaces
            .import_legacy(&raw, payload)
            .await
            .map_err(CommandError::from)?,
    ))
}

/// Asks to be told when the window is about to close, so the view can
/// send its last change first. It answers with `workspace_closed`.
#[tauri::command]
#[specta::specta]
#[expect(
    clippy::needless_pass_by_value,
    reason = "Tauri injects State by value into command handlers"
)]
pub(crate) fn workspace_on_close(gate: State<'_, CloseGate>, on_close: Channel<()>) {
    *gate.ask.lock().unwrap_or_else(PoisonError::into_inner) = Some(on_close);
}

/// The view sent its last change: write it now, and let the window close.
#[tauri::command]
#[specta::specta]
pub(crate) async fn workspace_closed(
    state: State<'_, WorkspacesState>,
    gate: State<'_, CloseGate>,
) -> Result<(), CommandError> {
    let flushed = match &*state {
        WorkspacesState::Ready(workspaces) => workspaces.flush().await.map_err(CommandError::from),
        WorkspacesState::Unavailable(_) => Ok(()),
    };
    gate.answered.notify_one();
    flushed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_close_starts_once_and_needs_no_view() {
        let gate = CloseGate::default();
        // No view asked to be told: the close goes ahead without waiting.
        assert_eq!(gate.begin(), Some(false));
        // A second request joins the close already under way.
        assert_eq!(gate.begin(), None);
    }

    #[tokio::test]
    async fn the_wait_for_the_view_ends_on_its_answer() {
        let gate = CloseGate::default();
        gate.answered.notify_one();
        tokio::time::timeout(
            Duration::from_secs(1),
            gate.answered(Duration::from_secs(30)),
        )
        .await
        .unwrap();
    }

    #[test]
    fn a_workspace_crosses_ipc_and_back() {
        let json = r#"{
          "tabs": [{
            "id": "t1", "title": "api", "hostId": "web", "projectId": "alpha",
            "kind": "agent",
            "tree": {"kind": "split", "direction": "row", "sizes": [1, 1], "children": [
              {"kind": "pane", "launch": {"kind": "host", "hostId": "web", "transport": "ssh"}},
              {"kind": "pane", "launch": {"kind": "unavailable", "label": "x",
                "reason": "connectionNotSaved"}}
            ]}
          }],
          "activeTab": "t1",
          "selections": [{"projectId": "alpha", "tabId": "t1"}]
        }"#;
        let spec: WorkspaceSpec = serde_json::from_str(json).unwrap();
        let doc = doc_of(spec).unwrap();
        let back = workspace_spec(doc.clone());
        assert_eq!(doc_of(back).unwrap(), doc);
        assert_eq!(doc.tabs[0].project.as_str(), "alpha");
        assert_eq!(
            doc.tabs[0].host,
            HostRef::Saved(HostId::parse("web").unwrap())
        );
        assert_eq!(doc.tabs[0].kind, TabKind::Agent);
    }

    #[test]
    fn a_tab_without_a_project_or_kind_or_with_a_bad_host_is_refused() {
        let tab = |fields: &str| {
            format!(
                r#"{{"tabs": [{{"id": "t1", "title": "x", {fields}
                  "tree": {{"kind": "pane", "launch": {{"kind": "local"}}}}}}]}}"#
            )
        };
        let parse = |json: String| serde_json::from_str::<WorkspaceSpec>(&json);
        let local = parse(tab(
            r#""hostId": null, "projectId": "home", "kind": "terminal","#,
        ));
        assert_eq!(doc_of(local.unwrap()).unwrap().tabs[0].host, HostRef::Local);
        assert!(parse(tab(r#""hostId": null, "kind": "terminal","#)).is_err());
        assert!(parse(tab(r#""hostId": null, "projectId": "home","#)).is_err());
        assert!(
            parse(tab(
                r#""hostId": null, "projectId": "home", "kind": "settings","#
            ))
            .is_err()
        );
        let bad_host = parse(tab(
            r#""hostId": "a b", "projectId": "p", "kind": "terminal","#,
        ));
        assert!(doc_of(bad_host.unwrap()).is_err());
    }

    #[test]
    fn a_typed_in_connection_cannot_be_saved() {
        let json = r#"{"kind": "pane", "launch":
          {"kind": "ssh", "destination": {"user": "me", "host": "db", "port": 22}}}"#;
        assert!(serde_json::from_str::<PaneTreeSpec>(json).is_err());
    }

    #[test]
    fn a_failed_tab_says_whether_it_is_kept() {
        use tauminus_app::workspaces::FailedTab;
        let view = loaded_view(LoadedWorkspace {
            failed_tabs: vec![
                FailedTab {
                    id: "a".into(),
                    why: "it has no kind".into(),
                    kept: true,
                },
                FailedTab {
                    id: "b".into(),
                    why: "tab kind: it is empty or only whitespace".into(),
                    kept: false,
                },
            ],
            ..LoadedWorkspace::default()
        });
        let json = serde_json::to_value(&view).unwrap();
        assert_eq!(json["failedTabs"][0]["kept"], true);
        assert_eq!(json["failedTabs"][1]["kept"], false);
        assert_eq!(json["failedTabs"][1]["id"], "b");
    }
}

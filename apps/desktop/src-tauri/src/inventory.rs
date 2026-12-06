// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The commands of a saved host's session inventory (spec 6.1, ADR 0044).
//! `inventory_scan` runs one scan on a no-prompt lease pinned to the host's
//! login and answers with what the inventory holds afterwards, a failure
//! included: the last sessions stay and the cause comes with them.
//! `inventory_sessions_get` reads the same view without asking the host.
//! (`inventory_get` is the preflight inventory of shells and tools.)

use std::sync::Arc;

use serde::Serialize;
use specta::Type;
use tauminus_app::inventory::{
    AssignmentError, Inventory, InventoryError, Reason, ScanLease, SessionAssignments,
    SessionRecord, Snapshot,
};
use tauminus_app::preflight::Reason as LeaseReason;
use tauminus_domain::{
    HostId, HostRef, Placement, ProjectId, RuntimeId, RuntimeInstance, RuntimeKind, SessionKey,
};
use tauri::State;

use crate::ipc::{CommandError, ErrorCode};

pub(crate) struct InventoryState {
    pub(crate) inventory: Option<Arc<Inventory>>,
    pub(crate) assignments: Option<Arc<SessionAssignments>>,
    pub(crate) access: Option<Arc<tauminus_app::SshHosts>>,
}

impl InventoryState {
    fn ready(&self) -> Result<(&Arc<Inventory>, &Arc<tauminus_app::SshHosts>), CommandError> {
        match (&self.inventory, &self.access) {
            (Some(inventory), Some(access)) => Ok((inventory, access)),
            _ => Err(CommandError::new(
                ErrorCode::StoreFailed,
                "the session inventory is unavailable",
            )),
        }
    }
}

#[derive(Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionInventoryView {
    /// A scan of this host is running now.
    scanning: bool,
    /// When the last good scan ended.
    scanned_ms: Option<f64>,
    runtimes: Vec<RuntimeView>,
    sessions: Vec<SessionView>,
    /// Lines of the last scan that could not be read and were left out.
    skipped: u32,
    /// Sessions that no project takes; `None` when projects could not be read.
    unassigned: Option<u32>,
    /// Sessions the last scan listed for the first time.
    new: u32,
    /// Why the last scan failed. The sessions above are from the scan before.
    failure: Option<FailureView>,
    /// The live Herdr spaces whose shared folder no project holds, in the
    /// order their first session is listed. Each shows as a project of the
    /// host with origin Herdr; none is stored (spec 5-R4, 5-R5).
    spaces: Vec<SpaceView>,
}

/// A Herdr space shown as a project of its host. It is derived from the
/// sessions that run in it and lasts while they do.
#[derive(Serialize, Type)]
#[serde(rename_all = "camelCase")]
struct SpaceView {
    /// Stable while the space is live: the core and the space's id. Never a
    /// stored project's id.
    id: String,
    /// The space's id, from the `herdr.space` label. Its display name is not
    /// in the core's API (ADR 0044, open item 5).
    space: String,
    /// The folder its terminals share, as the host wrote it.
    folder: String,
    /// What the row is called: the folder's last part.
    name: String,
}

#[derive(Serialize, Type)]
#[serde(rename_all = "camelCase")]
struct RuntimeView {
    /// `tmux` or `herdr`.
    kind: String,
    /// `running`, `notRunning`, `absent`, `needsUpdate` or `unconfirmed`.
    state: String,
    version: Option<String>,
    /// Why the runtime needs an update, or why it is unconfirmed; set with
    /// those two states only.
    reason: Option<String>,
    /// When this runtime was last read, failed reads included. Quit orders a
    /// Herdr read against the connection snapshot by it, apart from the exec
    /// scan time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[specta(optional)]
    observed_ms: Option<f64>,
    /// Whether all session identities were read, independently of child details.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[specta(optional)]
    session_list_complete: Option<bool>,
}

#[derive(Serialize, Type)]
#[serde(rename_all = "camelCase")]
struct SessionView {
    runtime: String,
    /// Opaque: compared for equality, shown only in Session info.
    instance: String,
    id: String,
    /// The creation second the runtime reported, kept beside the key and sent
    /// back with an attach, a rename and an end.
    witness: f64,
    name: String,
    attached: u32,
    windows: Vec<WindowView>,
    pane_directories: Vec<PaneDirectoryView>,
    /// Where the project list puts the session (spec 6.2, 6.3).
    placement: PlacementView,
    /// The Herdr space of a Herdr terminal.
    space: Option<String>,
    /// Only the session's identity could be read; it can still be attached by
    /// hand (spec 6.4-R5).
    metadata_unavailable: bool,
}

/// A project that takes the session, a Herdr space shown as a project, or
/// why none does. The tree shows the first two as proposed rows under the
/// project and the last in the host's Unassigned group.
#[derive(Serialize, Type)]
#[serde(rename_all = "camelCase", tag = "kind")]
enum PlacementView {
    #[serde(rename_all = "camelCase")]
    Project {
        /// The project's id on the session's host.
        project_id: String,
        /// A mapping the user confirmed, or a match the app suggests.
        confirmed: bool,
    },
    #[serde(rename_all = "camelCase")]
    Space {
        /// The id of the space in the view's `spaces`.
        space_id: String,
    },
    Unassigned {
        /// The words the group shows: from a fixed set, with a window number.
        reason: String,
    },
}

/// What a session with no placement says: the projects could not be read, so
/// no project is guessed.
const PROJECTS_UNREADABLE: &str = "The projects could not be read, so the session is not placed";

/// What a runtime outside the supported range says (ADR 0044).
pub(crate) const HERDR_RANGE: &str =
    "Tauminus supports Herdr core protocol generation 1, version 0.1.22 or later";

/// What a runtime whose last read failed says: its sessions are from before.
const UNCONFIRMED: &str = "The last read of this runtime failed, so its sessions are from an earlier read and may have ended";

/// The id of the space `space` of a core: never a stored project's id, which
/// has no `#`.
fn space_id(instance: &RuntimeInstance, space: &str) -> String {
    format!("{instance}#{space}")
}

fn placement_view(record: &SessionRecord, placement: Option<&Placement>) -> PlacementView {
    match placement {
        Some(Placement::Project { id, confirmed }) => PlacementView::Project {
            project_id: id.as_str().to_owned(),
            confirmed: *confirmed,
        },
        Some(Placement::Space { space, .. }) => PlacementView::Space {
            space_id: space_id(&record.session.key.instance, space),
        },
        Some(Placement::Unassigned { reason }) => PlacementView::Unassigned {
            reason: reason.to_string(),
        },
        None => PlacementView::Unassigned {
            reason: PROJECTS_UNREADABLE.to_owned(),
        },
    }
}

/// The spaces the placements show as projects, once each, in the order their
/// first session is listed. O(S log G).
fn spaces_of(sessions: &[SessionRecord], placements: Option<&Vec<Placement>>) -> Vec<SpaceView> {
    let mut seen = std::collections::BTreeSet::new();
    let mut spaces = Vec::new();
    for (record, placement) in sessions.iter().zip(placements.into_iter().flatten()) {
        let Placement::Space { space, folder } = placement else {
            continue;
        };
        let id = space_id(&record.session.key.instance, space);
        if !seen.insert(id.clone()) {
            continue;
        }
        let name = folder
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .filter(|name| !name.is_empty())
            .unwrap_or(folder)
            .to_owned();
        spaces.push(SpaceView {
            id,
            space: space.clone(),
            folder: folder.clone(),
            name,
        });
    }
    spaces
}

#[derive(Serialize, Type)]
#[serde(rename_all = "camelCase")]
struct PaneDirectoryView {
    id: String,
    start_dir: Option<String>,
    current_dir: Option<String>,
}

#[derive(Serialize, Type)]
#[serde(rename_all = "camelCase")]
struct WindowView {
    index: u32,
    /// The runtime's stable window id. Null when unknown. Never the index.
    id: Option<u32>,
    name: String,
    panes: u32,
    start_dir: Option<String>,
    current_dir: Option<String>,
}

#[derive(Serialize, Type)]
#[serde(rename_all = "camelCase")]
struct FailureView {
    /// A fixed message from the closed set of reasons.
    message: String,
    at_ms: f64,
}

#[expect(
    clippy::cast_precision_loss,
    reason = "Unix milliseconds fit JavaScript Date's numeric representation"
)]
fn timestamp(value: i64) -> f64 {
    value as f64
}

fn view(snapshot: Snapshot, new: u32) -> SessionInventoryView {
    let Snapshot {
        scanning,
        sessions,
        unassigned,
        placements,
    } = snapshot;
    let spaces = spaces_of(&sessions.sessions, placements.as_ref());
    SessionInventoryView {
        scanning,
        scanned_ms: sessions.scanned_ms.map(timestamp),
        runtimes: sessions
            .runtimes
            .iter()
            .map(|r| RuntimeView {
                kind: match r.kind {
                    RuntimeKind::Tmux => "tmux",
                    RuntimeKind::Herdr => "herdr",
                    RuntimeKind::Plain => "plain",
                }
                .to_owned(),
                state: match r.state {
                    tauminus_app::inventory::RuntimeState::Running => "running",
                    tauminus_app::inventory::RuntimeState::NotRunning => "notRunning",
                    tauminus_app::inventory::RuntimeState::Absent => "absent",
                    tauminus_app::inventory::RuntimeState::NeedsUpdate => "needsUpdate",
                    tauminus_app::inventory::RuntimeState::Unconfirmed => "unconfirmed",
                }
                .to_owned(),
                version: r.version.clone(),
                reason: match r.state {
                    tauminus_app::inventory::RuntimeState::NeedsUpdate => {
                        Some(HERDR_RANGE.to_owned())
                    }
                    tauminus_app::inventory::RuntimeState::Unconfirmed => {
                        Some(UNCONFIRMED.to_owned())
                    }
                    _ => None,
                },
                observed_ms: r.observed_ms.map(timestamp),
                session_list_complete: r.session_list_complete,
            })
            .collect(),
        sessions: sessions
            .sessions
            .iter()
            .enumerate()
            .map(|(at, record)| SessionView {
                runtime: match record.session.key.kind() {
                    RuntimeKind::Herdr => "herdr",
                    _ => "tmux",
                }
                .to_owned(),
                instance: record.session.key.instance.to_string(),
                id: record.session.key.runtime_id.to_string(),
                witness: crate::runtime_sessions::witness_f64(record.witness),
                name: record.session.name.clone(),
                attached: record.attached,
                windows: record
                    .session
                    .windows
                    .iter()
                    .map(|w| WindowView {
                        index: w.index,
                        id: w.id,
                        name: w.name.clone(),
                        panes: u32::try_from(
                            record.panes.iter().filter(|p| p.window == w.index).count(),
                        )
                        .unwrap_or(u32::MAX),
                        start_dir: w.start_dir.clone(),
                        current_dir: w.current_dir.clone(),
                    })
                    .collect(),
                pane_directories: record
                    .panes
                    .iter()
                    .map(|pane| PaneDirectoryView {
                        id: pane.id.clone(),
                        start_dir: pane.start_dir.clone(),
                        current_dir: pane.current_dir.clone(),
                    })
                    .collect(),
                placement: placement_view(record, placements.as_ref().and_then(|all| all.get(at))),
                space: record.space.clone(),
                metadata_unavailable: record.metadata_unavailable,
            })
            .collect(),
        skipped: sessions.skipped,
        unassigned,
        new,
        failure: sessions.failure.map(|f| FailureView {
            message: f.reason.message().to_owned(),
            at_ms: timestamp(f.at_ms),
        }),
        spaces,
    }
}

fn host(id: &str) -> Result<HostRef, CommandError> {
    HostId::parse(id)
        .map(HostRef::Saved)
        .map_err(|e| CommandError::new(ErrorCode::InvalidArgument, e.to_string()))
}

fn now() -> i64 {
    use tauminus_app::ports::Clock;
    i64::try_from(tauminus_app::ports::SystemClock.unix_ms()).unwrap_or(i64::MAX)
}

#[expect(clippy::needless_pass_by_value, reason = "passed to map_err")]
fn error(error: InventoryError) -> CommandError {
    match error {
        InventoryError::Busy => CommandError::new(ErrorCode::Busy, error.to_string()),
        InventoryError::HostChanged => CommandError::new(ErrorCode::Cancelled, error.to_string()),
        InventoryError::Store(_) => CommandError::new(ErrorCode::StoreFailed, error.to_string()),
    }
}

/// What a lease that could not be taken means for the scan.
fn lease_reason(reason: LeaseReason) -> Reason {
    match reason {
        LeaseReason::NotConnected => Reason::NotConnected,
        LeaseReason::ConnectFailed => Reason::ConnectFailed,
        LeaseReason::LeaseTimeout | LeaseReason::Timeout => Reason::TimedOut,
        _ => Reason::Unreachable,
    }
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn inventory_sessions_get(
    state: State<'_, InventoryState>,
    host_id: String,
) -> Result<SessionInventoryView, CommandError> {
    let (inventory, _) = state.ready()?;
    inventory
        .get(&host(&host_id)?)
        .await
        .map(|snapshot| view(snapshot, 0))
        .map_err(error)
}

/// Space IDs from the Core layout of one restored project's host. No window,
/// no usable connection or an unreadable listing leaves existence unconfirmed.
#[tauri::command]
#[specta::specta]
pub(crate) async fn inventory_herdr_spaces(
    state: State<'_, InventoryState>,
    host_id: String,
) -> Result<Option<Vec<String>>, CommandError> {
    let (_, access) = state.ready()?;
    let host = host(&host_id)?;
    let Ok(lease) = access.preflight_lease(&host).await else {
        return Ok(None);
    };
    Ok(lease.herdr_space_ids().await)
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn inventory_scan(
    state: State<'_, InventoryState>,
    host_id: String,
) -> Result<SessionInventoryView, CommandError> {
    let (inventory, access) = state.ready()?;
    let host = host(&host_id)?;
    // One scan per host. The claim covers the lease too, so the tree shows
    // Scanning sessions while the connection is being taken.
    let flight = inventory.begin(&host).map_err(error)?;
    let outcome = match access.preflight_lease(&host).await {
        Ok(lease) => {
            flight
                .scan(
                    ScanLease {
                        exec: &lease,
                        family: lease.family,
                        binding: Some(lease.binding.clone()),
                        herdr: Some(&lease),
                    },
                    now(),
                )
                .await
        }
        Err(failure) => {
            // The binding of the login this very attempt resolved; none when it did not.
            let attempted = failure
                .binding
                .map(Some)
                .ok_or_else(|| failure.reason.message().to_owned());
            flight
                .failed(lease_reason(failure.reason), attempted, now())
                .await
        }
    }
    .map_err(error)?;
    let mut snapshot = inventory.get(&host).await.map_err(error)?;
    // A failure with no row to file it under (the login did not resolve) is
    // in the outcome only.
    if snapshot.sessions.failure.is_none() {
        snapshot.sessions.failure = outcome.sessions.failure;
    }
    Ok(view(snapshot, outcome.new))
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn inventory_set_mapping(
    state: State<'_, InventoryState>,
    host_id: String,
    key: crate::runtime_sessions::SessionKeyView,
    project_id: Option<String>,
) -> Result<(), CommandError> {
    let invalid = |message: String| CommandError::new(ErrorCode::InvalidArgument, message);
    let host = host(&host_id)?;
    let key = SessionKey::new(
        host.clone(),
        RuntimeInstance::parse(&key.instance).map_err(|e| invalid(e.to_string()))?,
        RuntimeId::parse(&key.runtime_id).map_err(|e| invalid(e.to_string()))?,
    );
    let id = project_id
        .as_deref()
        .map(ProjectId::parse)
        .transpose()
        .map_err(|e| invalid(e.to_string()))?;
    if id.is_some() {
        let (inventory, _) = state.ready()?;
        let snapshot = inventory.get(&host).await.map_err(error)?;
        if !snapshot
            .sessions
            .sessions
            .iter()
            .any(|r| r.session.key == key)
        {
            return Err(CommandError::new(
                ErrorCode::NotFound,
                "The session is no longer listed",
            ));
        }
    }
    let assignments = state.assignments.as_ref().ok_or_else(|| {
        CommandError::new(ErrorCode::StoreFailed, "Session mappings are unavailable")
    })?;
    assignments
        .set(&key, id.as_ref())
        .await
        .map_err(|e| match e {
            AssignmentError::WrongHost => invalid(e.to_string()),
            _ => CommandError::new(ErrorCode::StoreFailed, e.to_string()),
        })
}

#[cfg(test)]
mod tests;

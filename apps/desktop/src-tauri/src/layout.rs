// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The device layout over IPC (ADR 0042): which branches of the sidebar
//! tree are open. Only the desktop class exists until a phone build ships.

use serde::{Deserialize, Serialize};
use specta::Type;
use tauminus_app::layout::{DeviceLayouts, LayoutError};
use tauminus_app::state::DeviceClass;
use tauminus_domain::tree::{OpenBranches, TreeNode};
use tauminus_domain::{HostId, HostRef, ProjectId};
use tauri::State;

use crate::ipc::{CommandError, ErrorCode};
use crate::projects::invalid;

/// The device layouts, or why `state.db` could not be opened.
pub(crate) enum LayoutsState {
    Ready(DeviceLayouts),
    Unavailable(String),
}

impl LayoutsState {
    fn layouts(&self) -> Result<&DeviceLayouts, CommandError> {
        match self {
            Self::Ready(layouts) => Ok(layouts),
            Self::Unavailable(reason) => {
                Err(CommandError::new(ErrorCode::StoreFailed, reason.clone()))
            }
        }
    }
}

/// A branch of the sidebar tree. A host with no id is This computer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub(crate) enum TreeNodeSpec {
    Host { id: Option<String> },
    Project { id: String },
}

/// Which branches are open: hosts follow `hostsOpen` and tab lists follow
/// `projectsOpen`, except the nodes in `flipped`, which take the opposite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OpenBranchesSpec {
    hosts_open: bool,
    projects_open: bool,
    flipped: Vec<TreeNodeSpec>,
}

fn spec_of(branches: &OpenBranches) -> OpenBranchesSpec {
    OpenBranchesSpec {
        hosts_open: branches.hosts_open(),
        projects_open: branches.projects_open(),
        flipped: branches
            .flipped()
            .iter()
            .map(|node| match node {
                TreeNode::Host(HostRef::Local) => TreeNodeSpec::Host { id: None },
                TreeNode::Host(HostRef::Saved(id)) => TreeNodeSpec::Host {
                    id: Some(id.to_string()),
                },
                TreeNode::Project(id) => TreeNodeSpec::Project { id: id.to_string() },
            })
            .collect(),
    }
}

fn branches_of(spec: OpenBranchesSpec) -> Result<OpenBranches, CommandError> {
    let flipped = spec
        .flipped
        .into_iter()
        .map(|node| {
            Ok(match node {
                TreeNodeSpec::Host { id: None } => TreeNode::Host(HostRef::Local),
                TreeNodeSpec::Host { id: Some(id) } => {
                    TreeNode::Host(HostRef::Saved(HostId::parse(&id).map_err(invalid)?))
                }
                TreeNodeSpec::Project { id } => {
                    TreeNode::Project(ProjectId::parse(&id).map_err(invalid)?)
                }
            })
        })
        .collect::<Result<Vec<_>, CommandError>>()?;
    OpenBranches::new(spec.hosts_open, spec.projects_open, flipped).map_err(invalid)
}

impl From<LayoutError> for CommandError {
    fn from(error: LayoutError) -> Self {
        CommandError::new(ErrorCode::StoreFailed, error.to_string())
    }
}

/// The open branches of the sidebar tree on this device. Hosts open and
/// tab lists closed when nothing was saved or the save cannot be read.
#[tauri::command]
#[specta::specta]
pub(crate) async fn layout_open_branches(
    state: State<'_, LayoutsState>,
) -> Result<OpenBranchesSpec, CommandError> {
    let branches = state
        .layouts()?
        .open_branches(DeviceClass::Desktop)
        .await
        .map_err(|e| CommandError::new(ErrorCode::StoreFailed, e.to_string()))?;
    Ok(spec_of(&branches))
}

/// Saves the open branches of the sidebar tree on this device. At most 512
/// nodes in `flipped`, none twice.
#[tauri::command]
#[specta::specta]
pub(crate) async fn layout_save_open_branches(
    state: State<'_, LayoutsState>,
    branches: OpenBranchesSpec,
) -> Result<(), CommandError> {
    let branches = branches_of(branches)?;
    state
        .layouts()?
        .save_open_branches(DeviceClass::Desktop, &branches)
        .await?;
    Ok(())
}

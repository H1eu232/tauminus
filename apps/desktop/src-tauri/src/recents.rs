// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The projects used last on this device over IPC (ADR 0042), for the
//! Start screen. Ids only: the view reads the rest from the project list.

use tauminus_app::recents::Recents;
use tauminus_domain::ProjectId;
use tauri::State;

use crate::ipc::{CommandError, ErrorCode};
use crate::projects::invalid;

/// The recent projects, or why `state.db` could not be opened.
pub(crate) enum RecentsState {
    Ready(Recents),
    Unavailable(String),
}

impl RecentsState {
    fn recents(&self) -> Result<&Recents, CommandError> {
        match self {
            Self::Ready(recents) => Ok(recents),
            Self::Unavailable(reason) => {
                Err(CommandError::new(ErrorCode::StoreFailed, reason.clone()))
            }
        }
    }
}

fn store_failed(error: impl std::fmt::Display) -> CommandError {
    CommandError::new(ErrorCode::StoreFailed, error.to_string())
}

/// Removes a project from the device's recent list.
#[tauri::command]
#[specta::specta]
pub(crate) async fn recent_project_forget(
    state: State<'_, RecentsState>,
    project: String,
) -> Result<(), CommandError> {
    let project = ProjectId::parse(&project).map_err(invalid)?;
    state
        .recents()?
        .forget_project(&project)
        .await
        .map_err(store_failed)
}

/// The ids of the projects used last on this device, newest first, at
/// most 50. Home is never listed.
#[tauri::command]
#[specta::specta]
pub(crate) async fn recent_projects(
    state: State<'_, RecentsState>,
) -> Result<Vec<String>, CommandError> {
    let projects = state.recents()?.projects().await.map_err(store_failed)?;
    Ok(projects
        .into_iter()
        .map(|p| p.as_str().to_owned())
        .collect())
}

/// Puts a project first among the recent ones. Home is not kept.
#[tauri::command]
#[specta::specta]
pub(crate) async fn recent_project_note(
    state: State<'_, RecentsState>,
    project: String,
) -> Result<(), CommandError> {
    let project = ProjectId::parse(&project).map_err(invalid)?;
    state
        .recents()?
        .note_project(&project)
        .await
        .map_err(store_failed)
}

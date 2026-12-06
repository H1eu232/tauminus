// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! IPC commands. Each one decodes its arguments, calls one use case, and maps
//! the result. No session logic lives here.

use std::path::PathBuf;
use std::sync::Arc;

use serde::Serialize;
use specta::Type;
use tauminus_app::{LocalShells, ProjectsError, SessionManager, UnknownShell};
use tauminus_domain::{LocalShell, ProjectError, ProjectId, TerminalSize};
use tauri::State;
use tauri::ipc::Channel;

use crate::ipc::{
    ChannelSink, CommandError, ErrorCode, GridSize, OutputChunk, SessionExit, SessionHandle,
};
use crate::projects::{ProjectsState, invalid};

/// Opens a local shell in the folder of `project`, a project of This
/// computer (`home` for Home). A folder that is gone refuses the shell; it
/// never opens somewhere else. Output arrives on `on_output`, and `on_exit`
/// fires once when the shell ends. Home opens the default shell when the
/// projects cannot be read or no home folder is known.
///
/// `shell` is the path of a shell [`local_shells`] lists, for this session
/// only; absent, the default shell. Any other path is refused.
#[tauri::command]
#[specta::specta]
#[expect(
    clippy::too_many_arguments,
    reason = "Tauri injects independent state and terminal channels into the IPC command"
)]
pub(crate) async fn session_open(
    shells: State<'_, LocalShells>,
    preflight: State<'_, crate::preflight::PreflightState>,
    projects: State<'_, ProjectsState>,
    project: String,
    size: GridSize,
    shell: Option<String>,
    folder: Option<String>,
    on_output: Channel<OutputChunk>,
    on_exit: Channel<SessionExit>,
) -> Result<SessionHandle, CommandError> {
    let size = TerminalSize::try_from(size)?;
    let project = ProjectId::parse(&project).map_err(invalid)?;
    let mut base = match folder {
        Some(folder) => restored_local_shell(&folder).await?,
        None => local_shell(&projects, &project).await?,
    };
    let mut shell = shell;
    if let Some(inventory) = preflight.local_for_launch().await {
        match crate::preflight::local_choice(&inventory, shell.as_deref()) {
            crate::preflight::LocalChoice::Shell(selected) => {
                base.program = Some(selected.path.clone());
                base.args = selected.args.clone();
                shell = None;
            }
            crate::preflight::LocalChoice::Native => {}
            crate::preflight::LocalChoice::Refused => {
                return Err(CommandError::new(
                    ErrorCode::InvalidArgument,
                    "no valid shell; run preflight again",
                ));
            }
        }
    }
    let shells = shells.inner().clone();
    let sink = ChannelSink {
        output: on_output,
        exit: on_exit,
    };
    // Finding the shells reads folders and spawning a process blocks for a
    // fork and exec; keep both off the async worker threads.
    let id = tauri::async_runtime::spawn_blocking(move || {
        let shell = shells.with_shell(base, shell.as_deref())?;
        Ok::<_, CommandError>(shells.open(&shell, size, sink)?)
    })
    .await
    .map_err(|e| CommandError::new(ErrorCode::Internal, e.to_string()))??;
    SessionHandle::try_from(id)
}

/// A shell This computer offers a new terminal.
#[derive(Debug, Clone, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LocalShellView {
    /// Where it is; what [`session_open`] takes as `shell`.
    pub(crate) path: String,
    /// The name a user knows it by, such as `zsh` or `pwsh`.
    pub(crate) name: String,
    /// The shell a terminal starts when none is picked.
    pub(crate) default: bool,
}

/// The inventory's shells, the default first. Empty when it has no usable shell facts,
/// so the caller falls back to the native discovery.
pub(crate) fn inventory_shell_views(
    inventory: &tauminus_domain::preflight::HostInventory,
) -> Vec<LocalShellView> {
    let default = match crate::preflight::local_choice(inventory, None) {
        crate::preflight::LocalChoice::Shell(shell) => Some(shell.path.as_str()),
        _ => None,
    };
    let mut views: Vec<_> = crate::preflight::usable_shells(inventory)
        .iter()
        .map(|s| LocalShellView {
            path: s.path.clone(),
            name: s.name.clone(),
            default: Some(s.path.as_str()) == default,
        })
        .collect();
    views.sort_by_key(|view| !view.default);
    views
}

/// The shells a new terminal on This computer may start, the default
/// first: the known shells found on `PATH` until the inventory lists them
/// (spec 7.2-R2). Nothing is run to find them.
#[tauri::command]
#[specta::specta]
pub(crate) async fn local_shells(
    shells: State<'_, LocalShells>,
    preflight: State<'_, crate::preflight::PreflightState>,
) -> Result<Vec<LocalShellView>, CommandError> {
    if let Some(inventory) = preflight.local_for_launch().await {
        let views = inventory_shell_views(&inventory);
        if !views.is_empty() {
            return Ok(views);
        }
    }
    let shells = shells.inner().clone();
    let found = tauri::async_runtime::spawn_blocking(move || shells.shells())
        .await
        .map_err(|e| CommandError::new(ErrorCode::Internal, e.to_string()))?;
    Ok(found
        .into_iter()
        .map(|shell| LocalShellView {
            path: shell.path,
            name: shell.name,
            default: shell.default,
        })
        .collect())
}

impl From<UnknownShell> for CommandError {
    fn from(error: UnknownShell) -> Self {
        Self::new(ErrorCode::InvalidArgument, error.to_string())
    }
}

/// Restores an explicitly saved local directory, including for a Home tab.
/// The PTY also receives that directory, so a removal after this check fails the spawn.
async fn restored_local_shell(folder: &str) -> Result<LocalShell, CommandError> {
    use tauminus_domain::{HostPath, OsFamily};
    let family = if cfg!(windows) {
        OsFamily::Windows
    } else {
        OsFamily::Posix
    };
    let path = HostPath::parse(family, folder)
        .map_err(|e| CommandError::new(ErrorCode::FolderUnavailable, e.to_string()))?;
    if path.is_network() {
        return Err(CommandError::new(
            ErrorCode::FolderUnavailable,
            "Choose a folder on This computer.",
        ));
    }
    let cwd = PathBuf::from(path.as_str());
    let _directory = tokio::fs::read_dir(&cwd).await.map_err(|e| {
        CommandError::new(
            ErrorCode::FolderUnavailable,
            format!("Could not open the saved folder {}: {e}", cwd.display()),
        )
    })?;
    Ok(LocalShell {
        cwd: Some(cwd),
        ..LocalShell::default()
    })
}

#[cfg(test)]
mod restore_tests {
    use super::*;

    #[tokio::test]
    async fn restoring_an_explicit_local_directory_never_falls_back_to_home() {
        let directory = std::env::temp_dir();
        let chosen = restored_local_shell(directory.to_str().unwrap())
            .await
            .unwrap();
        assert_eq!(chosen.cwd.as_deref(), Some(directory.as_path()));
        let missing = directory.join(format!(
            "tauminus-missing-restore-dir-{}",
            std::process::id()
        ));
        assert!(!missing.exists());
        for path in [missing.to_str().unwrap(), "relative"] {
            assert_eq!(
                restored_local_shell(path).await.unwrap_err().code,
                ErrorCode::FolderUnavailable
            );
        }
    }
}

/// The shell for `project`: started in its folder. Home opens even when
/// the projects cannot be read or the home folder is not known: the shell
/// then starts where a shell starts by default, which is the same folder.
/// Every other project needs the store and its folder.
pub(crate) async fn local_shell(
    projects: &ProjectsState,
    project: &ProjectId,
) -> Result<LocalShell, CommandError> {
    let ready = match projects.projects() {
        Ok(ready) => ready,
        Err(_) if project.is_home() => return Ok(LocalShell::default()),
        Err(e) => return Err(e),
    };
    match ready.shell_folder(project).await {
        Ok(folder) => Ok(LocalShell {
            cwd: Some(PathBuf::from(folder.as_str())),
            ..LocalShell::default()
        }),
        Err(ProjectsError::Project(ProjectError::NoSuch(_))) if project.is_home() => {
            Ok(LocalShell::default())
        }
        Err(e) => Err(e.into()),
    }
}

/// Sends text input: keystrokes, paste, or terminal replies.
#[tauri::command]
#[specta::specta]
pub(crate) async fn session_write(
    sessions: State<'_, Arc<SessionManager>>,
    id: SessionHandle,
    data: String,
) -> Result<(), CommandError> {
    Ok(sessions.write_text(id.into(), data).await?)
}

/// Sends bytes that are not valid UTF-8, such as legacy mouse reports.
#[tauri::command]
#[specta::specta]
pub(crate) async fn session_write_bytes(
    sessions: State<'_, Arc<SessionManager>>,
    id: SessionHandle,
    data: Vec<u8>,
) -> Result<(), CommandError> {
    Ok(sessions.write(id.into(), data).await?)
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn session_resize(
    sessions: State<'_, Arc<SessionManager>>,
    id: SessionHandle,
    size: GridSize,
) -> Result<(), CommandError> {
    Ok(sessions.resize(id.into(), size.try_into()?).await?)
}

/// Reports bytes the terminal view has finished parsing, for flow control.
#[tauri::command]
#[specta::specta]
#[expect(
    clippy::needless_pass_by_value,
    reason = "Tauri injects State by value into command handlers"
)]
pub(crate) fn session_acknowledge(
    sessions: State<'_, Arc<SessionManager>>,
    id: SessionHandle,
    bytes: u32,
) -> Result<(), CommandError> {
    let bytes = usize::try_from(bytes).unwrap_or(usize::MAX);
    Ok(sessions.acknowledge(id.into(), bytes)?)
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn session_close(
    sessions: State<'_, Arc<SessionManager>>,
    clipboard_gate: State<'_, Arc<tauminus_app::clipboard::ClipboardGate>>,
    id: SessionHandle,
) -> Result<(), CommandError> {
    let session_id = id.into();
    clipboard_gate.forget_session(session_id);
    // Settles once the session's permit is back: a pane that takes its place
    // at the session limit reserves only after this.
    Ok(sessions.close_and_wait(session_id).await?)
}

// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Projects over IPC. Each change returns the whole list, so the view never
//! holds a stale copy; a list is at most 2 000 projects.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use specta::Type;
use tauminus_app::avatars::Avatars;
use tauminus_app::ports::{BoxFuture, FolderProblem};
use tauminus_app::{
    BookLogins, ForgeLookup, GitInfo, LiveKey, Login, LoginSource, ProjectEntry, Projects,
    ProjectsError,
};
use tauminus_domain::forge::{Forge, GithubOwner};
use tauminus_domain::{HostId, HostRef, ProjectError, ProjectId, ProjectMoveTarget, ProjectOrigin};
use tauri::State;

use crate::ipc::{CommandError, ErrorCode};
use crate::sync::Gate;

/// The logins a project command uses on a saved host: the host book's,
/// each checked against the sync review list after it is read, as every
/// other use of a saved host is (ADR 0030). A host another device changed
/// is not connected to until it is reviewed.
pub(crate) struct GatedLogins {
    pub(crate) logins: BookLogins,
    pub(crate) gate: Gate,
}

impl LoginSource for GatedLogins {
    fn login<'a>(&'a self, host: &'a HostId) -> BoxFuture<'a, Result<Login, String>> {
        Box::pin(async move {
            let login = self.logins.login(host).await?;
            // After the read: a sync that saved what was read noted it first.
            self.gate
                .check_in(&self.logins.book, host)
                .await
                .map_err(|error| error.message)?;
            Ok(login)
        })
    }

    /// The book's key, which reads no vault, checked as a login is: a live
    /// connection to a host changed since is not used until it is reviewed.
    fn live_key<'a>(&'a self, host: &'a HostId) -> BoxFuture<'a, Result<LiveKey, String>> {
        Box::pin(async move {
            let key = self.logins.live_key(host).await?;
            let revisions = self.gate.sign_in_changes(host, key.identity.as_ref());
            let key = key.with_sign_in_sources(revisions);
            self.gate
                .check_in(&self.logins.book, host)
                .await
                .map_err(|error| error.message)?;
            Ok(key)
        })
    }
}

/// The projects, or why they could not be opened. A damaged file is kept as
/// it is and reported; the rest of the app works without projects.
pub(crate) enum ProjectsState {
    Ready(Arc<Projects>),
    Unavailable(String),
}

impl ProjectsState {
    pub(crate) fn projects(&self) -> Result<&Projects, CommandError> {
        match self {
            Self::Ready(projects) => Ok(projects),
            Self::Unavailable(reason) => {
                Err(CommandError::new(ErrorCode::StoreFailed, reason.clone()))
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub(crate) enum ProjectOriginView {
    Manual,
    Herdr { space: String },
    AssignSession,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProjectView {
    pub(crate) id: String,
    /// The saved host's id; `null` for This computer.
    pub(crate) host: Option<String>,
    /// `false` when the saved host was deleted. The project is kept.
    pub(crate) host_known: bool,
    pub(crate) path: String,
    pub(crate) name: String,
    pub(crate) origin: ProjectOriginView,
    /// Place among the stored projects of its host, from 0. Home is listed
    /// first and takes no place: its `order` is 0 and counts for nothing.
    pub(crate) order: u32,
    /// The Home project of This computer: it never moves or goes away.
    pub(crate) home: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GitView {
    pub(crate) root: String,
    /// `null` on a detached HEAD or a branch name over 256 characters.
    pub(crate) branch: Option<String>,
    /// The root holds the project folder as written. `false` for a symlinked
    /// folder or a root git reports elsewhere: show it as unconfirmed.
    pub(crate) confirmed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ProblemKind {
    Missing,
    NotADirectory,
    Unreadable,
    Unreachable,
}

/// Why a project's folder cannot be used now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProblemView {
    pub(crate) kind: ProblemKind,
    pub(crate) message: String,
}

/// The state of one project: whether its folder works, and its Git root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProjectCheck {
    pub(crate) problem: Option<ProblemView>,
    pub(crate) git: Option<GitView>,
}

/// A project just added.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AddedProjectView {
    pub(crate) projects: Vec<ProjectView>,
    pub(crate) added: ProjectView,
    /// `null` for a folder outside a repository, or when Git is missing.
    pub(crate) git: Option<GitView>,
}

/// How a project the user adds came to be.
#[derive(Debug, Clone, Copy, Default, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum AddOrigin {
    #[default]
    Manual,
    AssignSession,
}

#[derive(Debug, Clone, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProjectAddInput {
    /// A saved host's id; absent for This computer.
    #[serde(default)]
    pub(crate) host: Option<String>,
    pub(crate) path: String,
    /// Absent: the folder's last name.
    #[serde(default)]
    pub(crate) name: Option<String>,
    /// Absent: added manually.
    #[serde(default)]
    pub(crate) origin: Option<AddOrigin>,
}

pub(crate) fn invalid(error: impl std::fmt::Display) -> CommandError {
    CommandError::new(ErrorCode::InvalidArgument, error.to_string())
}

impl From<ProjectsError> for CommandError {
    fn from(error: ProjectsError) -> Self {
        let code = match &error {
            ProjectsError::Project(ProjectError::NoSuch(_)) | ProjectsError::NoSuchHost(_) => {
                ErrorCode::NotFound
            }
            ProjectsError::Project(ProjectError::TooMany | ProjectError::TooManyOnHost) => {
                ErrorCode::LimitReached
            }
            ProjectsError::Project(ProjectError::Home | ProjectError::HomeRemove)
            | ProjectsError::NotLocal(_) => ErrorCode::NotAllowed,
            ProjectsError::Folder(FolderProblem::Unreachable(_)) | ProjectsError::HostGone(_) => {
                ErrorCode::Unavailable
            }
            ProjectsError::Project(_) | ProjectsError::Folder(_) | ProjectsError::Id(_) => {
                ErrorCode::InvalidArgument
            }
            ProjectsError::Store(_) => ErrorCode::StoreFailed,
        };
        // A field error names its field first, so the form can place it.
        let text = error.to_string();
        let message = match error.field() {
            Some(field) if !text.starts_with(&format!("{field}: ")) => format!("{field}: {text}"),
            _ => text,
        };
        Self::new(code, message)
    }
}

pub(crate) fn view(entry: &ProjectEntry) -> ProjectView {
    let p = &entry.project;
    ProjectView {
        id: p.id.to_string(),
        host: match &p.host {
            HostRef::Local => None,
            HostRef::Saved(id) => Some(id.to_string()),
        },
        host_known: entry.host_known,
        path: p.path.as_str().to_owned(),
        name: p.name.as_str().to_owned(),
        origin: match &p.origin {
            ProjectOrigin::Manual => ProjectOriginView::Manual,
            ProjectOrigin::Herdr { space } => ProjectOriginView::Herdr {
                space: space.clone(),
            },
            ProjectOrigin::AssignSession => ProjectOriginView::AssignSession,
        },
        order: p.order,
        home: p.id.is_home(),
    }
}

fn git_view(git: &GitInfo) -> GitView {
    GitView {
        root: git.root.as_str().to_owned(),
        branch: git.branch.clone(),
        confirmed: git.confirmed,
    }
}

fn problem_view(problem: &FolderProblem) -> ProblemView {
    ProblemView {
        kind: match problem {
            FolderProblem::Missing => ProblemKind::Missing,
            FolderProblem::NotADirectory => ProblemKind::NotADirectory,
            FolderProblem::Unreadable(_) => ProblemKind::Unreadable,
            FolderProblem::Unreachable(_) => ProblemKind::Unreachable,
        },
        message: problem.to_string(),
    }
}

async fn views(projects: &Projects) -> Vec<ProjectView> {
    projects.list().await.iter().map(view).collect()
}

fn project_id(id: &str) -> Result<ProjectId, CommandError> {
    ProjectId::parse(id).map_err(invalid)
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn projects_list(
    state: State<'_, ProjectsState>,
) -> Result<Vec<ProjectView>, CommandError> {
    Ok(views(state.projects()?).await)
}

/// Adds a project after checking that the folder exists and can be listed,
/// and reads its Git root and branch. A folder that fails the check is an
/// `invalid_argument` error whose message starts with `path:`.
#[tauri::command]
#[specta::specta]
pub(crate) async fn project_add(
    state: State<'_, ProjectsState>,
    input: ProjectAddInput,
) -> Result<AddedProjectView, CommandError> {
    let projects = state.projects()?;
    let host = match input.host {
        None => HostRef::Local,
        Some(id) => HostRef::Saved(HostId::parse(&id).map_err(invalid)?),
    };
    let origin = match input.origin.unwrap_or_default() {
        AddOrigin::Manual => ProjectOrigin::Manual,
        AddOrigin::AssignSession => ProjectOrigin::AssignSession,
    };
    let added = projects
        .add(host, &input.path, input.name.as_deref(), origin)
        .await?;
    let entry = ProjectEntry {
        project: added.project,
        host_known: true,
    };
    Ok(AddedProjectView {
        projects: views(projects).await,
        added: view(&entry),
        git: added.git.as_ref().map(git_view),
    })
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn project_rename(
    state: State<'_, ProjectsState>,
    id: String,
    name: String,
) -> Result<Vec<ProjectView>, CommandError> {
    let projects = state.projects()?;
    projects.rename(&project_id(&id)?, &name).await?;
    Ok(views(projects).await)
}

/// Points a project at another folder after the same check as an add. Also
/// how the user chooses the path again when the folder moved.
#[tauri::command]
#[specta::specta]
pub(crate) async fn project_set_path(
    state: State<'_, ProjectsState>,
    id: String,
    path: String,
) -> Result<Vec<ProjectView>, CommandError> {
    let projects = state.projects()?;
    projects.set_path(&project_id(&id)?, &path).await?;
    Ok(views(projects).await)
}

/// Takes a project out of the list. Nothing runs on the host and nothing is
/// deleted there.
#[tauri::command]
#[specta::specta]
pub(crate) async fn project_remove(
    state: State<'_, ProjectsState>,
    id: String,
) -> Result<Vec<ProjectView>, CommandError> {
    let projects = state.projects()?;
    projects.remove(&project_id(&id)?).await?;
    Ok(views(projects).await)
}

/// Where a sidebar move places a project within its own host's list.
#[derive(Debug, Clone, Deserialize, Type)]
#[serde(rename = "ProjectMoveTarget", tag = "kind", rename_all = "camelCase")]
pub(crate) enum ProjectMoveTargetSpec {
    AfterHome,
    Before { id: String },
    After { id: String },
    StepUp,
    StepDown,
}

/// Outcome of a relative or keyboard project move.
#[derive(Debug, Clone, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProjectMoveResult {
    pub(crate) moved: bool,
    pub(crate) projects: Vec<ProjectView>,
}

/// Moves a project to `position` among the projects of its own host.
#[tauri::command]
#[specta::specta]
pub(crate) async fn project_move(
    state: State<'_, ProjectsState>,
    id: String,
    position: u32,
) -> Result<Vec<ProjectView>, CommandError> {
    let projects = state.projects()?;
    let position = usize::try_from(position).map_err(invalid)?;
    projects.move_to(&project_id(&id)?, position).await?;
    Ok(views(projects).await)
}

/// Moves a project relative to a sibling anchor or direction on its own host,
/// resolved under the same project lock as sync saves so a concurrent sync
/// cannot misplace it.
#[tauri::command]
#[specta::specta]
pub(crate) async fn project_move_relative(
    state: State<'_, ProjectsState>,
    id: String,
    target: ProjectMoveTargetSpec,
) -> Result<ProjectMoveResult, CommandError> {
    let projects = state.projects()?;
    let id = project_id(&id)?;
    let target = match target {
        ProjectMoveTargetSpec::AfterHome => ProjectMoveTarget::AfterHome,
        ProjectMoveTargetSpec::Before { id } => ProjectMoveTarget::Before(project_id(&id)?),
        ProjectMoveTargetSpec::After { id } => ProjectMoveTarget::After(project_id(&id)?),
        ProjectMoveTargetSpec::StepUp => ProjectMoveTarget::StepUp,
        ProjectMoveTargetSpec::StepDown => ProjectMoveTarget::StepDown,
    };
    let moved = projects.move_relative(&id, &target).await?;
    Ok(ProjectMoveResult {
        moved,
        projects: views(projects).await,
    })
}

/// Whether the project's folder works now, and its Git root and branch.
#[tauri::command]
#[specta::specta]
pub(crate) async fn project_check(
    state: State<'_, ProjectsState>,
    id: String,
) -> Result<ProjectCheck, CommandError> {
    let projects = state.projects()?;
    let id = project_id(&id)?;
    let problem = projects.problem(&id).await?;
    let git = if problem.is_none() {
        projects.git_of(&id).await?
    } else {
        None
    };
    Ok(ProjectCheck {
        problem: problem.as_ref().map(problem_view),
        git: git.as_ref().map(git_view),
    })
}

/// The forge of a project's `origin` remote. The remote itself stays in the
/// backend: it can hold a token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ForgeView {
    Github,
    Gitlab,
    Bitbucket,
}

impl From<&Forge> for ForgeView {
    fn from(forge: &Forge) -> Self {
        match forge {
            Forge::GitHub(_) => Self::Github,
            Forge::GitLab => Self::Gitlab,
            Forge::Bitbucket => Self::Bitbucket,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProjectForge {
    /// `null` for no remote, another forge, or a saved host that is not
    /// connected.
    pub(crate) forge: Option<ForgeView>,
    /// The GitHub owner, lower case, for a `github` forge.
    pub(crate) owner: Option<String>,
    /// `false` when a saved host is not connected: `forge` is then unknown,
    /// not absent.
    pub(crate) reachable: bool,
}

/// The forge of the project's `origin` remote, and the owner for GitHub.
/// On a saved host it asks only over a connection already open. A GitHub
/// owner is noted, so [`forge_avatar`] serves it.
#[tauri::command]
#[specta::specta]
pub(crate) async fn project_forge(
    state: State<'_, ProjectsState>,
    avatars: State<'_, Arc<Avatars>>,
    id: String,
) -> Result<ProjectForge, CommandError> {
    let found = state.projects()?.forge_of(&project_id(&id)?).await?;
    let (forge, reachable) = match found {
        ForgeLookup::Found(forge) => (forge, true),
        ForgeLookup::Unreachable => (None, false),
    };
    let owner = forge.as_ref().and_then(Forge::github_owner);
    if let Some(owner) = owner {
        avatars.note(owner);
    }
    Ok(ProjectForge {
        forge: forge.as_ref().map(ForgeView::from),
        owner: owner.map(ToString::to_string),
        reachable,
    })
}

/// A GitHub owner's avatar as a `data:` URL, fetched and cached by the
/// backend; `null` for an owner no project's remote named, with Show
/// repository avatars off, or while a failed fetch is remembered. The
/// webview never contacts the forge.
#[tauri::command]
#[specta::specta]
pub(crate) async fn forge_avatar(
    avatars: State<'_, Arc<Avatars>>,
    owner: String,
) -> Result<Option<String>, CommandError> {
    let owner = GithubOwner::parse(&owner)
        .ok_or_else(|| CommandError::new(ErrorCode::InvalidArgument, "not a GitHub owner"))?;
    Ok(avatars.avatar(&owner).await.map(|image| image.data_url()))
}

#[cfg(test)]
mod tests;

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
    BookLogins, Browse, BrowsedFolder, ForgeLookup, GitInfo, LiveKey, Login, LoginSource,
    PathRefusal, ProjectEntry, ProjectMark, Projects, ProjectsError,
};
use tauminus_domain::forge::{Forge, GithubOwner};
use tauminus_domain::{
    HostId, HostPath, HostRef, OsFamily, PathError, ProjectError, ProjectId, ProjectMoveTarget,
    ProjectOrigin,
};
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

/// Logs in to a saved host for the folder browser when that login asks a
/// question. `None` when the saved hosts could not be read.
pub(crate) struct ProjectLogins(pub(crate) Option<Arc<tauminus_app::SshHosts>>);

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
    TimedOut,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum FamilyView {
    Posix,
    Windows,
}

/// A project named next to a folder it already uses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProjectMarkView {
    pub(crate) id: String,
    pub(crate) name: String,
}

/// One step of the path above an opened folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CrumbView {
    /// The folder's own name; the whole root for a root.
    pub(crate) name: String,
    pub(crate) path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FolderView {
    /// As the host wrote it. Show it as text only.
    pub(crate) name: String,
    /// `null` when the name cannot be opened from here; `denied` says why.
    pub(crate) path: Option<String>,
    pub(crate) link: bool,
    pub(crate) denied: Option<String>,
    pub(crate) project: Option<ProjectMarkView>,
}

/// One opened folder of the folder browser.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BrowseView {
    pub(crate) family: FamilyView,
    pub(crate) path: String,
    /// `null` at a root.
    pub(crate) parent: Option<String>,
    /// From the root down to `path`.
    pub(crate) crumbs: Vec<CrumbView>,
    /// The project that already uses this folder.
    pub(crate) project: Option<ProjectMarkView>,
    /// Sorted by name, at most 5 000.
    pub(crate) folders: Vec<FolderView>,
    /// Folders found and not shown.
    pub(crate) more: u32,
    /// `false` when the host held too many entries to read them all, so
    /// folders may be neither shown nor counted.
    pub(crate) complete: bool,
    /// Links that were not followed, so they are not shown.
    pub(crate) links_skipped: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum PathReason {
    Empty,
    NotAbsolute,
    Other,
}

/// What the path field shows under a typed folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub(crate) enum PathCheckView {
    /// The folder can be used; `path` is how the host writes it.
    Ok { path: String },
    /// The text is not a path for this host.
    Invalid { reason: PathReason, message: String },
    /// Another project uses the folder.
    Taken { project: ProjectMarkView },
    /// The host was asked and said no, or did not answer.
    Problem { problem: ProblemView },
}

/// Whose folder a typed path is checked for.
#[derive(Debug, Clone, Deserialize, Type)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub(crate) enum CheckFor {
    /// A new project of a saved host, or of This computer when `host` is
    /// absent.
    Host {
        #[serde(default)]
        host: Option<String>,
    },
    /// A new folder for this project, on its own host. Its own folder passes.
    Project { id: String },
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
            ProjectsError::Folder(FolderProblem::TimedOut) => ErrorCode::TimedOut,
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
            FolderProblem::TimedOut => ProblemKind::TimedOut,
        },
        message: problem.to_string(),
    }
}

fn mark_view(mark: &ProjectMark) -> ProjectMarkView {
    ProjectMarkView {
        id: mark.id.to_string(),
        name: mark.name.clone(),
    }
}

fn crumb_view(path: &HostPath) -> CrumbView {
    CrumbView {
        name: path.file_name().unwrap_or(path.as_str()).to_owned(),
        path: path.as_str().to_owned(),
    }
}

fn folder_view(folder: &BrowsedFolder) -> FolderView {
    FolderView {
        name: folder.name.clone(),
        path: folder.path.as_ref().map(|p| p.as_str().to_owned()),
        link: folder.link,
        denied: folder.denied.clone(),
        project: folder.project.as_ref().map(mark_view),
    }
}

pub(crate) fn browse_view(browse: &Browse) -> BrowseView {
    BrowseView {
        family: match browse.path.family() {
            OsFamily::Posix => FamilyView::Posix,
            OsFamily::Windows => FamilyView::Windows,
        },
        path: browse.path.as_str().to_owned(),
        parent: browse.parent.as_ref().map(|p| p.as_str().to_owned()),
        crumbs: browse.crumbs.iter().map(crumb_view).collect(),
        project: browse.project.as_ref().map(mark_view),
        folders: browse.folders.iter().map(folder_view).collect(),
        more: u32::try_from(browse.more).unwrap_or(u32::MAX),
        complete: browse.complete,
        links_skipped: u32::try_from(browse.links_skipped).unwrap_or(u32::MAX),
    }
}

/// A refusal the field shows is a verdict; the rest are errors.
pub(crate) fn check_view(
    checked: Result<HostPath, PathRefusal>,
) -> Result<PathCheckView, CommandError> {
    Ok(match checked {
        Ok(path) => PathCheckView::Ok {
            path: path.as_str().to_owned(),
        },
        Err(PathRefusal::Invalid(error)) => PathCheckView::Invalid {
            reason: match error {
                PathError::Empty => PathReason::Empty,
                PathError::NotAbsolute => PathReason::NotAbsolute,
                _ => PathReason::Other,
            },
            message: error.to_string(),
        },
        Err(PathRefusal::Taken(mark)) => PathCheckView::Taken {
            project: mark_view(&mark),
        },
        Err(PathRefusal::Folder(problem)) => PathCheckView::Problem {
            problem: problem_view(&problem),
        },
        Err(PathRefusal::Projects(error)) => return Err((*error).into()),
    })
}

fn host_ref(host: Option<String>) -> Result<HostRef, CommandError> {
    Ok(match host {
        None => HostRef::Local,
        Some(id) => HostRef::Saved(HostId::parse(&id).map_err(invalid)?),
    })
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
    let host = host_ref(input.host)?;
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

/// The folders inside `path` on a host (absent: This computer), or inside
/// the account's home folder when `path` is absent. One listing per call; a
/// host that cannot be reached is `unavailable`.
#[tauri::command]
#[specta::specta]
pub(crate) async fn project_browse(
    state: State<'_, ProjectsState>,
    host: Option<String>,
    path: Option<String>,
) -> Result<BrowseView, CommandError> {
    let projects = state.projects()?;
    let browse = projects.browse(&host_ref(host)?, path.as_deref()).await?;
    Ok(browse_view(&browse))
}

/// Logs in to a saved host for browsing, with any question on `on_prompt`,
/// and keeps the connection for the browse and checks that follow. The
/// webview names the host by id; the login comes from the host book.
#[tauri::command]
#[specta::specta]
pub(crate) async fn project_connect(
    logins: State<'_, ProjectLogins>,
    broker: State<'_, Arc<crate::ssh::PromptBroker>>,
    host: String,
    on_prompt: tauri::ipc::Channel<crate::ssh::PromptRequest>,
) -> Result<(), CommandError> {
    let Some(hosts) = &logins.0 else {
        return Err(CommandError::new(
            ErrorCode::StoreFailed,
            "the saved hosts could not be read",
        ));
    };
    let host = host_ref(Some(host))?;
    let prompter = crate::ssh::prompter(&broker, on_prompt);
    hosts.connect(&host, prompter).await.map_err(|e| match e {
        tauminus_app::HostLoginError::Login(why) => CommandError::new(ErrorCode::NotFound, why),
        tauminus_app::HostLoginError::Connect(error) => crate::ssh::connect_failed(&error),
    })
}

/// Checks a typed folder without saving anything: valid for the host, not
/// another project's, and a folder the host lists.
#[tauri::command]
#[specta::specta]
pub(crate) async fn project_check_path(
    state: State<'_, ProjectsState>,
    target: CheckFor,
    path: String,
) -> Result<PathCheckView, CommandError> {
    let projects = state.projects()?;
    let checked = match target {
        CheckFor::Host { host } => projects.check_path(&host_ref(host)?, &path).await,
        CheckFor::Project { id } => projects.check_new_path(&project_id(&id)?, &path).await,
    };
    check_view(checked)
}

#[cfg(test)]
mod tests;

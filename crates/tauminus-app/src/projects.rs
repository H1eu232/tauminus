// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use tauminus_domain::forge::Forge;
use tauminus_domain::{
    HostId, HostPath, HostRef, HostsError, Label, OsFamily, PathError, Project, ProjectError,
    ProjectId, ProjectList, ProjectMoveTarget, ProjectOrigin, default_name,
};
use thiserror::Error;
use tokio::sync::{Mutex, watch};

use crate::hosts::HostBook;
use crate::ports::{
    ExecError, ExecRequest, FolderProblem, FolderScan, HostExec, HostFolders, ProjectStore,
    StoreError,
};

/// Output cap of the two `git` calls: a path and a branch name.
const GIT_OUTPUT: usize = 16 * 1024;
/// Deadline of a `git` call. A project add waits for it at most twice.
const GIT_TIMEOUT: Duration = Duration::from_secs(10);
/// Longest branch name shown.
const MAX_BRANCH: usize = 256;
/// Folders one browse returns; the rest are counted, and reached by typing
/// a path.
pub const BROWSE_LIMIT: usize = 5_000;
/// Bytes of names and paths one browse returns, so long names on a deep
/// path cannot make a reply of many megabytes. The rest are counted.
pub(crate) const BROWSE_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum ProjectsError {
    #[error(transparent)]
    Project(#[from] ProjectError),
    /// The folder cannot be used; the cause is in the problem.
    #[error("path: {0}")]
    Folder(FolderProblem),
    #[error("no saved host {0}")]
    NoSuchHost(HostId),
    /// A local shell asked for a project of a saved host.
    #[error("project {0} is not on This computer")]
    NotLocal(ProjectId),
    /// The project's saved host was deleted. The project is kept for when a
    /// host of that id comes back.
    #[error("the saved host {0} was deleted, so its folders cannot be reached")]
    HostGone(HostId),
    #[error(transparent)]
    Id(#[from] HostsError),
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl ProjectsError {
    /// The form field the error belongs to.
    #[must_use]
    pub fn field(&self) -> Option<&'static str> {
        match self {
            Self::Project(e) => e.field(),
            // A host that does not answer is not a fault of the path.
            Self::Folder(FolderProblem::Unreachable(_) | FolderProblem::TimedOut) => None,
            Self::Folder(_) => Some("path"),
            _ => None,
        }
    }
}

/// A project as the list shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectEntry {
    pub project: Project,
    /// `false` when its saved host was deleted. The project is kept, and
    /// comes back to life with a host of that id.
    pub host_known: bool,
}

/// The Git root and branch of a project folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitInfo {
    pub root: HostPath,
    /// `None` on a detached HEAD, or when the name is over 256 characters.
    pub branch: Option<String>,
    /// The root holds the project folder, as written. `false` when git
    /// reports a root elsewhere: a symlinked folder resolves so, and so does
    /// a hostile `core.worktree`, so the view must not treat it as the
    /// folder's own repository.
    pub confirmed: bool,
}

/// A project just added, with what Git said about its folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddedProject {
    pub project: Project,
    /// `None` when the folder is not in a repository, Git is not installed,
    /// or Git did not answer within 10 s. The project is saved before Git is
    /// asked and works either way, so the caller sees a finished add whose
    /// repository details are missing, never a half-added project.
    pub git: Option<GitInfo>,
}

/// One opened folder of the folder browser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Browse {
    pub path: HostPath,
    /// `None` at a root.
    pub parent: Option<HostPath>,
    /// From the root down to `path`.
    pub crumbs: Vec<HostPath>,
    /// The project that already uses `path`, if any.
    pub project: Option<ProjectMark>,
    /// Sorted by name, ignoring case; at most [`BROWSE_LIMIT`].
    pub folders: Vec<BrowsedFolder>,
    /// Folders found past [`BROWSE_LIMIT`] or [`BROWSE_BYTES`].
    pub more: usize,
    /// `false` when the host held more entries than one listing reads:
    /// some folders are neither shown nor counted.
    pub complete: bool,
    /// Links that were not followed, so they are not shown as folders.
    pub links_skipped: usize,
}

/// A project named next to a folder it already uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectMark {
    pub id: ProjectId,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowsedFolder {
    /// As the host named it: shown as text, never run.
    pub name: String,
    /// `None` when the name cannot name a folder from here; `denied` says
    /// why.
    pub path: Option<HostPath>,
    pub link: bool,
    /// Why it cannot be opened or chosen, when known before trying.
    pub denied: Option<String>,
    pub project: Option<ProjectMark>,
}

/// Why a typed folder cannot be used, each cause apart so the view can put
/// it at the right field and offer the right way out.
#[derive(Debug, Error)]
pub enum PathRefusal {
    #[error(transparent)]
    Invalid(#[from] PathError),
    /// Another project uses the folder; the view links to it.
    #[error("{} already uses this folder", .0.name)]
    Taken(ProjectMark),
    #[error(transparent)]
    Folder(FolderProblem),
    #[error(transparent)]
    Projects(#[from] Box<ProjectsError>),
}

/// The projects of every host, and This computer's Home project.
///
/// The writer's copy sits behind one async mutex, held for the copy, the save
/// and the publish of a change, so changes are serialized and a failed save
/// leaves the list as it was. Readers use the published snapshot (an
/// `Arc`, swapped after the save) and never wait for the two fsyncs. Calls
/// to the host (the folder check, `git`) run outside both. A change costs
/// O(n) for n at most 2 000, plus O(path length) for each path of the same
/// host it compares.
pub struct Projects {
    store: Arc<dyn ProjectStore>,
    folders: Arc<dyn HostFolders>,
    exec: Arc<dyn HostExec>,
    hosts: Arc<HostBook>,
    home: Option<Project>,
    /// The writer's copy. Held across the copy, the save and the publish of
    /// a change, so changes are serialized.
    list: Mutex<ProjectList>,
    /// What readers see: the list as last saved. A reader never waits for a
    /// save in flight.
    published: RwLock<Arc<ProjectList>>,
    revision: watch::Sender<u64>,
}

impl std::fmt::Debug for Projects {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Projects").finish_non_exhaustive()
    }
}

impl Projects {
    /// `home` is the home folder of This computer; without it the Home
    /// project is not listed.
    pub async fn open(
        store: Arc<dyn ProjectStore>,
        folders: Arc<dyn HostFolders>,
        exec: Arc<dyn HostExec>,
        hosts: Arc<HostBook>,
        home: Option<HostPath>,
    ) -> Result<Self, StoreError> {
        let list = store.load().await?;
        Ok(Self {
            store,
            folders,
            exec,
            hosts,
            // "Home" is a valid label, so this never drops the project.
            home: home.and_then(|path| {
                Some(Project {
                    id: ProjectId::home(),
                    host: HostRef::Local,
                    path,
                    name: Label::parse("Home").ok()?,
                    origin: ProjectOrigin::Manual,
                    order: 0,
                })
            }),
            published: RwLock::new(Arc::new(list.clone())),
            list: Mutex::new(list),
            revision: watch::Sender::new(0),
        })
    }

    pub(crate) fn snapshot(&self) -> Arc<ProjectList> {
        Arc::clone(
            &self
                .published
                .read()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }

    /// Bumped on every change to the list.
    pub fn changes(&self) -> watch::Receiver<u64> {
        self.revision.subscribe()
    }

    /// Saves the merged projects if the synced list still matches what was
    /// read, keeping any changes to This computer.
    ///
    /// # Errors
    /// An invalid list or a store failure.
    pub async fn replace_synced_if(
        &self,
        expected_synced: &[Project],
        merged_synced: Vec<Project>,
    ) -> Result<bool, ProjectsError> {
        let mut current = self.list.lock().await;
        if !current.synced().eq(expected_synced) {
            return Ok(false);
        }
        let mut next = current.clone();
        next.replace_synced(merged_synced)?;
        if next == *current {
            return Ok(true);
        }
        match self.save(&mut current, &next).await {
            Ok(()) => Ok(true),
            Err(ProjectsError::Store(StoreError::Conflict)) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Home first, then the stored projects by host and order.
    pub async fn list(&self) -> Vec<ProjectEntry> {
        let stored = self.snapshot();
        let inventory = self.hosts.reading().await;
        let known = |p: &Project| match &p.host {
            HostRef::Local => true,
            HostRef::Saved(id) => inventory.host(id).is_some(),
        };
        self.home
            .iter()
            .chain(stored.iter())
            .map(|p| ProjectEntry {
                host_known: known(p),
                project: p.clone(),
            })
            .collect()
    }

    /// Adds a project after checking that the folder exists and can be
    /// listed. Without a `name` the folder's last name is used.
    ///
    /// # Errors
    /// A path that is not valid for the host, a folder that is missing or
    /// unreadable (a field error on `path`), a folder the host already has
    /// as a project, Home included (naming it), or a limit.
    pub async fn add(
        &self,
        host: HostRef,
        path: &str,
        name: Option<&str>,
        origin: ProjectOrigin,
    ) -> Result<AddedProject, ProjectsError> {
        if let HostRef::Saved(id) = &host
            && self.hosts.reading().await.host(id).is_none()
        {
            return Err(ProjectsError::NoSuchHost(id.clone()));
        }
        let family = self
            .folders
            .family(&host)
            .await
            .map_err(ProjectsError::Folder)?;
        let path = HostPath::parse(family, path).map_err(ProjectError::from)?;
        let name = match name.map(str::trim).filter(|n| !n.is_empty()) {
            Some(name) => Label::parse(name).map_err(ProjectError::from)?,
            None => Label::parse(&default_name(&path)).map_err(ProjectError::from)?,
        };
        self.check_folder(&host, &path, None).await?;
        let id = ProjectId::parse(&self.store.new_id())?;
        let added = Project {
            id: id.clone(),
            host: host.clone(),
            path: path.clone(),
            name: name.clone(),
            origin: origin.clone(),
            order: 0,
        };
        let next = self
            .edit(|list| list.add(id, host.clone(), path.clone(), name, origin))
            .await?;
        let project = next.get(&added.id).cloned().unwrap_or(added);
        let git = self.git(&host, &path).await;
        Ok(AddedProject { project, git })
    }

    /// The checks a folder passes before it is a project's: no network
    /// share on This computer (a probe would reach out with the user's
    /// credentials), no other project (or Home) with it, and a folder the
    /// host lists. Refusals come before the round trip to the host.
    async fn check_folder(
        &self,
        host: &HostRef,
        path: &HostPath,
        except: Option<&ProjectId>,
    ) -> Result<(), ProjectsError> {
        if *host == HostRef::Local && path.is_network() {
            return Err(ProjectError::Path(PathError::Network).into());
        }
        if let Some(home) = &self.home
            && home.host == *host
            && home.path == *path
            && except != Some(&home.id)
        {
            return Err(ProjectError::Duplicate {
                name: home.name.as_str().to_owned(),
            }
            .into());
        }
        let list = self.snapshot();
        let other = match except {
            Some(id) => list.other_with_path(host, path, id),
            None => list.with_path(host, path),
        };
        if let Some(other) = other {
            return Err(ProjectError::Duplicate {
                name: other.name.as_str().to_owned(),
            }
            .into());
        }
        self.folders
            .probe(host, path)
            .await
            .map_err(ProjectsError::Folder)
    }

    /// Every project of `host`, Home included, by folder. O(n), n ≤ 2 000.
    fn by_path(&self, host: &HostRef) -> std::collections::HashMap<HostPath, ProjectMark> {
        let list = self.snapshot();
        self.home
            .iter()
            .chain(list.iter())
            .filter(|p| p.host == *host)
            .map(|p| {
                (
                    p.path.clone(),
                    ProjectMark {
                        id: p.id.clone(),
                        name: p.name.as_str().to_owned(),
                    },
                )
            })
            .collect()
    }

    /// The folders inside `path` on `host`, or inside the account's home
    /// folder when `path` is `None`. One listing per call. Names the host
    /// wrote are joined as one path segment each, so none can climb out of
    /// the folder, and a name that cannot be joined is shown denied.
    ///
    /// O(m log m) for the m ≤ [`crate::ports::MAX_SCAN`] folders the host
    /// returns, plus O(n) for the n projects of the host.
    ///
    /// # Errors
    /// An unknown saved host, a path that is not valid for the host, or a
    /// folder that cannot be listed (its cause in the problem).
    pub async fn browse(
        &self,
        host: &HostRef,
        path: Option<&str>,
    ) -> Result<Browse, ProjectsError> {
        if let Some(gone) = self.gone_host(host).await {
            return Err(ProjectsError::NoSuchHost(gone));
        }
        let path = match path {
            Some(text) => {
                let family = self
                    .folders
                    .family(host)
                    .await
                    .map_err(ProjectsError::Folder)?;
                HostPath::parse(family, text).map_err(ProjectError::from)?
            }
            None => self
                .folders
                .home(host)
                .await
                .map_err(ProjectsError::Folder)?,
        };
        if *host == HostRef::Local && path.is_network() {
            return Err(ProjectError::Path(PathError::Network).into());
        }
        let scan = self
            .folders
            .list(host, &path)
            .await
            .map_err(ProjectsError::Folder)?;
        Ok(self.browsed(host, path, scan))
    }

    fn browsed(&self, host: &HostRef, path: HostPath, scan: FolderScan) -> Browse {
        let projects = self.by_path(host);
        let mut found = scan.folders;
        // Sort and cut first, so only the folders shown are joined: a sort of
        // n names is O(n log n) and the joins are O(BROWSE_LIMIT).
        found.sort_by_cached_key(|f| (f.name.to_lowercase(), f.name.clone()));
        let total = found.len();
        let mut bytes = 0usize;
        let mut folders = Vec::with_capacity(total.min(BROWSE_LIMIT));
        for found in found.into_iter().take(BROWSE_LIMIT) {
            // Each folder carries its name and its path to the webview.
            let cost = 2 * found.name.len() + path.as_str().len() + 1;
            if bytes + cost > BROWSE_BYTES {
                break;
            }
            bytes += cost;
            let joined = if found.exact_name {
                path.join(&found.name).map_err(|e| e.to_string())
            } else {
                Err("the name is not valid text, so it cannot be opened from here".to_owned())
            };
            let (at, denied) = match joined {
                Ok(p) => (Some(p), found.denied),
                Err(why) => (None, Some(why)),
            };
            folders.push(BrowsedFolder {
                project: at.as_ref().and_then(|p| projects.get(p).cloned()),
                name: found.name,
                path: at,
                link: found.link,
                denied,
            });
        }
        Browse {
            parent: path.parent(),
            crumbs: path.ancestors(),
            project: projects.get(&path).cloned(),
            path,
            more: total - folders.len(),
            folders,
            complete: scan.complete,
            links_skipped: scan.links_skipped,
        }
    }

    /// Checks a typed folder for a new project of `host`: valid for the
    /// host, not a project yet, and a folder the host lists. Nothing is
    /// saved. Local refusals come before the round trip to the host.
    ///
    /// # Errors
    /// The refusal, with its cause apart.
    pub async fn check_path(&self, host: &HostRef, path: &str) -> Result<HostPath, PathRefusal> {
        if let Some(gone) = self.gone_host(host).await {
            return Err(Box::new(ProjectsError::NoSuchHost(gone)).into());
        }
        let family = self
            .folders
            .family(host)
            .await
            .map_err(PathRefusal::Folder)?;
        let path = HostPath::parse(family, path)?;
        self.check_free(host, &path, None).await?;
        Ok(path)
    }

    /// The same check for a new folder of project `id`, which may keep its
    /// own folder.
    ///
    /// # Errors
    /// The refusal, with its cause apart.
    pub async fn check_new_path(
        &self,
        id: &ProjectId,
        path: &str,
    ) -> Result<HostPath, PathRefusal> {
        let project = self.find(id).map_err(Box::new)?;
        if id.is_home() {
            return Err(Box::new(ProjectsError::from(ProjectError::Home)).into());
        }
        if let Some(gone) = self.gone_host(&project.host).await {
            return Err(Box::new(ProjectsError::HostGone(gone)).into());
        }
        let path = HostPath::parse(project.path.family(), path)?;
        self.check_free(&project.host, &path, Some(id)).await?;
        Ok(path)
    }

    async fn check_free(
        &self,
        host: &HostRef,
        path: &HostPath,
        except: Option<&ProjectId>,
    ) -> Result<(), PathRefusal> {
        if *host == HostRef::Local && path.is_network() {
            return Err(PathError::Network.into());
        }
        if let Some(taken) = self.by_path(host).remove(path)
            && except != Some(&taken.id)
        {
            return Err(PathRefusal::Taken(taken));
        }
        self.folders
            .probe(host, path)
            .await
            .map_err(PathRefusal::Folder)
    }

    /// The saved host a project names, when it was deleted.
    async fn gone_host(&self, host: &HostRef) -> Option<HostId> {
        match host {
            HostRef::Saved(id) if self.hosts.reading().await.host(id).is_none() => Some(id.clone()),
            _ => None,
        }
    }

    pub async fn rename(&self, id: &ProjectId, name: &str) -> Result<(), ProjectsError> {
        let name = Label::parse(name).map_err(ProjectError::from)?;
        self.edit(|list| list.rename(id, name)).await?;
        Ok(())
    }

    /// Points a project at another folder of its host, after the same
    /// check as an add. Works for a project whose folder is gone, which is
    /// how the user chooses the path again.
    pub async fn set_path(&self, id: &ProjectId, path: &str) -> Result<Project, ProjectsError> {
        let project = self.find(id)?;
        if id.is_home() {
            return Err(ProjectError::Home.into());
        }
        let path = HostPath::parse(project.path.family(), path).map_err(ProjectError::from)?;
        // A twin that keeps its own folder asks nothing of the host.
        if path != project.path {
            if let Some(gone) = self.gone_host(&project.host).await {
                return Err(ProjectsError::HostGone(gone));
            }
            self.check_folder(&project.host, &path, Some(id)).await?;
        }
        let next = self.edit(|list| list.set_path(id, path)).await?;
        next.get(id)
            .cloned()
            .ok_or_else(|| ProjectError::NoSuch(id.clone()).into())
    }

    /// Takes a project out of the list. Nothing runs on the host and
    /// nothing is deleted there.
    pub async fn remove(&self, id: &ProjectId) -> Result<(), ProjectsError> {
        self.edit(|list| list.remove(id).map(drop)).await?;
        Ok(())
    }

    /// Moves a project to `position` among its host's projects.
    pub async fn move_to(&self, id: &ProjectId, position: usize) -> Result<(), ProjectsError> {
        self.edit(|list| list.move_to(id, position)).await?;
        Ok(())
    }

    /// Moves a project relative to a sibling anchor, resolved under the same
    /// lock as sync saves so a concurrent sync cannot misplace the drop.
    /// Skips disk writes and revision bumps when the move is a no-op.
    pub async fn move_relative(
        &self,
        id: &ProjectId,
        target: &ProjectMoveTarget,
    ) -> Result<bool, ProjectsError> {
        let mut current = self.list.lock().await;
        let mut next = current.clone();
        if !next.move_relative(id, target)? {
            return Ok(false);
        }
        self.save(&mut current, &next).await?;
        Ok(true)
    }

    /// Why the folder cannot be used now (moved, deleted, lost its
    /// permissions, host unreachable or deleted), or `None` when it can.
    pub async fn problem(&self, id: &ProjectId) -> Result<Option<FolderProblem>, ProjectsError> {
        let project = self.find(id)?;
        if let Some(gone) = self.gone_host(&project.host).await {
            return Ok(Some(FolderProblem::Unreachable(format!(
                "the saved host {gone} was deleted"
            ))));
        }
        Ok(self.folders.probe(&project.host, &project.path).await.err())
    }

    /// The folder a local shell of project `id` starts in, checked now: a
    /// shell never starts somewhere else in place of a folder that is gone.
    ///
    /// # Errors
    /// No such project, a project of a saved host, or a folder that is
    /// missing or cannot be listed.
    pub async fn shell_folder(&self, id: &ProjectId) -> Result<HostPath, ProjectsError> {
        let project = self.find(id)?;
        if project.host != HostRef::Local {
            return Err(ProjectsError::NotLocal(id.clone()));
        }
        self.folders
            .probe(&project.host, &project.path)
            .await
            .map_err(ProjectsError::Folder)?;
        Ok(project.path)
    }

    /// The Git root and branch of a project's folder. `None` for a folder
    /// outside a repository, Git missing, or a host that does not answer.
    pub async fn git_of(&self, id: &ProjectId) -> Result<Option<GitInfo>, ProjectsError> {
        let project = self.find(id)?;
        Ok(self.git(&project.host, &project.path).await)
    }

    /// The forge of the project's `origin` remote: the URL `git fetch`
    /// uses, which `git remote get-url origin` prints. With several
    /// `remote.origin.url` values that is the first one (a single-value
    /// config read gives the last), with `url.<base>.insteadOf` applied, and
    /// a `pushurl` plays no part. On a saved host the call runs only over a
    /// connection already open: a tree row asking for its mark never logs
    /// in (EPIC rule N1). `Found(None)` for no remote, another host or Git
    /// missing (or older than 2.7, which has no `get-url`); `Unreachable`
    /// for a host that is not connected or did not answer, where the forge
    /// is unknown.
    pub async fn forge_of(&self, id: &ProjectId) -> Result<ForgeLookup, ProjectsError> {
        let project = self.find(id)?;
        let live_only = project.host != HostRef::Local;
        let remote = self
            .git_line_or_unreachable(
                &project.host,
                &project.path,
                &["remote", "get-url", "origin"],
                live_only,
            )
            .await;
        Ok(match remote {
            Ok(line) => ForgeLookup::Found(line.as_deref().and_then(Forge::of_remote)),
            Err(_) => ForgeLookup::Unreachable,
        })
    }

    /// Reads the current stored project without probing its folder.
    pub fn find(&self, id: &ProjectId) -> Result<Project, ProjectsError> {
        if let Some(home) = self.home.as_ref().filter(|_| id.is_home()) {
            return Ok(home.clone());
        }
        self.snapshot()
            .get(id)
            .cloned()
            .ok_or_else(|| ProjectError::NoSuch(id.clone()).into())
    }

    /// Applies `change` to a copy, saves it, then publishes it.
    async fn edit(
        &self,
        change: impl FnOnce(&mut ProjectList) -> Result<(), ProjectError>,
    ) -> Result<ProjectList, ProjectsError> {
        let mut current = self.list.lock().await;
        let mut next = current.clone();
        change(&mut next)?;
        self.save(&mut current, &next).await?;
        Ok(next)
    }

    async fn save(
        &self,
        current: &mut ProjectList,
        next: &ProjectList,
    ) -> Result<(), ProjectsError> {
        match self.store.save(next).await {
            Ok(()) => {}
            Err(StoreError::Conflict) => {
                // Take the other window's list, so the next try builds on it.
                *current = self.store.load().await?;
                self.publish(current);
                self.revision.send_modify(|r| *r += 1);
                return Err(StoreError::Conflict.into());
            }
            Err(e) => return Err(e.into()),
        }
        current.clone_from(next);
        self.publish(current);
        self.revision.send_modify(|r| *r += 1);
        Ok(())
    }

    fn publish(&self, list: &ProjectList) {
        *self
            .published
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Arc::new(list.clone());
    }

    /// Two `git -C <folder>` calls run together, so the wait is one
    /// deadline: the top level and the branch. Any failure, a missing `git`
    /// included, gives `None`; a branch that cannot be read gives the root
    /// alone.
    async fn git(&self, host: &HostRef, path: &HostPath) -> Option<GitInfo> {
        // Whatever the adapter does, the wait ends at one deadline, and each
        // call keeps what it got: a branch that does not come leaves the
        // confirmed root, and a root that does not come leaves nothing to
        // show (the branch of an unknown repository is no use).
        let deadline = tokio::time::Instant::now() + GIT_TIMEOUT;
        let (root, branch) = tokio::join!(
            tokio::time::timeout_at(
                deadline,
                self.git_line(host, path, &["rev-parse", "--show-toplevel"])
            ),
            tokio::time::timeout_at(
                deadline,
                self.git_line(host, path, &["symbolic-ref", "--short", "-q", "HEAD"])
            ),
        );
        let root = parse_root(path.family(), &root.ok()??)?;
        let branch = branch
            .ok()
            .flatten()
            .filter(|b| b.chars().count() <= MAX_BRANCH);
        let confirmed = path.within(&root);
        Some(GitInfo {
            root,
            branch,
            confirmed,
        })
    }

    /// The first line `git -C <path> <git_args>` prints, when it exits 0
    /// with all its output and the line is text without control characters.
    ///
    /// Git runs without the repository's own settings that could run code
    /// (no fsmonitor, no hooks), without optional locks, and without the
    /// caller's `GIT_*` variables that move the repository or its config.
    async fn git_line(&self, host: &HostRef, path: &HostPath, git_args: &[&str]) -> Option<String> {
        self.git_line_with(host, path, git_args, false).await
    }

    /// As [`git_line`](Self::git_line); `live_only` never logs in to a
    /// saved host.
    async fn git_line_with(
        &self,
        host: &HostRef,
        path: &HostPath,
        git_args: &[&str],
        live_only: bool,
    ) -> Option<String> {
        self.git_line_or_unreachable(host, path, git_args, live_only)
            .await
            .ok()
            .flatten()
    }

    /// As [`git_line_with`](Self::git_line_with), telling a host that did
    /// not answer (`Err`) from a command that printed no line (`Ok(None)`).
    async fn git_line_or_unreachable(
        &self,
        host: &HostRef,
        path: &HostPath,
        git_args: &[&str],
        live_only: bool,
    ) -> Result<Option<String>, ExecError> {
        let null = match path.family() {
            OsFamily::Posix => "/dev/null",
            OsFamily::Windows => "NUL",
        };
        // `path` is absolute, so it can never be read as an option.
        let mut command: Vec<String> = [
            "git",
            "-c",
            "core.fsmonitor=false",
            "-c",
            &format!("core.hooksPath={null}"),
            "--no-optional-locks",
            "-C",
            path.as_str(),
        ]
        .iter()
        .map(|a| (*a).to_owned())
        .collect();
        command.extend(git_args.iter().map(|a| (*a).to_owned()));
        let mut request = ExecRequest::new(command).limited(GIT_OUTPUT, GIT_TIMEOUT);
        request.env = vec![
            ("GIT_TERMINAL_PROMPT".to_owned(), "0".to_owned()),
            ("GIT_OPTIONAL_LOCKS".to_owned(), "0".to_owned()),
        ];
        request.env_remove = GIT_SCRUB.iter().map(|n| (*n).to_owned()).collect();
        request.live_only = live_only;
        let output = self.exec.run(host, request).await?;
        if output.code != Some(0) || output.truncated {
            return Ok(None);
        }
        let Ok(text) = std::str::from_utf8(&output.stdout) else {
            return Ok(None);
        };
        let Some(line) = text.lines().next().map(|l| l.trim_end_matches('\r')) else {
            return Ok(None);
        };
        Ok((!line.is_empty() && !line.chars().any(char::is_control)).then(|| line.to_owned()))
    }
}

/// What [`Projects::forge_of`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForgeLookup {
    /// The forge of the `origin` remote; `None` for none or another forge.
    Found(Option<Forge>),
    /// The host did not answer: the forge is unknown.
    Unreachable,
}

/// Inherited variables that move git's repository, config or helpers.
const GIT_SCRUB: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_PREFIX",
    "GIT_CONFIG*",
    "GIT_SSH",
    "GIT_SSH_COMMAND",
    "GIT_EXTERNAL_DIFF",
    "GIT_ASKPASS",
    "GIT_EXEC_PATH",
];

/// A root as git prints it. On a Windows family, git built for MSYS or
/// Cygwin prints `/c/Work/x` for `C:\Work\x`.
fn parse_root(family: OsFamily, text: &str) -> Option<HostPath> {
    if family == OsFamily::Windows {
        let b = text.as_bytes();
        if b.len() >= 2
            && b[0] == b'/'
            && b[1].is_ascii_alphabetic()
            && (b.len() == 2 || b[2] == b'/')
        {
            let drive = char::from(b[1]).to_ascii_uppercase();
            let rest = text.get(2..).unwrap_or_default();
            return HostPath::parse(
                family,
                &format!("{drive}:{}", if rest.is_empty() { "/" } else { rest }),
            )
            .ok();
        }
    }
    HostPath::parse(family, text).ok()
}

#[cfg(test)]
mod tests;

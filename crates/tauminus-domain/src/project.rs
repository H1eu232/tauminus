// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Projects: a folder on a host, with a name, an origin and a place in the
//! host's list (spec 5, ADR 0036).
//!
//! A project names its host by id and never owns it: a project whose host
//! was deleted stays in the list, so it comes back with the host (ADR 0042).
//! The Home project of This computer is not stored; the use case adds it.
//! Its `order` is not part of any list: the list shows it first, and the
//! `order` of the stored projects of This computer counts from 0 without it.
//!
//! Projects of This computer are device-only. [`ProjectList::synced`] is what
//! sync reads (saved hosts' projects), and [`ProjectList::replace_synced`]
//! is how a merge writes back without touching them.

mod path;

use std::collections::BTreeSet;
use std::fmt;

use thiserror::Error;

use crate::hosts::{HostId, HostsError, Label};

pub use path::{HostPath, MAX_PATH, OsFamily, PathError};

/// Most projects in all.
pub const MAX_PROJECTS: usize = 2000;
/// Most projects on one host.
pub const MAX_PROJECTS_PER_HOST: usize = 512;
/// Longest project id and Herdr space name.
const MAX_ID: usize = 64;
const MAX_SPACE: usize = 128;
/// The id of the Home project of This computer. No stored project has it.
pub const HOME_ID: &str = "home";

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ProjectError {
    #[error("id {0:?} must be 1 to 64 letters, digits, '-' or '_'")]
    Id(String),
    #[error("{0:?} is reserved for the Home project")]
    ReservedId(String),
    #[error("name: {0}")]
    Name(#[from] HostsError),
    #[error("path: {0}")]
    Path(#[from] PathError),
    #[error("a Herdr space name is 1 to {MAX_SPACE} characters with no control characters")]
    Space,
    #[error("at most {MAX_PROJECTS} projects")]
    TooMany,
    #[error("at most {MAX_PROJECTS_PER_HOST} projects on one host")]
    TooManyOnHost,
    #[error("this folder is already the project {name:?}")]
    Duplicate { name: String },
    #[error("project {0} is listed twice")]
    DuplicateId(ProjectId),
    #[error("no project {0}")]
    NoSuch(ProjectId),
    #[error("the Home project cannot be renamed, moved or reordered")]
    Home,
    /// Removing Home: This computer's shells open in it.
    #[error("Home holds This computer's shells")]
    HomeRemove,
    #[error("project {0} is of This computer, which sync never carries")]
    LocalNotSynced(ProjectId),
    #[error("position {position} is past the {len} projects on the host")]
    Position { position: usize, len: usize },
}

impl ProjectError {
    /// The form field the error belongs to, for a field error in the view.
    #[must_use]
    pub fn field(&self) -> Option<&'static str> {
        match self {
            Self::Path(_) | Self::Duplicate { .. } => Some("path"),
            Self::Name(_) => Some("name"),
            _ => None,
        }
    }
}

/// Identifies one project.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProjectId(String);

impl ProjectId {
    /// O(n) in the length of the id.
    pub fn parse(text: &str) -> Result<Self, ProjectError> {
        let valid = !text.is_empty()
            && text.len() <= MAX_ID
            && text
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        if valid {
            Ok(Self(text.to_owned()))
        } else {
            Err(ProjectError::Id(text.to_owned()))
        }
    }

    /// The Home project's id.
    #[must_use]
    pub fn home() -> Self {
        Self(HOME_ID.to_owned())
    }

    #[must_use]
    pub fn is_home(&self) -> bool {
        self.0 == HOME_ID
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ProjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The machine a project lives on.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HostRef {
    /// This computer.
    Local,
    Saved(HostId),
}

/// How a project came to be. A tab's runtime is a separate fact (1-R12).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectOrigin {
    Manual,
    /// Discovered through Herdr, in the named space.
    Herdr {
        space: String,
    },
    /// Made from a path in Assign session.
    AssignSession,
}

impl ProjectOrigin {
    /// A Herdr origin with a checked space name.
    pub fn herdr(space: &str) -> Result<Self, ProjectError> {
        let valid = !space.is_empty()
            && space.chars().count() <= MAX_SPACE
            && !space.chars().any(char::is_control);
        if valid {
            Ok(Self::Herdr {
                space: space.to_owned(),
            })
        } else {
            Err(ProjectError::Space)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    pub id: ProjectId,
    pub host: HostRef,
    pub path: HostPath,
    pub name: Label,
    pub origin: ProjectOrigin,
    /// Place among the projects of the same host, from 0 and without gaps.
    pub order: u32,
}

/// The name a folder gets when the user gives none: its last name, cut to
/// the longest label, or the root's text.
#[must_use]
pub fn default_name(path: &HostPath) -> String {
    let text = path.file_name().unwrap_or_else(|| path.as_str());
    text.chars().take(crate::MAX_LABEL).collect()
}

/// Where a project move places the row within its own host's list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectMoveTarget {
    /// Right after the fixed Home project on This computer (position 0).
    AfterHome,
    /// Immediately before this sibling project on the same host.
    Before(ProjectId),
    /// Immediately after this sibling project on the same host.
    After(ProjectId),
    /// One slot earlier among its host's projects, resolved against current state.
    StepUp,
    /// One slot later among its host's projects, resolved against current state.
    StepDown,
}

/// The stored projects. Keeps the limits, one id each, one folder once per
/// host on every change, and `order` as 0..k per host.
///
/// Memory is O(n), n at most [`MAX_PROJECTS`]. A change scans the list once,
/// O(n), plus O(path length) for each path of the same host it compares.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectList {
    /// In display order: by host, then `order`.
    projects: Vec<Project>,
}

impl ProjectList {
    /// Checks what a file or a sync merge produced. Ids and limits are
    /// refused when broken. Two projects with one folder on a host are kept
    /// (two devices may have added it); `order` is repaired to 0..k per host,
    /// ties broken by id.
    pub fn new(mut projects: Vec<Project>) -> Result<Self, ProjectError> {
        if projects.len() > MAX_PROJECTS {
            return Err(ProjectError::TooMany);
        }
        let mut ids = BTreeSet::new();
        for p in &projects {
            if p.id.is_home() {
                return Err(ProjectError::ReservedId(p.id.to_string()));
            }
            if !ids.insert(p.id.clone()) {
                return Err(ProjectError::DuplicateId(p.id.clone()));
            }
        }
        projects.sort_by(|a, b| (&a.host, a.order, &a.id).cmp(&(&b.host, b.order, &b.id)));
        let mut list = Self { projects };
        list.renumber();
        for host in list.hosts() {
            if list.on_host(&host).count() > MAX_PROJECTS_PER_HOST {
                return Err(ProjectError::TooManyOnHost);
            }
        }
        Ok(list)
    }

    fn hosts(&self) -> BTreeSet<HostRef> {
        self.projects.iter().map(|p| p.host.clone()).collect()
    }

    fn renumber(&mut self) {
        let mut next = 0u32;
        for i in 0..self.projects.len() {
            if i == 0 || self.projects[i].host != self.projects[i - 1].host {
                next = 0;
            }
            self.projects[i].order = next;
            next += 1;
        }
    }

    pub fn len(&self) -> usize {
        self.projects.len()
    }

    pub fn is_empty(&self) -> bool {
        self.projects.is_empty()
    }

    /// In display order.
    pub fn iter(&self) -> impl Iterator<Item = &Project> {
        self.projects.iter()
    }

    pub fn get(&self, id: &ProjectId) -> Option<&Project> {
        self.projects.iter().find(|p| p.id == *id)
    }

    /// One host's projects in their order.
    pub fn on_host<'a>(&'a self, host: &'a HostRef) -> impl Iterator<Item = &'a Project> {
        self.projects.iter().filter(move |p| p.host == *host)
    }

    /// A project on `host` with this folder other than `except`.
    #[must_use]
    pub fn other_with_path(
        &self,
        host: &HostRef,
        path: &HostPath,
        except: &ProjectId,
    ) -> Option<&Project> {
        self.projects
            .iter()
            .find(|p| p.host == *host && p.path == *path && p.id != *except)
    }

    /// The projects sync reads: those of saved hosts. A project of This
    /// computer holds a path that means nothing on another device, so it
    /// never leaves this one (ADR 0030).
    pub fn synced(&self) -> impl Iterator<Item = &Project> {
        self.projects
            .iter()
            .filter(|p| matches!(p.host, HostRef::Saved(_)))
    }

    /// The projects of This computer: the device-only part of the file.
    pub fn local(&self) -> impl Iterator<Item = &Project> {
        self.projects.iter().filter(|p| p.host == HostRef::Local)
    }

    /// Replaces the synced projects with `synced` (a sync's merge) and keeps
    /// every project of This computer as it is. A project of This computer
    /// in `synced` is refused. O(n log n).
    pub fn replace_synced(&mut self, synced: Vec<Project>) -> Result<(), ProjectError> {
        let mut all: Vec<Project> = self.local().cloned().collect();
        for p in synced {
            if p.host == HostRef::Local {
                return Err(ProjectError::LocalNotSynced(p.id));
            }
            all.push(p);
        }
        *self = Self::new(all)?;
        Ok(())
    }

    /// The project on `host` with this folder, if any.
    #[must_use]
    pub fn with_path(&self, host: &HostRef, path: &HostPath) -> Option<&Project> {
        self.projects
            .iter()
            .find(|p| p.host == *host && p.path == *path)
    }

    /// Adds a project at the end of its host's list.
    ///
    /// # Errors
    /// The limits, a taken id, or a folder the host already has as a
    /// project: the error names that project.
    pub fn add(
        &mut self,
        id: ProjectId,
        host: HostRef,
        path: HostPath,
        name: Label,
        origin: ProjectOrigin,
    ) -> Result<(), ProjectError> {
        if id.is_home() {
            return Err(ProjectError::ReservedId(id.to_string()));
        }
        if self.get(&id).is_some() {
            return Err(ProjectError::DuplicateId(id));
        }
        if let Some(existing) = self.with_path(&host, &path) {
            return Err(ProjectError::Duplicate {
                name: existing.name.as_str().to_owned(),
            });
        }
        if self.projects.len() >= MAX_PROJECTS {
            return Err(ProjectError::TooMany);
        }
        let on_host = self.on_host(&host).count();
        if on_host >= MAX_PROJECTS_PER_HOST {
            return Err(ProjectError::TooManyOnHost);
        }
        let order = u32::try_from(on_host).unwrap_or(u32::MAX);
        let at = self
            .projects
            .iter()
            .rposition(|p| p.host <= host)
            .map_or(0, |i| i + 1);
        self.projects.insert(
            at,
            Project {
                id,
                host,
                path,
                name,
                origin,
                order,
            },
        );
        Ok(())
    }

    fn index(&self, id: &ProjectId) -> Result<usize, ProjectError> {
        if id.is_home() {
            return Err(ProjectError::Home);
        }
        self.projects
            .iter()
            .position(|p| p.id == *id)
            .ok_or_else(|| ProjectError::NoSuch(id.clone()))
    }

    pub fn rename(&mut self, id: &ProjectId, name: Label) -> Result<(), ProjectError> {
        let i = self.index(id)?;
        self.projects[i].name = name;
        Ok(())
    }

    /// Points a project at another folder of the same host. Another project
    /// with that folder refuses it, by name; the same folder again is a
    /// no-op.
    pub fn set_path(&mut self, id: &ProjectId, path: HostPath) -> Result<(), ProjectError> {
        let i = self.index(id)?;
        if self.projects[i].path == path {
            // A twin keeps the folder it has, whoever shares it.
            return Ok(());
        }
        if let Some(other) = self.other_with_path(&self.projects[i].host, &path, id) {
            return Err(ProjectError::Duplicate {
                name: other.name.as_str().to_owned(),
            });
        }
        self.projects[i].path = path;
        Ok(())
    }

    /// Removes a project from the list. Nothing else changes, and the
    /// caller touches nothing on the host.
    ///
    /// # Errors
    /// [`ProjectError::HomeRemove`] for Home, or no such project.
    pub fn remove(&mut self, id: &ProjectId) -> Result<Project, ProjectError> {
        if id.is_home() {
            return Err(ProjectError::HomeRemove);
        }
        let i = self.index(id)?;
        let removed = self.projects.remove(i);
        self.renumber();
        Ok(removed)
    }

    /// Moves a project to `position` among the projects of its own host;
    /// the others keep their relative order. O(n).
    pub fn move_to(&mut self, id: &ProjectId, position: usize) -> Result<(), ProjectError> {
        let i = self.index(id)?;
        let host = self.projects[i].host.clone();
        let indices: Vec<usize> = self
            .projects
            .iter()
            .enumerate()
            .filter(|(_, p)| p.host == host)
            .map(|(i, _)| i)
            .collect();
        if position >= indices.len() {
            return Err(ProjectError::Position {
                position,
                len: indices.len(),
            });
        }
        let from = indices.iter().position(|&j| j == i).unwrap_or(0);
        let (first, last) = (indices[0], indices[indices.len() - 1]);
        let block = &mut self.projects[first..=last];
        // A host's projects are contiguous, so the block is exactly them.
        if from < position {
            block[from..=position].rotate_left(1);
        } else {
            block[position..=from].rotate_right(1);
        }
        self.renumber();
        Ok(())
    }

    /// Moves a project relative to a sibling anchor on its own host, returning
    /// `Ok(true)` when the order changed and `Ok(false)` on a no-op (same slot,
    /// self-target, missing anchor, or an anchor on another host). O(n).
    pub fn move_relative(
        &mut self,
        id: &ProjectId,
        target: &ProjectMoveTarget,
    ) -> Result<bool, ProjectError> {
        let i = self.index(id)?;
        let host = self.projects[i].host.clone();
        let first = self
            .projects
            .iter()
            .position(|p| p.host == host)
            .unwrap_or(i);
        let last = self
            .projects
            .iter()
            .rposition(|p| p.host == host)
            .unwrap_or(i);
        let block = &mut self.projects[first..=last];
        let from = i - first;
        let to = match target {
            ProjectMoveTarget::AfterHome => {
                if host != HostRef::Local {
                    return Ok(false);
                }
                0
            }
            ProjectMoveTarget::Before(anchor) | ProjectMoveTarget::After(anchor) => {
                if anchor.is_home() {
                    if host != HostRef::Local {
                        return Ok(false);
                    }
                    0
                } else {
                    let Some(at) = block.iter().position(|p| p.id == *anchor) else {
                        // Missing or cross-host anchor: leave order unchanged.
                        return Ok(false);
                    };
                    if from == at {
                        return Ok(false);
                    }
                    at - usize::from(from < at)
                        + usize::from(matches!(target, ProjectMoveTarget::After(_)))
                }
            }
            ProjectMoveTarget::StepUp => {
                if from == 0 {
                    return Ok(false);
                }
                from - 1
            }
            ProjectMoveTarget::StepDown => {
                if from + 1 >= block.len() {
                    return Ok(false);
                }
                from + 1
            }
        };
        if from == to {
            return Ok(false);
        }
        if from < to {
            block[from..=to].rotate_left(1);
        } else {
            block[to..=from].rotate_right(1);
        }
        self.renumber();
        Ok(true)
    }
}

#[cfg(test)]
mod tests;

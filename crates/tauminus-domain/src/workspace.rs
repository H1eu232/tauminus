// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! A workspace as a device saves it (ADR 0042): tabs, the pane tree of each
//! tab, and what each pane was launched with.
//!
//! A pane stores launch data only: a shell and its folder, a saved host's id
//! and the transport to it, or a serial port. It never stores output, and it
//! never stores an endpoint, a jump host or a proxy command: a connection is
//! read from `hosts.json` when the pane opens, so nothing read back from
//! storage decides where a session goes. A pane that cannot be launched again
//! is kept as [`PaneLaunch::Unavailable`] with a safe label, so the shape of
//! the tab and its other panes survive.
//!
//! [`PaneTree::check`] bounds what is read back before anything uses it:
//! depth first, then panes, then each field. Folding splits and sharing sizes
//! again is the view's repair when it builds a layout (ADR 0003); here a size
//! that cannot be used is replaced by an equal share.

use std::collections::{HashMap, HashSet};

use thiserror::Error;

use crate::SerialSettings;
use crate::project::{HostRef, ProjectId};

/// Panes in one tab: more stop being readable on one screen.
pub const MAX_PANES_PER_TAB: usize = 16;
/// Panes in a window, the backend's session limit.
pub const MAX_PANES: usize = 64;
/// Splits nested in one tab, checked before anything else is read.
pub const MAX_SPLIT_DEPTH: usize = 16;
/// Bytes of a pane's label or a tab's title.
pub const MAX_LABEL_BYTES: usize = 1024;
/// Bytes of a folder path (spec: a path up to 4 KiB).
pub const MAX_FOLDER_BYTES: usize = 4 * 1024;
/// Bytes of an id: tab, host, project.
pub const MAX_ID_BYTES: usize = 256;

/// Why a workspace or a pane tree was refused.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum WorkspaceError {
    #[error("{what} is over the limit of {max}")]
    Limit { what: &'static str, max: usize },
    #[error("{what} is not valid: {why}")]
    Invalid {
        what: &'static str,
        why: &'static str,
    },
}

/// The way a split lays out its children.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// Side by side.
    Row,
    /// One above the other.
    Column,
}

/// How a pane reaches a saved host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    Ssh,
    /// A plain SSH shell, even when the host is configured to join tmux.
    PlainSsh,
    Telnet,
    Mosh,
    /// The host's tmux session, shown as tabs (ADR 0024).
    Tmux,
}

/// Why a pane is a placeholder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnavailableReason {
    /// A connection typed in by hand: it has no saved host to read again,
    /// and its endpoint is never stored. The user picks a host again.
    ConnectionNotSaved,
    /// A pane that only exists while another pane runs, such as one window
    /// of a tmux session shown as tabs.
    NotRestorable,
}

/// What a pane opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaneLaunch {
    /// A shell on This computer, in `folder` when one is set.
    Local { folder: Option<String> },
    /// A saved host, by id. Its endpoint is read from `hosts.json`.
    Host { host: String, transport: Transport },
    /// A serial port and its line settings.
    Serial(SerialSettings),
    /// A pane kept for its place in the layout. It opens nothing.
    Unavailable {
        label: String,
        reason: UnavailableReason,
    },
}

/// A tab's layout: one pane, or a split of two or more trees.
#[derive(Debug, Clone, PartialEq)]
pub enum PaneTree {
    Pane(PaneLaunch),
    Split {
        direction: Direction,
        /// One share per child. Only their ratio counts.
        sizes: Vec<f64>,
        children: Vec<PaneTree>,
    },
}

/// What a tab shows. A pane's transport is a separate fact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabKind {
    Terminal,
    Agent,
    Preview,
    Diff,
}

impl TabKind {
    /// The name `state.db` stores.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Terminal => "terminal",
            Self::Agent => "agent",
            Self::Preview => "preview",
            Self::Diff => "diff",
        }
    }

    /// The kind a stored name stands for; `None` for a name it does not know.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        [Self::Terminal, Self::Agent, Self::Preview, Self::Diff]
            .into_iter()
            .find(|kind| kind.as_str() == text)
    }
}

/// A tab as saved. It belongs to one host and one project, and has a kind.
#[derive(Debug, Clone, PartialEq)]
pub struct SavedTab {
    pub id: String,
    /// The name the user gave the tab; empty while it is named by what
    /// runs in it.
    pub title: String,
    pub host: HostRef,
    pub project: ProjectId,
    pub kind: TabKind,
    pub folder: Option<String>,
    pub tree: PaneTree,
}

impl SavedTab {
    /// Checks every field but the tree: the id, the title and folder
    /// bounds, and that a tab of the Home project is on This computer,
    /// the only host that has Home. O(length of the fields).
    ///
    /// # Errors
    /// The first field out of bounds, or a Home tab on a saved host.
    pub fn check_fields(&self) -> Result<(), WorkspaceError> {
        id("tab id", &self.id)?;
        bytes("tab title", &self.title, MAX_LABEL_BYTES)?;
        if let Some(folder) = &self.folder {
            bytes("folder", folder, MAX_FOLDER_BYTES)?;
        }
        if self.project.is_home() && self.host != HostRef::Local {
            return Err(WorkspaceError::Invalid {
                what: "tab",
                why: "the Home project is on This computer only",
            });
        }
        Ok(())
    }
}

/// The tab selected in one project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectSelection {
    pub project: String,
    pub tab: String,
}

/// A workspace: its tabs in order, the tab shown, and the tab selected in
/// each project.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WorkspaceDoc {
    pub tabs: Vec<SavedTab>,
    /// The tab shown when no project scopes the selection.
    pub active_tab: Option<String>,
    pub selections: Vec<ProjectSelection>,
}

fn id(what: &'static str, value: &str) -> Result<(), WorkspaceError> {
    if value.trim().is_empty() || value.contains('\0') {
        return Err(WorkspaceError::Invalid {
            what,
            why: "it is empty or holds a NUL character",
        });
    }
    bytes(what, value, MAX_ID_BYTES)
}

fn bytes(what: &'static str, value: &str, max: usize) -> Result<(), WorkspaceError> {
    if value.len() > max {
        return Err(WorkspaceError::Limit { what, max });
    }
    Ok(())
}

impl PaneLaunch {
    /// # Errors
    /// An empty id, or a field over its bound.
    pub fn check(&self) -> Result<(), WorkspaceError> {
        match self {
            Self::Local { folder } => folder
                .as_deref()
                .map_or(Ok(()), |f| bytes("folder", f, MAX_FOLDER_BYTES)),
            Self::Host { host, .. } => id("host id", host),
            // Its fields were checked when it was built.
            Self::Serial(_) => Ok(()),
            Self::Unavailable { label, .. } => bytes("pane label", label, MAX_LABEL_BYTES),
        }
    }

    /// The saved host this pane opens, if any.
    #[must_use]
    pub fn host(&self) -> Option<&str> {
        match self {
            Self::Host { host, .. } => Some(host),
            _ => None,
        }
    }
}

impl PaneTree {
    /// Checks a tree read back from storage or sent by the view, and replaces
    /// sizes that cannot be used with equal shares. Depth is checked first,
    /// so a deep chain costs no more than [`MAX_SPLIT_DEPTH`] levels of
    /// work; then the pane count, then each pane.
    ///
    /// Cost: O(n) for n nodes, n bounded by the depth and pane limits.
    ///
    /// # Errors
    /// Too deep, too many panes, an empty split, or a pane field out of bounds.
    pub fn check(self) -> Result<Self, WorkspaceError> {
        self.depth_within(0)?;
        let panes = self.panes();
        if panes > MAX_PANES_PER_TAB {
            return Err(WorkspaceError::Limit {
                what: "panes in a tab",
                max: MAX_PANES_PER_TAB,
            });
        }
        self.repair()
    }

    fn depth_within(&self, depth: usize) -> Result<(), WorkspaceError> {
        if depth > MAX_SPLIT_DEPTH {
            return Err(WorkspaceError::Limit {
                what: "nested splits",
                max: MAX_SPLIT_DEPTH,
            });
        }
        if let Self::Split { children, .. } = self {
            for child in children {
                child.depth_within(depth + 1)?;
            }
        }
        Ok(())
    }

    fn repair(self) -> Result<Self, WorkspaceError> {
        match self {
            Self::Pane(launch) => {
                launch.check()?;
                Ok(Self::Pane(launch))
            }
            Self::Split {
                direction,
                sizes,
                children,
            } => {
                if children.is_empty() {
                    return Err(WorkspaceError::Invalid {
                        what: "split",
                        why: "it has no children",
                    });
                }
                let usable = sizes.len() == children.len()
                    && sizes.iter().all(|s| s.is_finite() && *s > 0.0);
                let sizes = if usable {
                    sizes
                } else {
                    vec![1.0; children.len()]
                };
                let children = children
                    .into_iter()
                    .map(Self::repair)
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(Self::Split {
                    direction,
                    sizes,
                    children,
                })
            }
        }
    }

    /// Panes in the tree. O(n).
    #[must_use]
    pub fn panes(&self) -> usize {
        match self {
            Self::Pane(_) => 1,
            Self::Split { children, .. } => children.iter().map(Self::panes).sum(),
        }
    }

    /// Every pane's launch, left to right. O(n).
    pub fn launches(&self) -> Vec<&PaneLaunch> {
        let mut out = Vec::new();
        self.collect(&mut out);
        out
    }

    fn collect<'a>(&'a self, out: &mut Vec<&'a PaneLaunch>) {
        match self {
            Self::Pane(launch) => out.push(launch),
            Self::Split { children, .. } => {
                for child in children {
                    child.collect(out);
                }
            }
        }
    }
}

impl WorkspaceDoc {
    /// Checks a whole workspace: each tab and its tree, unique tab ids, at
    /// most `max_panes` panes in all, and that each selection names a tab of
    /// this workspace that belongs to the selection's project.
    ///
    /// Cost: O(t + n + s) for t tabs, n tree nodes and s selections.
    ///
    /// # Errors
    /// The first problem found.
    pub fn check(self, max_panes: usize) -> Result<Self, WorkspaceError> {
        let mut seen = HashSet::with_capacity(self.tabs.len());
        let mut panes = 0usize;
        let mut tabs = Vec::with_capacity(self.tabs.len());
        for tab in self.tabs {
            tab.check_fields()?;
            if !seen.insert(tab.id.clone()) {
                return Err(WorkspaceError::Invalid {
                    what: "tab id",
                    why: "it appears twice",
                });
            }
            let tree = tab.tree.check()?;
            panes += tree.panes();
            if panes > max_panes {
                return Err(WorkspaceError::Limit {
                    what: "panes",
                    max: max_panes,
                });
            }
            tabs.push(SavedTab { tree, ..tab });
        }
        if let Some(active) = &self.active_tab {
            id("active tab id", active)?;
        }
        let project_of: HashMap<&str, &str> = tabs
            .iter()
            .map(|t| (t.id.as_str(), t.project.as_str()))
            .collect();
        let mut projects = HashSet::with_capacity(self.selections.len());
        for selection in &self.selections {
            id("project id", &selection.project)?;
            if !projects.insert(selection.project.as_str()) {
                return Err(WorkspaceError::Invalid {
                    what: "project selection",
                    why: "a project has two",
                });
            }
            let Some(project) = project_of.get(selection.tab.as_str()) else {
                return Err(WorkspaceError::Invalid {
                    what: "project selection",
                    why: "it names a tab this workspace does not have",
                });
            };
            if *project != selection.project.as_str() {
                return Err(WorkspaceError::Invalid {
                    what: "project selection",
                    why: "its tab belongs to another project",
                });
            }
        }
        Ok(Self { tabs, ..self })
    }

    /// The saved hosts the panes open, each once. O(n).
    #[must_use]
    pub fn hosts(&self) -> Vec<&str> {
        let mut seen = HashSet::new();
        self.tabs
            .iter()
            .flat_map(|t| t.tree.launches())
            .filter_map(PaneLaunch::host)
            .filter(|h| seen.insert(*h))
            .collect()
    }
}

#[cfg(test)]
mod tests;

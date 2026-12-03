// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Which branches of the sidebar tree are open on one device (spec 7.4,
//! 7.5, ADR 0042).
//!
//! Hosts start open and a project's tab list starts closed. Collapse all
//! and Expand all change those two defaults; a branch the user opened or
//! closed by itself is kept in `flipped`, the nodes whose state is the
//! opposite of their default. Collapse all and Expand all therefore clear
//! `flipped` instead of listing every node, so the saved state stays at
//! most [`MAX_FLIPPED`] nodes whatever the number of hosts and projects.
//! The view drops the oldest flipped node when it would pass the cap; that
//! node goes back to its default, which closes or opens no session.

#[cfg(test)]
mod tests;

use std::collections::HashSet;

use thiserror::Error;

use crate::{HostRef, ProjectId};

/// Most nodes kept away from their default. With ids of at most 64 bytes
/// the saved state stays far under the 64 KiB a device layout may take.
pub const MAX_FLIPPED: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum TreeError {
    #[error("at most {MAX_FLIPPED} branches can differ from their default")]
    TooMany,
    #[error("a branch is listed twice")]
    Duplicate,
}

/// A branch of the tree: a host's projects or a project's tabs.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TreeNode {
    Host(HostRef),
    Project(ProjectId),
}

/// The open branches of the tree on one device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenBranches {
    hosts_open: bool,
    projects_open: bool,
    flipped: Vec<TreeNode>,
}

impl Default for OpenBranches {
    /// Hosts open, project tab lists closed, nothing flipped.
    fn default() -> Self {
        Self {
            hosts_open: true,
            projects_open: false,
            flipped: Vec::new(),
        }
    }
}

impl OpenBranches {
    /// Checks the bound and that no node is listed twice. O(n) for n nodes.
    ///
    /// # Errors
    /// More than [`MAX_FLIPPED`] nodes, or one node listed twice.
    pub fn new(
        hosts_open: bool,
        projects_open: bool,
        flipped: Vec<TreeNode>,
    ) -> Result<Self, TreeError> {
        if flipped.len() > MAX_FLIPPED {
            return Err(TreeError::TooMany);
        }
        let mut seen = HashSet::with_capacity(flipped.len());
        if !flipped.iter().all(|node| seen.insert(node)) {
            return Err(TreeError::Duplicate);
        }
        Ok(Self {
            hosts_open,
            projects_open,
            flipped,
        })
    }

    /// Whether a host's projects show unless the host was flipped.
    #[must_use]
    pub fn hosts_open(&self) -> bool {
        self.hosts_open
    }

    /// Whether a project's tabs show unless the project was flipped.
    #[must_use]
    pub fn projects_open(&self) -> bool {
        self.projects_open
    }

    /// The nodes whose state is the opposite of their default, oldest first.
    #[must_use]
    pub fn flipped(&self) -> &[TreeNode] {
        &self.flipped
    }

    /// Whether `node` is open. O(n) in the flipped nodes, n <= 512.
    #[must_use]
    pub fn is_open(&self, node: &TreeNode) -> bool {
        let default = match node {
            TreeNode::Host(_) => self.hosts_open,
            TreeNode::Project(_) => self.projects_open,
        };
        default != self.flipped.contains(node)
    }
}

// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The device layout in `state.db` (ADR 0042). Today it holds the open
//! branches of the sidebar tree and the sidebar's form and width; other
//! parts of the layout (Inspector width, split ratios) live in the same
//! text and a save of one part keeps the others as they were.
//!
//! A layout that is missing or cannot be read gives the default tree: hosts
//! open, tab lists closed, and no saved sidebar. Losing which branches were
//! open or how wide the sidebar was closes no tab or session, so a load
//! never fails over it.
//!
//! Complexity: a load or save is one keyed read and at most one keyed write,
//! O(log n) in the layout rows, plus O(b) to encode or decode b <= 64 KiB.

#[cfg(test)]
mod tests;

use std::sync::Arc;

use tauminus_domain::sidebar::Sidebar;
use tauminus_domain::tree::OpenBranches;
use tokio::sync::Mutex;

use crate::state::{DeviceClass, StateError, StateStore};

/// Reads the parts of a layout's text and writes each back in.
pub trait LayoutCodec: Send + Sync + 'static {
    /// # Errors
    /// Text that does not hold a layout, with a reason fit to log.
    fn open_branches(&self, layout: &str) -> Result<OpenBranches, String>;
    /// The layout with its open branches replaced. `layout` is the text
    /// stored before, if any; the parts it holds besides the tree are kept.
    ///
    /// # Errors
    /// The new text would not fit in a layout.
    fn with_open_branches(
        &self,
        layout: Option<&str>,
        branches: &OpenBranches,
    ) -> Result<String, String>;
    /// The saved sidebar, `None` when the layout holds none.
    ///
    /// # Errors
    /// Text that does not hold a layout, or a sidebar that cannot be read.
    fn sidebar(&self, layout: &str) -> Result<Option<Sidebar>, String>;
    /// The layout with its sidebar replaced; the other parts are kept.
    ///
    /// # Errors
    /// The new text would not fit in a layout.
    fn with_sidebar(&self, layout: Option<&str>, sidebar: &Sidebar) -> Result<String, String>;
}

/// Why a layout could not be saved.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum LayoutError {
    #[error(transparent)]
    State(#[from] StateError),
    #[error("the layout could not be written: {0}")]
    Encode(String),
}

/// The device layout of one device.
pub struct DeviceLayouts {
    state: Arc<dyn StateStore>,
    codec: Arc<dyn LayoutCodec>,
    // A save reads the layout, changes one part and writes it back; the
    // lock keeps two saves from losing each other's part.
    write: Mutex<()>,
}

impl std::fmt::Debug for DeviceLayouts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceLayouts").finish_non_exhaustive()
    }
}

impl DeviceLayouts {
    #[must_use]
    pub fn new(state: Arc<dyn StateStore>, codec: Arc<dyn LayoutCodec>) -> Self {
        Self {
            state,
            codec,
            write: Mutex::new(()),
        }
    }

    /// The open branches saved for `class`, or the default.
    ///
    /// # Errors
    /// `state.db` could not be read.
    pub async fn open_branches(&self, class: DeviceClass) -> Result<OpenBranches, StateError> {
        let Some(text) = self.state.layout(class).await? else {
            return Ok(OpenBranches::default());
        };
        Ok(self.codec.open_branches(&text).unwrap_or_else(|why| {
            tracing::warn!(class = class.as_str(), %why, "the saved tree could not be read");
            OpenBranches::default()
        }))
    }

    /// Saves the open branches for `class` and keeps the rest of its layout.
    ///
    /// # Errors
    /// `state.db` could not be read or written, or the layout is too large.
    pub async fn save_open_branches(
        &self,
        class: DeviceClass,
        branches: &OpenBranches,
    ) -> Result<(), LayoutError> {
        let _write = self.write.lock().await;
        let before = self.state.layout(class).await?;
        let text = self
            .codec
            .with_open_branches(before.as_deref(), branches)
            .map_err(LayoutError::Encode)?;
        self.state.put_layout(class, text).await?;
        Ok(())
    }

    /// The sidebar saved for `class`, `None` when none was saved or the
    /// saved one cannot be read.
    ///
    /// # Errors
    /// `state.db` could not be read.
    pub async fn sidebar(&self, class: DeviceClass) -> Result<Option<Sidebar>, StateError> {
        let Some(text) = self.state.layout(class).await? else {
            return Ok(None);
        };
        Ok(self.codec.sidebar(&text).unwrap_or_else(|why| {
            tracing::warn!(class = class.as_str(), %why, "the saved sidebar could not be read");
            None
        }))
    }

    /// Saves the sidebar for `class` and keeps the rest of its layout.
    ///
    /// # Errors
    /// `state.db` could not be read or written, or the layout is too large.
    pub async fn save_sidebar(
        &self,
        class: DeviceClass,
        sidebar: &Sidebar,
    ) -> Result<(), LayoutError> {
        let _write = self.write.lock().await;
        let before = self.state.layout(class).await?;
        let text = self
            .codec
            .with_sidebar(before.as_deref(), sidebar)
            .map_err(LayoutError::Encode)?;
        self.state.put_layout(class, text).await?;
        Ok(())
    }
}

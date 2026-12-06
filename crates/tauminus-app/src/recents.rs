// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The projects used last on this device, kept in `state.db` (ADR 0042)
//! for the Start screen (spec 3). Only ids are kept: the view reads names,
//! hosts and paths from the project list, so a project that is gone drops
//! out there and nothing here deletes it.
//!
//! Complexity: a note is one upsert and one trim of a kind holding at most
//! [`MAX_RECENTS_PER_KIND`] rows, O(log n) each; a read is O(k) for those
//! k rows.

#[cfg(test)]
mod tests;

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use tauminus_domain::ProjectId;
use tokio::sync::Mutex;

use crate::state::{MAX_RECENTS_PER_KIND, RecentRecord, StateError, StateStore};

/// How far ahead of the clock a kept time may be and still be followed:
/// a clock set back by more than this puts a new note below the old ones.
pub const MAX_CLOCK_AHEAD_MS: i64 = 366 * 24 * 60 * 60 * 1000;

/// The recents kind that holds project ids.
pub const PROJECT_KIND: &str = "project";

/// The recent projects of this device.
pub struct Recents {
    state: Arc<dyn StateStore>,
    now_ms: fn() -> i64,
    // The time given to the last note. Two notes in one millisecond keep
    // their order: the second gets the next millisecond.
    last: Mutex<Option<i64>>,
}

impl std::fmt::Debug for Recents {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Recents").finish_non_exhaustive()
    }
}

impl Recents {
    #[must_use]
    pub fn new(state: Arc<dyn StateStore>) -> Self {
        Self::with_clock(state, wall_ms)
    }

    /// With a clock of its own, for tests.
    #[must_use]
    pub fn with_clock(state: Arc<dyn StateStore>, now_ms: fn() -> i64) -> Self {
        Self {
            state,
            now_ms,
            last: Mutex::new(None),
        }
    }

    /// Puts `project` first. Home is not kept: it is always one click away.
    ///
    /// # Errors
    /// `state.db` could not be written.
    pub async fn note_project(&self, project: &ProjectId) -> Result<(), StateError> {
        if project.is_home() {
            return Ok(());
        }
        let mut last = self.last.lock().await;
        let now = (self.now_ms)();
        let floor = match *last {
            Some(at) => at,
            // The newest kept time, so a clock set back still puts this first.
            // Rows that cannot be read (more than the cap, written by hand)
            // give no floor: the push below trims them back to the cap.
            None => self
                .state
                .recents(PROJECT_KIND.to_owned())
                .await
                .ok()
                .and_then(|rows| rows.first().map(|r| r.used_ms))
                // A kept time far past the clock is a broken row, not a
                // clock set back: it is not followed, so later notes still
                // count up instead of all landing on i64::MAX.
                .map_or(i64::MIN, |kept| {
                    kept.min(now.saturating_add(MAX_CLOCK_AHEAD_MS))
                }),
        };
        let used_ms = now.max(floor.saturating_add(1));
        self.state
            .push_recent(RecentRecord {
                kind: PROJECT_KIND.to_owned(),
                item: project.as_str().to_owned(),
                used_ms,
            })
            .await?;
        *last = Some(used_ms);
        Ok(())
    }

    /// Removes one project from this device's recent list.
    ///
    /// # Errors
    /// The state store could not persist the change.
    pub async fn forget_project(&self, project: &ProjectId) -> Result<(), StateError> {
        let _guard = self.last.lock().await;
        self.state
            .forget_recent(PROJECT_KIND.to_owned(), project.as_str().to_owned())
            .await
    }

    /// The recent projects, newest first, at most [`MAX_RECENTS_PER_KIND`].
    /// A row that is not a project id (written by hand, or by a newer
    /// build) is skipped, never an error.
    ///
    /// # Errors
    /// `state.db` could not be read.
    pub async fn projects(&self) -> Result<Vec<ProjectId>, StateError> {
        let rows = self.state.recents(PROJECT_KIND.to_owned()).await?;
        Ok(rows
            .into_iter()
            .filter_map(|r| ProjectId::parse(&r.item).ok())
            .filter(|id| !id.is_home())
            .take(MAX_RECENTS_PER_KIND)
            .collect())
    }
}

fn wall_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! GitHub owner avatars for the project tree (spec 7.4, EPIC decision D13).
//!
//! The backend fetches `https://github.com/<owner>.png` once per owner, keeps
//! the image in the app cache directory for 7 days and a failure for 1 hour,
//! and hands the webview the bytes. The webview never contacts the forge.
//! With the setting Show repository avatars off, nothing is read or fetched.
//!
//! Only owners a project's remote named are served: the project lookup
//! notes them ([`Avatars::note`]), and an owner the webview names on its own
//! gets nothing. The webview cannot make the backend contact the forge for
//! a login of its choosing.
//!
//! Complexity: a lookup is O(1) on average, one hash map probe keyed by the
//! owner. The map holds one slot per noted owner, at most [`MAX_OWNERS`];
//! noting one more drops the owner noted first, in O(1). An image is at
//! most 512 KiB, so memory is bounded by 2 000 times 512 KiB; a 64 px
//! avatar is about 4 KiB.
//!
//! A fetched body is kept only when it decodes ([`AvatarImage::check`]):
//! O(n + w h) for n bytes, at most 512 KiB, and sides of at most 1024 px,
//! once per fetch, so at most once per owner per hour. A 64 px avatar
//! decodes in microseconds, so it runs on the calling task.
//!
//! Shared state: the map sits behind a `std::sync::Mutex` held only to find
//! or insert an owner's slot, never across an await. Each slot is a
//! `tokio::sync::Mutex` held across the disk read and the fetch, so two
//! requests for one owner make one fetch: the second waits for the first
//! and then finds its result.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex as StdMutex, PoisonError};

use tauminus_domain::forge::{AvatarImage, GithubOwner, avatar_fresh};
use thiserror::Error;
use tokio::sync::Mutex;

use crate::ports::{BoxFuture, Clock};
use crate::settings::SettingsBook;

/// The setting that turns avatar fetches on and off.
pub const AVATARS_SETTING: &str = "appearance.avatars";

/// Why a fetch gave no image. Each counts as a failure and is cached as one.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum AvatarFetchError {
    #[error("the avatar is 512 KiB or larger")]
    TooLarge,
    #[error("the response is not a PNG, JPEG or WebP image")]
    NotAnImage,
    #[error("the avatar could not be fetched: {0}")]
    Failed(String),
}

/// Fetches an owner's avatar bytes from the forge. The request carries the
/// owner and nothing else: no cookie and no project name.
pub trait AvatarSource: Send + Sync + 'static {
    fn fetch<'a>(
        &'a self,
        owner: &'a GithubOwner,
    ) -> BoxFuture<'a, Result<Vec<u8>, AvatarFetchError>>;
}

/// An entry of the avatar cache: when it was fetched, and the image or
/// `None` for a failed fetch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedAvatar {
    pub fetched_ms: u64,
    pub image: Option<Arc<AvatarImage>>,
}

/// The avatar cache on disk. Errors are the adapter's to log: a cache that
/// cannot be read or written only costs a fetch.
pub trait AvatarCache: Send + Sync + 'static {
    fn load<'a>(&'a self, owner: &'a GithubOwner) -> BoxFuture<'a, Option<CachedAvatar>>;
    fn save<'a>(&'a self, owner: &'a GithubOwner, entry: &'a CachedAvatar) -> BoxFuture<'a, ()>;
}

/// Whether avatars may be fetched now.
pub trait AvatarSwitch: Send + Sync + 'static {
    fn enabled(&self) -> bool;
}

impl AvatarSwitch for SettingsBook {
    /// The App value of Show repository avatars. A value that cannot be read
    /// counts as off, so a broken setting never sends a request.
    fn enabled(&self) -> bool {
        matches!(
            self.get(AVATARS_SETTING, None),
            Ok((tauminus_domain::settings::Value::Bool(true), _))
        )
    }
}

/// One owner's slot: the entry last known, `None` until it is read.
type Slot = Arc<Mutex<Option<CachedAvatar>>>;

/// Owners kept at once: one per project at most (`MAX_PROJECTS`).
pub const MAX_OWNERS: usize = 2_000;

/// The noted owners' slots, and the order they were noted in. `order`
/// holds exactly the keys of `slots`.
#[derive(Default)]
struct Noted {
    slots: HashMap<GithubOwner, Slot>,
    order: VecDeque<GithubOwner>,
}

/// The avatars of GitHub owners, in memory, on disk and from the forge.
pub struct Avatars {
    source: Arc<dyn AvatarSource>,
    cache: Arc<dyn AvatarCache>,
    clock: Arc<dyn Clock>,
    switch: Arc<dyn AvatarSwitch>,
    noted: StdMutex<Noted>,
}

impl std::fmt::Debug for Avatars {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Avatars").finish_non_exhaustive()
    }
}

impl Avatars {
    pub fn new(
        source: Arc<dyn AvatarSource>,
        cache: Arc<dyn AvatarCache>,
        clock: Arc<dyn Clock>,
        switch: Arc<dyn AvatarSwitch>,
    ) -> Self {
        Self {
            source,
            cache,
            clock,
            switch,
            noted: StdMutex::default(),
        }
    }

    /// Records that a project's remote names `owner`, so its avatar may be
    /// served. Past [`MAX_OWNERS`], the owner noted first is dropped with
    /// its image. O(1) amortised.
    pub fn note(&self, owner: &GithubOwner) {
        let mut noted = self.noted.lock().unwrap_or_else(PoisonError::into_inner);
        if noted.slots.contains_key(owner) {
            return;
        }
        if noted.order.len() >= MAX_OWNERS
            && let Some(oldest) = noted.order.pop_front()
        {
            noted.slots.remove(&oldest);
        }
        noted.slots.insert(owner.clone(), Slot::default());
        noted.order.push_back(owner.clone());
    }

    /// The owner's avatar, or `None` when the owner was not noted, the
    /// setting is off or the last fetch failed within the hour. A fresh entry in memory or on disk is
    /// used as it is; a stale or missing one is fetched again.
    pub async fn avatar(&self, owner: &GithubOwner) -> Option<Arc<AvatarImage>> {
        if !self.switch.enabled() {
            return None;
        }
        let slot = Arc::clone(
            self.noted
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .slots
                .get(owner)?,
        );
        // Held across the disk read and the fetch: one fetch per owner.
        let mut entry = slot.lock().await;
        if entry.is_none() {
            *entry = self.cache.load(owner).await;
        }
        let now = self.clock.unix_ms();
        if let Some(known) = entry.as_ref()
            && avatar_fresh(known.fetched_ms, now, known.image.is_some())
        {
            return known.image.clone();
        }
        // The setting may have been turned off while this waited.
        if !self.switch.enabled() {
            return None;
        }
        let image = match self.source.fetch(owner).await {
            // Decoded before it is kept: a body that only starts like an
            // image is a failure, retried after the hour.
            Ok(bytes) => AvatarImage::check(bytes).map(Arc::new),
            Err(error) => {
                tracing::debug!(%error, "avatar fetch failed");
                None
            }
        };
        let fresh = CachedAvatar {
            fetched_ms: self.clock.unix_ms(),
            image,
        };
        self.cache.save(owner, &fresh).await;
        let image = fresh.image.clone();
        *entry = Some(fresh);
        image
    }
}

#[cfg(test)]
mod tests;

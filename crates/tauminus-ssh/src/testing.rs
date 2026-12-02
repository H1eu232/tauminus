// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Seams for the integration tests, which reach the crate only through its
//! public API. Built only with the `testing` feature, which the integration
//! tests enable through a dev-dependency on this crate.
//!
//! A registered hook is keyed by a remote path and runs only for that
//! path, so tests that run at once do not see each other's hooks. With
//! none registered, a call is one lock of an empty map.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

type Hook = Box<dyn FnMut() + Send>;

static AFTER_VERIFY_READ: Mutex<Option<HashMap<String, Hook>>> = Mutex::new(None);

/// Runs `hook` each time the recovery of a cut file replacement has read
/// the file at `path` back and is about to check it again, until the guard
/// is dropped. It runs on the async task, so it must be quick and must
/// not block on the server it is checked against.
#[must_use = "the hook is removed when the guard is dropped"]
pub fn after_verify_read(path: &str, hook: impl FnMut() + Send + 'static) -> HookGuard {
    AFTER_VERIFY_READ
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_or_insert_with(HashMap::new)
        .insert(path.to_owned(), Box::new(hook));
    HookGuard(path.to_owned())
}

/// Removes the hook it was returned for when dropped.
#[derive(Debug)]
pub struct HookGuard(String);

impl Drop for HookGuard {
    fn drop(&mut self) {
        if let Some(hooks) = AFTER_VERIFY_READ
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
        {
            hooks.remove(&self.0);
        }
    }
}

pub(crate) fn verify_read(path: &str) {
    let mut hooks = AFTER_VERIFY_READ
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(hook) = hooks.as_mut().and_then(|hooks| hooks.get_mut(path)) {
        hook();
    }
}

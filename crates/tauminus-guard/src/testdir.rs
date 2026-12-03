// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! A private folder for one test, short enough for a socket path, removed
//! on drop.

use std::fs;
use std::path::{Path, PathBuf};

use crate::sys;

pub(crate) struct TestDir(PathBuf);

impl TestDir {
    /// `/tmp/tg-<16 hex>`, mode 0700.
    pub(crate) fn new() -> Self {
        let name = sys::random_hex(8).expect("random");
        let path = PathBuf::from("/tmp").join(format!("tg-{name}"));
        sys::create_private_dir(&path).expect("test folder");
        Self(path)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

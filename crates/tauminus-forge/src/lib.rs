// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Git forge adapters (ADR 0036). Today: GitHub owner avatars for the
//! project tree, fetched over HTTPS ([`GithubAvatars`]) and kept in the app
//! cache directory ([`DiskAvatarCache`]). Both implement ports of
//! `tauminus_app::avatars`.

mod cache;
mod github;

pub use cache::DiskAvatarCache;
pub use github::{AVATAR_HOST, GithubAvatars, avatar_url, redirect_allowed};

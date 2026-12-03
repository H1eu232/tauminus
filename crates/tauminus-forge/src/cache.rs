// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Avatars on disk, one file per owner in the app cache directory.
//!
//! A file is a header line, `tauminus-avatar 1 ok <unix ms>` or
//! `tauminus-avatar 1 failed <unix ms>`, then the image bytes for `ok`. The
//! file name is `gh-` and the owner, a checked GitHub login in lower case,
//! so it is never a path, and never a Windows device name such as `com1`.
//! A file that is too large or whose header does not parse reads as
//! missing, which costs one fetch. An `ok` file whose image no longer
//! passes [`AvatarImage::check`], such as one an earlier build kept after
//! sniffing its first bytes only, reads as a failure at its time: never
//! shown, and fetched again once that time is an hour old. A write
//! goes to a temporary file that is renamed over the old one, so a crash
//! leaves the old entry or the new one.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tauminus_app::avatars::{AvatarCache, CachedAvatar};
use tauminus_app::ports::BoxFuture;
use tauminus_domain::forge::{AvatarImage, GithubOwner, MAX_AVATAR_BYTES};

const MAGIC: &str = "tauminus-avatar 1";
/// The header line is at most this long.
const MAX_HEADER: usize = 64;

/// The cache in a directory of its own, created on the first write.
#[derive(Debug, Clone)]
pub struct DiskAvatarCache {
    dir: PathBuf,
}

impl DiskAvatarCache {
    #[must_use]
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    fn path(&self, owner: &GithubOwner) -> PathBuf {
        self.dir.join(format!("gh-{owner}.avatar"))
    }
}

fn encode(entry: &CachedAvatar) -> Vec<u8> {
    let state = if entry.image.is_some() {
        "ok"
    } else {
        "failed"
    };
    let mut out = format!("{MAGIC} {state} {}\n", entry.fetched_ms).into_bytes();
    if let Some(image) = &entry.image {
        out.extend_from_slice(image.bytes());
    }
    out
}

fn decode(bytes: &[u8]) -> Option<CachedAvatar> {
    let end = bytes.iter().take(MAX_HEADER).position(|b| *b == b'\n')?;
    let header = std::str::from_utf8(&bytes[..end]).ok()?;
    let rest = header.strip_prefix(MAGIC)?.strip_prefix(' ')?;
    let (state, ms) = rest.split_once(' ')?;
    let fetched_ms = ms.parse().ok()?;
    let body = &bytes[end + 1..];
    let image = match state {
        "ok" => AvatarImage::check(body.to_vec()).map(Arc::new),
        "failed" if body.is_empty() => None,
        _ => return None,
    };
    Some(CachedAvatar { fetched_ms, image })
}

async fn read(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    match tokio::fs::metadata(path).await {
        Ok(meta) if meta.len() > (MAX_AVATAR_BYTES + MAX_HEADER) as u64 => Ok(None),
        Ok(_) => tokio::fs::read(path).await.map(Some),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

async fn write(dir: &Path, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    tokio::fs::create_dir_all(dir).await?;
    let mut temp = path.as_os_str().to_owned();
    temp.push(".tmp");
    let temp = PathBuf::from(temp);
    tokio::fs::write(&temp, bytes).await?;
    tokio::fs::rename(&temp, path).await
}

impl AvatarCache for DiskAvatarCache {
    fn load<'a>(&'a self, owner: &'a GithubOwner) -> BoxFuture<'a, Option<CachedAvatar>> {
        Box::pin(async move {
            match read(&self.path(owner)).await {
                Ok(bytes) => bytes.as_deref().and_then(decode),
                Err(error) => {
                    tracing::warn!(%error, "the avatar cache could not be read");
                    None
                }
            }
        })
    }

    fn save<'a>(&'a self, owner: &'a GithubOwner, entry: &'a CachedAvatar) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if let Err(error) = write(&self.dir, &self.path(owner), &encode(entry)).await {
                tracing::warn!(%error, "the avatar cache could not be written");
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    /// A 1 by 1 grey PNG that decodes.
    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR\0\0\0\x01\0\0\0\x01\x08\0\0\0\0:~\x9bU\0\0\0\x0aIDATx\xdach\0\0\0\x82\0\x81\xdaE\x08;\0\0\0\0IEND\xaeB`\x82";

    fn dir() -> PathBuf {
        static N: AtomicUsize = AtomicUsize::new(0);
        let n = N.fetch_add(1, Ordering::SeqCst);
        std::env::temp_dir().join(format!("tauminus-avatars-{}-{n}", std::process::id()))
    }

    fn owner(name: &str) -> GithubOwner {
        GithubOwner::parse(name).unwrap()
    }

    #[tokio::test]
    async fn an_image_and_a_failure_survive_a_restart() {
        let dir = dir();
        let cache = DiskAvatarCache::new(dir.clone());
        let image = Arc::new(AvatarImage::check(PNG.to_vec()).unwrap());
        let ok = CachedAvatar {
            fetched_ms: 42,
            image: Some(image),
        };
        let failed = CachedAvatar {
            fetched_ms: 7,
            image: None,
        };
        assert_eq!(cache.load(&owner("octo")).await, None);
        cache.save(&owner("octo"), &ok).await;
        cache.save(&owner("ghost"), &failed).await;
        let again = DiskAvatarCache::new(dir.clone());
        assert_eq!(again.load(&owner("Octo")).await, Some(ok));
        assert_eq!(again.load(&owner("ghost")).await, Some(failed));
        assert!(dir.join("gh-octo.avatar").is_file());
        assert!(!dir.join("gh-octo.avatar.tmp").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_damaged_or_foreign_file_reads_as_missing() {
        let dir = dir();
        std::fs::create_dir_all(&dir).unwrap();
        let cache = DiskAvatarCache::new(dir.clone());
        for (name, bytes) in [
            ("a", b"not a cache file".to_vec()),
            ("c", b"tauminus-avatar 1 failed 5\nextra".to_vec()),
            ("d", b"tauminus-avatar 1 ok x\n\x89PNG\r\n\x1a\n".to_vec()),
            ("e", b"tauminus-avatar 2 ok 5\n\x89PNG\r\n\x1a\n".to_vec()),
        ] {
            std::fs::write(dir.join(format!("gh-{name}.avatar")), bytes).unwrap();
            assert_eq!(cache.load(&owner(name)).await, None, "{name}");
        }
        let mut big = b"tauminus-avatar 1 ok 5\n".to_vec();
        big.extend_from_slice(PNG);
        big.resize(MAX_AVATAR_BYTES + MAX_HEADER + 1, 0);
        std::fs::write(dir.join("gh-big.avatar"), big).unwrap();
        assert_eq!(cache.load(&owner("big")).await, None);
        // A login that is a Windows device name still names a plain file.
        cache
            .save(
                &owner("com1"),
                &CachedAvatar {
                    fetched_ms: 1,
                    image: None,
                },
            )
            .await;
        assert!(dir.join("gh-com1.avatar").is_file());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_kept_image_that_does_not_decode_reads_as_a_failure_at_its_time() {
        let dir = dir();
        std::fs::create_dir_all(&dir).unwrap();
        let cache = DiskAvatarCache::new(dir.clone());
        // Kept by a build that only sniffed the first bytes, or not an
        // image at all.
        for (name, body) in [
            ("sig", &b"\x89PNG\r\n\x1a\n"[..]),
            ("cut", &PNG[..PNG.len() - 13]),
            ("gif", b"GIF89a"),
        ] {
            let mut file = b"tauminus-avatar 1 ok 5\n".to_vec();
            file.extend_from_slice(body);
            std::fs::write(dir.join(format!("gh-{name}.avatar")), file).unwrap();
            assert_eq!(
                cache.load(&owner(name)).await,
                Some(CachedAvatar {
                    fetched_ms: 5,
                    image: None,
                }),
                "{name}"
            );
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}

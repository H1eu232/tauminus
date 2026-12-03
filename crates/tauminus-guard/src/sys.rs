// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! What the helper asks of the OS: who it runs as, who is at the other end
//! of a socket, the folder and socket rules of ADR 0045 ("The socket and its
//! folder"), private files and `flock(2)` with a deadline. Every call goes
//! through `std` or `nix`'s safe wrappers.

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use nix::fcntl::{Flock, FlockArg, OFlag};
use nix::sys::stat::{Mode, umask};

/// The effective uid of this process.
pub(crate) fn euid() -> u32 {
    nix::unistd::geteuid().as_raw()
}

/// The uid of the process at the other end of `stream`: `SO_PEERCRED` on
/// Linux, `getpeereid` (`LOCAL_PEERCRED`) on macOS and the BSDs.
pub(crate) fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        use nix::sys::socket::{getsockopt, sockopt::PeerCredentials};
        let credentials = getsockopt(stream, PeerCredentials).map_err(io::Error::from)?;
        Ok(credentials.uid())
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        let (uid, _) = nix::unistd::getpeereid(stream).map_err(io::Error::from)?;
        Ok(uid.as_raw())
    }
}

/// Why a folder or a socket fails its rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unsafe {
    Missing,
    /// A symbolic link, or not a folder (or not a socket).
    WrongType,
    WrongOwner,
    /// A group or other permission bit, or for a socket a mode other than
    /// 0600.
    WrongMode,
}

/// The folder rule: `path` itself (not what a link points to) is a folder
/// owned by `uid` with no group or other permission bit.
pub(crate) fn check_folder(path: &Path, uid: u32) -> Result<(), Unsafe> {
    let meta = fs::symlink_metadata(path).map_err(|_| Unsafe::Missing)?;
    if !meta.file_type().is_dir() {
        return Err(Unsafe::WrongType);
    }
    if meta.uid() != uid {
        return Err(Unsafe::WrongOwner);
    }
    if meta.mode() & 0o077 != 0 {
        return Err(Unsafe::WrongMode);
    }
    Ok(())
}

/// The socket rule of the check: `path` is a socket owned by `uid` with mode
/// 0600. It says who owns the path, not who listens on it; the peer check
/// after `connect` covers that.
pub(crate) fn check_socket(path: &Path, uid: u32) -> Result<(), Unsafe> {
    let meta = fs::symlink_metadata(path).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            Unsafe::Missing
        } else {
            Unsafe::WrongType
        }
    })?;
    if !meta.file_type().is_socket() {
        return Err(Unsafe::WrongType);
    }
    if meta.uid() != uid {
        return Err(Unsafe::WrongOwner);
    }
    if meta.mode() & 0o777 != 0o600 {
        return Err(Unsafe::WrongMode);
    }
    Ok(())
}

/// Held while the umask differs from the process's own, so no folder is
/// created under the socket's mask of 0177 (which would leave it 0600).
static UMASK: Mutex<()> = Mutex::new(());

/// Creates `path` and any missing parent with mode 0700. A folder that
/// exists keeps its mode.
pub(crate) fn create_private_dir(path: &Path) -> io::Result<()> {
    let _umask = UMASK.lock().unwrap_or_else(PoisonError::into_inner);
    DirBuilder::new().recursive(true).mode(0o700).create(path)
}

/// Opens `path` for reading and writing, created with mode 0600 when
/// missing, never through a symbolic link.
pub(crate) fn open_private(path: &Path, append: bool) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .create(true)
        .mode(0o600)
        .custom_flags(OFlag::O_NOFOLLOW.bits() | OFlag::O_CLOEXEC.bits());
    if append {
        options.append(true);
    } else {
        options.write(true);
    }
    options.open(path)
}

/// An exclusive `flock(2)`, released on drop.
pub(crate) type Lock = Flock<File>;

/// Takes `flock(2)` exclusive on `file`, retrying every 20 ms until
/// `deadline`. `Err` gives the file back when the deadline passes.
pub(crate) fn lock_until(mut file: File, deadline: Instant) -> Result<Lock, File> {
    loop {
        match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
            Ok(lock) => return Ok(lock),
            Err((back, _)) => file = back,
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(file);
        }
        // The helper has no async runtime; this thread only waits.
        #[expect(clippy::disallowed_methods, reason = "no async runtime in the helper")]
        thread::sleep((deadline - now).min(Duration::from_millis(20)));
    }
}

/// Runs `f` with the process umask set to `mask`, then restores it. The
/// umask is process-wide: folders wait for it, and every other file the
/// helper creates gets mode 0600 whatever the mask.
pub(crate) fn with_umask<T>(mask: u16, f: impl FnOnce() -> T) -> T {
    let _umask = UMASK.lock().unwrap_or_else(PoisonError::into_inner);
    // `mode_t` is `u32` on Linux and `u16` on macOS.
    #[cfg_attr(
        not(target_os = "linux"),
        allow(clippy::useless_conversion, reason = "`mode_t` is `u16` here")
    )]
    let old = umask(Mode::from_bits_truncate(mask.into()));
    let result = f();
    umask(old);
    result
}

/// Fills `buffer` from `/dev/urandom`.
pub(crate) fn random(buffer: &mut [u8]) -> io::Result<()> {
    use std::io::Read;
    File::open("/dev/urandom")?.read_exact(buffer)
}

/// `count` random bytes as lower-case hex.
pub(crate) fn random_hex(count: usize) -> io::Result<String> {
    let mut bytes = vec![0_u8; count];
    random(&mut bytes)?;
    Ok(hex(&bytes))
}

/// Lower-case hex of `bytes`. O(n).
pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;

    use crate::testdir::TestDir;

    #[test]
    fn folder_rule_refuses_links_modes_and_other_owners() {
        let dir = TestDir::new();
        let uid = euid();
        let folder = dir.path().join("guard");
        assert_eq!(check_folder(&folder, uid), Err(Unsafe::Missing));
        create_private_dir(&folder).unwrap();
        assert_eq!(check_folder(&folder, uid), Ok(()));
        assert_eq!(check_folder(&folder, uid + 1), Err(Unsafe::WrongOwner));
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o710)).unwrap();
        assert_eq!(check_folder(&folder, uid), Err(Unsafe::WrongMode));
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o700)).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&folder, &link).unwrap();
        assert_eq!(check_folder(&link, uid), Err(Unsafe::WrongType));
    }

    #[test]
    fn socket_rule_wants_a_socket_of_this_user_with_mode_0600() {
        let dir = TestDir::new();
        let uid = euid();
        let path = dir.path().join("s.sock");
        assert_eq!(check_socket(&path, uid), Err(Unsafe::Missing));
        let _listener = with_umask(0o177, || UnixListener::bind(&path)).unwrap();
        assert_eq!(check_socket(&path, uid), Ok(()));
        // A socket owned by another user than the caller is refused.
        assert_eq!(check_socket(&path, uid + 1), Err(Unsafe::WrongOwner));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o660)).unwrap();
        assert_eq!(check_socket(&path, uid), Err(Unsafe::WrongMode));
        let file = dir.path().join("plain");
        fs::write(&file, b"").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(check_socket(&file, uid), Err(Unsafe::WrongType));
        let link = dir.path().join("link.sock");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert_eq!(check_socket(&link, uid), Err(Unsafe::WrongType));
    }

    #[test]
    fn peer_uid_reads_the_other_end() {
        let (a, _b) = UnixStream::pair().unwrap();
        assert_eq!(peer_uid(&a).unwrap(), euid());
    }

    #[test]
    fn lock_waits_until_its_deadline() {
        let dir = TestDir::new();
        let path = dir.path().join("x.lock");
        let held = lock_until(open_private(&path, false).unwrap(), Instant::now()).unwrap();
        let start = Instant::now();
        let second = lock_until(
            open_private(&path, false).unwrap(),
            start + Duration::from_millis(100),
        );
        assert!(second.is_err());
        assert!(start.elapsed() >= Duration::from_millis(100));
        drop(held);
        assert!(lock_until(open_private(&path, false).unwrap(), Instant::now()).is_ok());
    }

    #[test]
    fn private_files_refuse_links_and_get_mode_0600() {
        let dir = TestDir::new();
        let path = dir.path().join("f");
        drop(open_private(&path, true).unwrap());
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        let link = dir.path().join("l");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(open_private(&link, true).is_err());
    }
}

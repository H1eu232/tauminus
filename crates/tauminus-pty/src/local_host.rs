// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! This computer as a host: run an argv and look at folders, with no shell
//! and no PTY. A saved host is not reachable from here; its adapter runs the
//! same ports over an SSH exec channel.

use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use tauminus_app::ports::{
    BoxFuture, ExecError, ExecOutput, ExecRequest, FolderProblem, FolderScan, HostExec,
    HostFolders, MAX_SCAN, SubFolder,
};
use tauminus_domain::{HostPath, HostRef, OsFamily};
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::sync::Semaphore;

/// Calls running at once. A call past it waits, inside its own deadline.
const CONCURRENT: usize = 4;
/// How long a folder probe may take. A stuck mount keeps its blocking
/// thread until the system gives up, but the caller is told after this.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long one folder listing may take: up to [`MAX_SCAN`] entries.
const LIST_TIMEOUT: Duration = Duration::from_secs(10);
/// After the command exits, how long its output may still be read: a
/// grandchild that keeps the pipe open must not hold the call.
const DRAIN: Duration = Duration::from_millis(200);

/// The machine the app runs on.
#[derive(Debug, Clone)]
pub struct LocalHost {
    slots: Arc<Semaphore>,
}

impl Default for LocalHost {
    fn default() -> Self {
        Self::new()
    }
}

impl LocalHost {
    #[must_use]
    pub fn new() -> Self {
        Self {
            slots: Arc::new(Semaphore::new(CONCURRENT)),
        }
    }
}

const REMOTE: &str = "saved hosts are not reachable by this adapter";

impl HostExec for LocalHost {
    fn run<'a>(
        &'a self,
        host: &'a HostRef,
        request: ExecRequest,
    ) -> BoxFuture<'a, Result<ExecOutput, ExecError>> {
        Box::pin(async move {
            if *host != HostRef::Local {
                return Err(ExecError::Unreachable(REMOTE.to_owned()));
            }
            let deadline = tokio::time::Instant::now() + request.timeout;
            let _slot = tokio::time::timeout_at(deadline, self.slots.acquire())
                .await
                .map_err(|_| ExecError::TimedOut)?
                .map_err(|e| ExecError::Spawn(e.to_string()))?;
            run_local(request, deadline).await
        })
    }
}

/// Spawns the program in its own process group, keeps at most `max_output`
/// bytes of stdout and stops the program once more would come. stdin and
/// stderr are closed: a program that waits for input gets end of file.
///
/// A deadline kills the whole group (on Windows a job object would be
/// needed; that is not done, and is unverified). A program that exits while
/// a grandchild still holds the output pipe returns what it wrote, after
/// [`DRAIN`].
async fn run_local(
    request: ExecRequest,
    deadline: tokio::time::Instant,
) -> Result<ExecOutput, ExecError> {
    let Some((program, args)) = request.argv.split_first() else {
        return Err(ExecError::Spawn("no command".to_owned()));
    };
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    for name in std::env::vars_os().map(|(name, _)| name) {
        let name = name.to_string_lossy();
        if request.env_remove.iter().any(|r| removes(r, &name)) {
            command.env_remove(&*name);
        }
    }
    command.envs(request.env.iter().map(|(k, v)| (k, v)));
    #[cfg(unix)]
    command.process_group(0);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let mut child = command
        .spawn()
        .map_err(|e| ExecError::Spawn(format!("{program}: {e}")))?;
    let pid = child.id();
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| ExecError::Spawn("no output pipe".to_owned()))?;
    let work = collect(&mut child, stdout, request.max_output);
    if let Ok(result) = tokio::time::timeout_at(deadline, work).await {
        return result;
    }
    stop(&mut child, pid);
    let _ = child.wait().await;
    Err(ExecError::TimedOut)
}

/// Whether the rule `rule` (a name, or a prefix ending in `*`) names `name`.
fn removes(rule: &str, name: &str) -> bool {
    match rule.strip_suffix('*') {
        Some(prefix) => name.starts_with(prefix),
        None => name == rule,
    }
}

/// Ends the child and its process group.
fn stop(child: &mut Child, pid: Option<u32>) {
    #[cfg(unix)]
    if let Some(pid) = pid.and_then(|p| i32::try_from(p).ok()) {
        let _ = nix::sys::signal::killpg(
            nix::unistd::Pid::from_raw(pid),
            nix::sys::signal::Signal::SIGKILL,
        );
    }
    #[cfg(not(unix))]
    let _ = pid;
    let _ = child.start_kill();
}

/// Reads output until the child exits, then drains for [`DRAIN`] more.
async fn collect(
    child: &mut Child,
    mut stdout: tokio::process::ChildStdout,
    cap: usize,
) -> Result<ExecOutput, ExecError> {
    let pid = child.id();
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut truncated = false;
    let mut eof = false;
    let status = loop {
        tokio::select! {
            biased;
            status = child.wait() => {
                break status.map_err(|e| ExecError::Spawn(e.to_string()))?;
            }
            read = stdout.read(&mut chunk), if !eof => {
                let n = read.map_err(|e| ExecError::Spawn(e.to_string()))?;
                if n == 0 {
                    eof = true;
                } else if take(&mut bytes, &chunk[..n], cap) {
                    truncated = true;
                    stop(child, pid);
                    break child
                        .wait()
                        .await
                        .map_err(|e| ExecError::Spawn(e.to_string()))?;
                }
            }
        }
    };
    if !eof && !truncated {
        let drain = async {
            loop {
                match stdout.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if take(&mut bytes, &chunk[..n], cap) {
                            truncated = true;
                            break;
                        }
                    }
                }
            }
        };
        let _ = tokio::time::timeout(DRAIN, drain).await;
    }
    Ok(ExecOutput {
        code: status.code(),
        stdout: bytes,
        truncated,
    })
}

/// Appends up to the cap. `true` when more came than fits.
fn take(bytes: &mut Vec<u8>, chunk: &[u8], cap: usize) -> bool {
    let room = cap.saturating_sub(bytes.len());
    if chunk.len() > room {
        bytes.extend_from_slice(&chunk[..room]);
        return true;
    }
    bytes.extend_from_slice(chunk);
    false
}

impl HostFolders for LocalHost {
    fn family<'a>(&'a self, host: &'a HostRef) -> BoxFuture<'a, Result<OsFamily, FolderProblem>> {
        Box::pin(async move {
            if *host != HostRef::Local {
                return Err(FolderProblem::Unreachable(REMOTE.to_owned()));
            }
            Ok(if cfg!(windows) {
                OsFamily::Windows
            } else {
                OsFamily::Posix
            })
        })
    }

    fn probe<'a>(
        &'a self,
        host: &'a HostRef,
        path: &'a HostPath,
    ) -> BoxFuture<'a, Result<(), FolderProblem>> {
        Box::pin(async move {
            if *host != HostRef::Local {
                return Err(FolderProblem::Unreachable(REMOTE.to_owned()));
            }
            // A share would make Windows send the user's credentials to
            // whatever server the path names.
            if path.is_network() {
                return Err(FolderProblem::Unreadable(
                    "a network share is not checked from This computer".to_owned(),
                ));
            }
            let path = PathBuf::from(path.as_str());
            bounded_blocking(Arc::clone(&self.slots), PROBE_TIMEOUT, move || {
                probe_dir(&path, &host_links()).map(drop)
            })
            .await
        })
    }

    fn home<'a>(&'a self, host: &'a HostRef) -> BoxFuture<'a, Result<HostPath, FolderProblem>> {
        Box::pin(async move {
            let family = self.family(host).await?;
            let home = std::env::home_dir()
                .ok_or_else(|| FolderProblem::Unreadable("no home folder is set".to_owned()))?;
            let text = home.to_str().ok_or_else(|| {
                FolderProblem::Unreadable("the home folder name is not valid text".to_owned())
            })?;
            HostPath::parse(family, text).map_err(|e| FolderProblem::Unreadable(e.to_string()))
        })
    }

    fn list<'a>(
        &'a self,
        host: &'a HostRef,
        path: &'a HostPath,
    ) -> BoxFuture<'a, Result<FolderScan, FolderProblem>> {
        Box::pin(async move {
            if *host != HostRef::Local {
                return Err(FolderProblem::Unreachable(REMOTE.to_owned()));
            }
            if path.is_network() {
                return Err(FolderProblem::Unreadable(
                    "a network share is not listed from This computer".to_owned(),
                ));
            }
            let path = PathBuf::from(path.as_str());
            bounded_blocking(Arc::clone(&self.slots), LIST_TIMEOUT, move || {
                list_dir(&path, MAX_SCAN, &host_links())
            })
            .await
        })
    }
}

/// The folders inside `path`, reading at most `cap` entries. A symlink is
/// followed as a shell opening it would; one that leads to a file or
/// nowhere is left out, and one whose chain reaches a target `links` names
/// is shown with [`SHARE_LINK`] and not opened. O(entries * (components +
/// [`MAX_HOPS`])) system calls, bounded by `cap`.
fn list_dir(path: &Path, cap: usize, links: &Links) -> Result<FolderScan, FolderProblem> {
    let path = probe_dir(path, links)?;
    let entries = std::fs::read_dir(&path).map_err(|e| FolderProblem::Unreadable(e.to_string()))?;
    let mut scan = FolderScan {
        folders: Vec::new(),
        complete: true,
        links_skipped: 0,
    };
    for (seen, entry) in entries.enumerate() {
        if seen == cap {
            scan.complete = false;
            break;
        }
        // An entry that vanished or cannot be read is not a folder to offer.
        let Ok(entry) = entry else { continue };
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let link = kind.is_symlink();
        let full = entry.path();
        // Following a link to a share would make Windows sign in to that
        // server with the user's credentials, just to show a row. The whole
        // chain is walked by reading link text only, and the final local
        // target is the only path asked for its kind.
        let (to_share, is_dir) = if link {
            match resolve_links(&full, links) {
                Ok(target) => (false, std::fs::metadata(target).is_ok_and(|m| m.is_dir())),
                Err(Unsafe::Share) => (true, true),
                Err(_) => (false, false),
            }
        } else {
            (false, kind.is_dir())
        };
        if !is_dir {
            continue;
        }
        let (name, exact_name) = match entry.file_name().into_string() {
            Ok(name) => (name, true),
            Err(raw) => (raw.to_string_lossy().into_owned(), false),
        };
        scan.folders.push(SubFolder {
            name,
            exact_name,
            link,
            denied: if to_share {
                Some(SHARE_LINK.to_owned())
            } else {
                denied(&full)
            },
        });
    }
    Ok(scan)
}

/// Why a link to a network share is shown but not followed.
const SHARE_LINK: &str = "this link leads to a network share, which is not opened from here";

/// How a path is resolved. Windows asks its links one part at a time so
/// that a target which is a share is refused before it is touched; elsewhere
/// the system resolves the path itself, which is what a shell does.
struct Links<'a> {
    /// Walk the path here instead of leaving it to the system.
    walk: bool,
    /// Tells whether a link's target names a network share.
    share: &'a dyn Fn(&Path) -> bool,
}

/// Shares are refused on Windows, where opening one signs in to it. On
/// Unix, `//server/share` is a local path.
fn host_links() -> Links<'static> {
    Links {
        walk: cfg!(windows),
        share: &host_share,
    }
}

fn host_share(target: &Path) -> bool {
    cfg!(windows) && names_remote(target, &drive_kind)
}

/// What the system says a drive letter is. A drive that is not local, or
/// whose kind cannot be told, is not opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Drive {
    Local,
    NotLocal,
}

/// The kind of `letter:`, from the system's own table of drives: it does
/// not contact the server a mapped drive points to.
#[cfg(windows)]
fn drive_kind(letter: char) -> Drive {
    #[allow(unsafe_code, reason = "one read-only Win32 call; see the SAFETY note")]
    mod ffi {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            pub(super) fn GetDriveTypeW(root: *const u16) -> u32;
        }
    }
    const DRIVE_NO_ROOT_DIR: u32 = 1;
    const DRIVE_REMOTE: u32 = 4;
    let root: Vec<u16> = format!("{letter}:\\").encode_utf16().chain([0]).collect();
    #[allow(unsafe_code, reason = "one read-only Win32 call; see the SAFETY note")]
    // SAFETY: `root` is a NUL-terminated UTF-16 string that lives through the call, and
    // GetDriveTypeW only reads it.
    let kind = unsafe { ffi::GetDriveTypeW(root.as_ptr()) };
    match kind {
        // No such drive: nothing to contact.
        DRIVE_NO_ROOT_DIR => Drive::Local,
        // DRIVE_UNKNOWN (0) cannot be told either way: refused with the remote.
        0 | DRIVE_REMOTE => Drive::NotLocal,
        _ => Drive::Local,
    }
}

#[cfg(not(windows))]
fn drive_kind(_letter: char) -> Drive {
    Drive::Local
}

/// Links followed in one path before it is given up as a loop. Windows
/// stops at 63 and Linux at 40.
const MAX_HOPS: usize = 40;

/// Why [`resolve_links`] stopped before reaching a local target.
#[derive(Debug, PartialEq, Eq)]
enum Unsafe {
    /// A link in the chain names a network share.
    Share,
    /// A part of the path does not exist.
    Missing,
    /// More than [`MAX_HOPS`] links: a loop, or too deep to follow.
    TooDeep,
    /// A part of the path that has more after it is not a folder.
    NotFolder,
    /// A part of the path could not be read.
    Unreadable(String),
}

/// One part of a path to walk.
enum Step {
    /// A drive, `\\?\` prefix or `/`: the walk starts again there.
    Root(PathBuf),
    Parent,
    Name(std::ffi::OsString),
}

fn steps(path: &Path) -> Vec<Step> {
    let mut root = PathBuf::new();
    let mut out = Vec::new();
    for part in path.components() {
        match part {
            Component::Prefix(_) | Component::RootDir => root.push(part.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => out.push(Step::Parent),
            Component::Normal(name) => out.push(Step::Name(name.to_owned())),
        }
    }
    if !root.as_os_str().is_empty() {
        out.insert(0, Step::Root(root));
    }
    out
}

/// The local path `path` leads to with every link in it followed. Off
/// Windows the system resolves it, so a path the system refuses (a part
/// that is a file with more after it, a loop) is refused here for the same
/// reason. On Windows it is walked by [`walk_links`].
fn resolve_links(path: &Path, links: &Links) -> Result<PathBuf, Unsafe> {
    if links.walk {
        return walk_links(path, links.share);
    }
    std::fs::canonicalize(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            return Unsafe::Missing;
        }
        native_refusal(&e).unwrap_or_else(|| Unsafe::Unreadable(e.to_string()))
    })
}

/// The refusals of a Unix path lookup that `std` gives no kind to.
#[cfg(unix)]
fn native_refusal(e: &std::io::Error) -> Option<Unsafe> {
    use nix::errno::Errno;
    match Errno::from_raw(e.raw_os_error()?) {
        Errno::ENOTDIR => Some(Unsafe::NotFolder),
        Errno::ELOOP => Some(Unsafe::TooDeep),
        _ => None,
    }
}

#[cfg(not(unix))]
fn native_refusal(_e: &std::io::Error) -> Option<Unsafe> {
    None
}

/// The local path `path` leads to with every link in it followed, found
/// one part at a time. Each part is asked for its own kind without
/// following it, and a link's text is checked by `share` before anything
/// it names is touched, so no file call ever reaches a share. Stops after
/// [`MAX_HOPS`] links. O(parts + hops) system calls.
fn walk_links(path: &Path, share: &dyn Fn(&Path) -> bool) -> Result<PathBuf, Unsafe> {
    // The path itself was chosen, so only a share is refused, as before.
    if is_unc(path) {
        return Err(Unsafe::Share);
    }
    let mut todo = steps(path);
    todo.reverse();
    let mut at = PathBuf::new();
    let mut at_folder = true;
    let mut hops = 0;
    while let Some(step) = todo.pop() {
        match step {
            Step::Root(root) => {
                at = root;
                at_folder = true;
            }
            // `at` holds no link, so `..` is its parent, as the system reads it,
            // when `at` is a folder. A file has no parent to step to.
            Step::Parent => {
                if !at_folder {
                    return Err(Unsafe::NotFolder);
                }
                at.pop();
            }
            Step::Name(name) => {
                if !at_folder {
                    return Err(Unsafe::NotFolder);
                }
                let next = at.join(name);
                let meta = std::fs::symlink_metadata(&next).map_err(|e| match e.kind() {
                    std::io::ErrorKind::NotFound => Unsafe::Missing,
                    _ => Unsafe::Unreadable(e.to_string()),
                })?;
                if !meta.file_type().is_symlink() {
                    at_folder = meta.is_dir();
                    at = next;
                    continue;
                }
                hops += 1;
                if hops > MAX_HOPS {
                    return Err(Unsafe::TooDeep);
                }
                let target =
                    std::fs::read_link(&next).map_err(|e| Unsafe::Unreadable(e.to_string()))?;
                if share(&target) {
                    return Err(Unsafe::Share);
                }
                // A relative target is read from the link's folder, `at`; an
                // absolute one starts with a Root step.
                let mut more = steps(&target);
                more.reverse();
                todo.extend(more);
            }
        }
    }
    Ok(at)
}

/// Whether a path is written as a share: `\\server\share`,
/// `//server/share`, or the `\\?\UNC\` form.
fn is_unc(target: &Path) -> bool {
    let text = target.to_string_lossy();
    let b = text.as_bytes();
    b.len() > 2
        && matches!(b[0], b'\\' | b'/')
        && matches!(b[1], b'\\' | b'/')
        && (b[2] != b'?' && b[2] != b'.'
            || text
                .get(4..8)
                .is_some_and(|s| s.eq_ignore_ascii_case("UNC\\")))
}

/// Whether a link's target names a network share: a UNC spelling, or a
/// drive letter (also after `\\?\`) that `drive` says is not local. The
/// text is all that is read, so no file call is made on the way.
fn names_remote(target: &Path, drive: &dyn Fn(char) -> Drive) -> bool {
    if is_unc(target) {
        return true;
    }
    let text = target.to_string_lossy();
    let rest = ["\\\\?\\", "//?/", "\\\\?/", "//?\\"]
        .iter()
        .find_map(|p| text.strip_prefix(p))
        .unwrap_or(&text);
    let b = rest.as_bytes();
    b.len() >= 2
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && drive(char::from(b[0])) == Drive::NotLocal
}

/// Why the account cannot list and enter `path`, or `None` when it can.
#[cfg(unix)]
fn denied(path: &Path) -> Option<String> {
    use nix::unistd::AccessFlags;
    nix::unistd::access(path, AccessFlags::R_OK | AccessFlags::X_OK)
        .err()
        .map(|e| format!("permission denied ({e})"))
}

/// Windows answers access only by opening the folder, which is found when
/// it is chosen.
#[cfg(not(unix))]
fn denied(_path: &Path) -> Option<String> {
    None
}

/// Runs `work` on the blocking pool under one of `slots`, and gives up
/// waiting after `wait`. The slot is an owned permit moved into the closure,
/// so it is held until the work really ends: a filesystem call stuck on a
/// dead mount keeps its slot and its thread, and later probes queue (and
/// time out) instead of piling more threads onto the mount.
async fn bounded_blocking<T: Send + 'static>(
    slots: Arc<Semaphore>,
    wait: Duration,
    work: impl FnOnce() -> Result<T, FolderProblem> + Send + 'static,
) -> Result<T, FolderProblem> {
    // This computer is always there: a failure here is the file system's.
    let run = async {
        let permit = slots
            .acquire_owned()
            .await
            .map_err(|e| FolderProblem::Unreadable(e.to_string()))?;
        tokio::task::spawn_blocking(move || {
            let result = work();
            drop(permit);
            result
        })
        .await
        .map_err(|e| FolderProblem::Unreadable(e.to_string()))?
    };
    tokio::time::timeout(wait, run)
        .await
        .map_err(|_| FolderProblem::TimedOut)?
}

/// Follows symlinks, as a shell opening the folder would, and gives the
/// folder they lead to. A chain that reaches a share is refused before the
/// share is touched.
fn probe_dir(path: &Path, links: &Links) -> Result<PathBuf, FolderProblem> {
    let path = resolve_links(path, links).map_err(|why| match why {
        Unsafe::Share => FolderProblem::Unreadable(
            "a link in this path leads to a network share, which is not opened from here"
                .to_owned(),
        ),
        Unsafe::Missing => FolderProblem::Missing,
        Unsafe::TooDeep => FolderProblem::Unreadable("too many levels of links".to_owned()),
        Unsafe::NotFolder => {
            FolderProblem::Unreadable("a part of this path is not a folder".to_owned())
        }
        Unsafe::Unreadable(why) => FolderProblem::Unreadable(why),
    })?;
    let meta = std::fs::metadata(&path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => FolderProblem::Missing,
        _ => FolderProblem::Unreadable(e.to_string()),
    })?;
    if !meta.is_dir() {
        return Err(FolderProblem::NotADirectory);
    }
    // Listing proves read permission. A folder can list and still refuse a
    // shell (no search permission), so the search bit is asked of the
    // system. Nothing is started: a program found through `PATH` or a
    // shell's start-up files could be one the folder itself holds.
    std::fs::read_dir(&path)
        .map(drop)
        .map_err(|e| FolderProblem::Unreadable(e.to_string()))?;
    #[cfg(unix)]
    nix::unistd::access(&path, nix::unistd::AccessFlags::X_OK)
        .map_err(|e| FolderProblem::Unreadable(format!("the folder cannot be entered: {e}")))?;
    // Windows has no search bit: a folder that lists can be entered.
    Ok(path)
}

#[cfg(all(test, unix))]
mod tests {
    use std::time::Duration;

    use super::*;

    fn run(argv: &[&str]) -> ExecRequest {
        ExecRequest::new(argv.iter().map(|a| (*a).to_owned()).collect())
    }

    #[tokio::test]
    async fn runs_an_argv_and_reports_the_status() {
        let out = LocalHost::new()
            .run(&HostRef::Local, run(&["echo", "a  b;c"]))
            .await
            .unwrap();
        assert_eq!(out.stdout, b"a  b;c\n");
        assert_eq!(out.code, Some(0));
        assert!(!out.truncated);
        let out = LocalHost::new()
            .run(&HostRef::Local, run(&["sh", "-c", "exit 3"]))
            .await
            .unwrap();
        assert_eq!(out.code, Some(3));
    }

    #[tokio::test]
    async fn an_argument_is_never_read_by_a_shell() {
        let out = LocalHost::new()
            .run(&HostRef::Local, run(&["printf", "%s", "$(echo hacked)"]))
            .await
            .unwrap();
        assert_eq!(out.stdout, b"$(echo hacked)");
    }

    #[tokio::test]
    async fn output_is_capped_and_the_program_stopped() {
        let request =
            run(&["sh", "-c", "yes | head -c 1000000"]).limited(1000, Duration::from_secs(10));
        let out = LocalHost::new()
            .run(&HostRef::Local, request)
            .await
            .unwrap();
        assert!(out.truncated);
        assert_eq!(out.stdout.len(), 1000);
        // Exactly at the cap is not truncated.
        let request = run(&["sh", "-c", "printf 12345"]).limited(5, Duration::from_secs(10));
        let out = LocalHost::new()
            .run(&HostRef::Local, request)
            .await
            .unwrap();
        assert!(!out.truncated);
        assert_eq!(out.stdout, b"12345");
    }

    #[tokio::test]
    async fn a_slow_program_times_out_and_a_missing_one_is_a_spawn_error() {
        let request = run(&["sleep", "30"]).limited(10, Duration::from_millis(100));
        assert_eq!(
            LocalHost::new().run(&HostRef::Local, request).await,
            Err(ExecError::TimedOut)
        );
        let missing = LocalHost::new()
            .run(&HostRef::Local, run(&["tauminus-no-such-program"]))
            .await;
        assert!(matches!(missing, Err(ExecError::Spawn(_))));
        let empty = LocalHost::new().run(&HostRef::Local, run(&[])).await;
        assert!(matches!(empty, Err(ExecError::Spawn(_))));
    }

    #[tokio::test]
    async fn a_saved_host_is_not_reachable_here() {
        let host = HostRef::Saved(tauminus_domain::HostId::parse("web").unwrap());
        assert!(matches!(
            LocalHost::new().run(&host, run(&["true"])).await,
            Err(ExecError::Unreachable(_))
        ));
        assert!(matches!(
            LocalHost::new().family(&host).await,
            Err(FolderProblem::Unreachable(_))
        ));
        let path = HostPath::parse(OsFamily::Posix, "/").unwrap();
        assert!(matches!(
            LocalHost::new().probe(&host, &path).await,
            Err(FolderProblem::Unreachable(_))
        ));
    }

    #[tokio::test]
    async fn folders_are_told_apart() {
        let dir = std::env::temp_dir().join(format!("tauminus-pty-probe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("file"), "x").unwrap();
        let probe = |p: &Path| {
            let path = HostPath::parse(OsFamily::Posix, p.to_str().unwrap()).unwrap();
            async move { LocalHost::new().probe(&HostRef::Local, &path).await }
        };
        assert_eq!(
            LocalHost::new().family(&HostRef::Local).await,
            Ok(OsFamily::Posix)
        );
        assert_eq!(probe(&dir.join("sub")).await, Ok(()));
        assert_eq!(probe(&dir.join("nope")).await, Err(FolderProblem::Missing));
        assert_eq!(
            probe(&dir.join("file")).await,
            Err(FolderProblem::NotADirectory)
        );
        {
            use std::os::unix::fs::PermissionsExt;
            let locked = dir.join("locked");
            std::fs::create_dir(&locked).unwrap();
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
            // A root account reads it anyway, and then there is nothing to see.
            if std::fs::read_dir(&locked).is_err() {
                assert!(matches!(
                    probe(&locked).await,
                    Err(FolderProblem::Unreadable(_))
                ));
            }
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_cap_of_usize_max_does_not_overflow() {
        let request = run(&["echo", "hi"]).limited(usize::MAX, Duration::from_secs(10));
        let out = LocalHost::new()
            .run(&HostRef::Local, request)
            .await
            .unwrap();
        assert_eq!(out.stdout, b"hi\n");
        assert!(!out.truncated);
        let request = run(&["echo", "hi"]).limited(0, Duration::from_secs(10));
        let out = LocalHost::new()
            .run(&HostRef::Local, request)
            .await
            .unwrap();
        assert!(out.truncated);
        assert_eq!(out.stdout, b"");
    }

    #[tokio::test]
    async fn a_grandchild_holding_the_pipe_does_not_hold_the_call() {
        let started = std::time::Instant::now();
        let request = run(&["sh", "-c", "echo out; sleep 4 &"]);
        let out = LocalHost::new()
            .run(&HostRef::Local, request)
            .await
            .unwrap();
        assert_eq!(out.stdout, b"out\n");
        assert_eq!(out.code, Some(0));
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[tokio::test]
    async fn a_timeout_kills_the_whole_process_group() {
        let dir = std::env::temp_dir().join(format!("tauminus-pty-group-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pidfile = dir.join("pid");
        let script = format!("sleep 30 & echo $! > {}; wait", pidfile.display());
        let request = run(&["sh", "-c", &script]).limited(100, Duration::from_millis(500));
        assert_eq!(
            LocalHost::new().run(&HostRef::Local, request).await,
            Err(ExecError::TimedOut)
        );
        let pid = std::fs::read_to_string(&pidfile).unwrap().trim().to_owned();
        let mut gone = false;
        for _ in 0..40 {
            let alive = std::process::Command::new("kill")
                .args(["-0", &pid])
                .stderr(Stdio::null())
                .status()
                .unwrap()
                .success();
            if !alive {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(gone, "the grandchild outlived the call");
    }

    #[tokio::test]
    async fn the_environment_is_scrubbed_and_set_as_asked() {
        let host = LocalHost::new();
        let plain = host.run(&HostRef::Local, run(&["env"])).await.unwrap();
        let text = String::from_utf8_lossy(&plain.stdout).into_owned();
        assert!(
            text.contains("CARGO_"),
            "the test run inherits cargo's variables"
        );
        let mut request = run(&["env"]);
        request.env_remove = vec!["CARGO_*".into(), "PATH".into()];
        request.env = vec![("GIT_TERMINAL_PROMPT".into(), "0".into())];
        let out = host.run(&HostRef::Local, request).await;
        // `env` itself needs a PATH to be found in some setups; either it
        // ran without the variables, or it could not start at all.
        if let Ok(out) = out {
            let text = String::from_utf8_lossy(&out.stdout).into_owned();
            assert!(!text.contains("CARGO_"), "{text}");
            assert!(!text.lines().any(|l| l.starts_with("PATH=")));
            assert!(text.contains("GIT_TERMINAL_PROMPT=0"));
        }
        let mut request = run(&["sh", "-c", "echo \"${CARGO_PKG_NAME-unset}:$GIT_X\""]);
        request.env_remove = vec!["CARGO_PKG_NAME".into()];
        request.env = vec![("GIT_X".into(), "1".into())];
        let out = host.run(&HostRef::Local, request).await.unwrap();
        assert_eq!(out.stdout, b"unset:1\n");
        assert!(removes("GIT_CONFIG*", "GIT_CONFIG_COUNT"));
        assert!(removes("GIT_DIR", "GIT_DIR"));
        assert!(!removes("GIT_DIR", "GIT_DIR2"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_probe_that_cannot_start_reports_no_answer() {
        let host = LocalHost::new();
        // Every slot taken, as when four stuck calls hold them.
        let held = host.slots.acquire_many(4).await.unwrap();
        let path = HostPath::parse(OsFamily::Posix, "/").unwrap();
        assert_eq!(
            host.probe(&HostRef::Local, &path).await,
            Err(FolderProblem::TimedOut)
        );
        drop(held);
        assert_eq!(host.probe(&HostRef::Local, &path).await, Ok(()));
    }

    #[tokio::test]
    async fn a_run_past_the_slots_waits_inside_its_deadline() {
        let host = LocalHost::new();
        let held = host.slots.acquire_many(4).await.unwrap();
        let request = run(&["true"]).limited(10, Duration::from_millis(100));
        assert_eq!(
            host.run(&HostRef::Local, request).await,
            Err(ExecError::TimedOut)
        );
        drop(held);
    }

    #[tokio::test]
    async fn four_runs_go_at_once_and_the_rest_queue() {
        let host = LocalHost::new();
        let started = std::time::Instant::now();
        let runs = (0..8).map(|_| {
            let host = host.clone();
            tokio::spawn(async move { host.run(&HostRef::Local, run(&["sleep", "0.3"])).await })
        });
        for r in runs.collect::<Vec<_>>() {
            r.await.unwrap().unwrap();
        }
        // Two waves of four: a third wave would mean fewer than four slots.
        let took = started.elapsed();
        assert!(took >= Duration::from_millis(550), "{took:?}");
        assert!(took < Duration::from_millis(2500), "{took:?}");
    }

    #[tokio::test]
    async fn a_network_share_is_not_probed_here() {
        // Built from a Windows path; on Unix the probe still refuses it
        // before any file call.
        let path = HostPath::parse(OsFamily::Windows, r"\\srv\share\x").unwrap();
        let out = LocalHost::new().probe(&HostRef::Local, &path).await;
        assert!(matches!(out, Err(FolderProblem::Unreadable(_))));
    }

    #[tokio::test]
    async fn a_folder_that_lists_but_cannot_be_entered_is_unreadable() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("tauminus-pty-noexec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::set_permissions(dir.join("sub"), std::fs::Permissions::from_mode(0o644)).unwrap();
        let sub = dir.join("sub");
        // A root account enters it anyway, and then there is nothing to see.
        let root = std::process::Command::new("true")
            .current_dir(&sub)
            .status()
            .is_ok();
        if !root {
            assert!(std::fs::read_dir(&sub).is_ok(), "it lists");
            let path = HostPath::parse(OsFamily::Posix, sub.to_str().unwrap()).unwrap();
            let out = LocalHost::new().probe(&HostRef::Local, &path).await;
            assert!(
                matches!(&out, Err(FolderProblem::Unreadable(m)) if m.contains("entered")),
                "{out:?}"
            );
        }
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_parent_segment_would_pick_another_folder_through_a_link() {
        let dir = std::env::temp_dir().join(format!("tauminus-pty-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("real/sub")).unwrap();
        std::fs::create_dir_all(dir.join("a")).unwrap();
        std::fs::create_dir_all(dir.join("real/y")).unwrap();
        std::fs::create_dir_all(dir.join("a/y")).unwrap();
        std::os::unix::fs::symlink(dir.join("real/sub"), dir.join("a/link")).unwrap();
        let typed = format!("{}/a/link/../y", dir.display());
        // The OS enters real/y; collapsing `..` first would pick a/y.
        let entered = std::fs::canonicalize(&typed).unwrap();
        let collapsed = std::fs::canonicalize(dir.join("a/y")).unwrap();
        assert_ne!(entered, collapsed);
        // So the path is refused, and the probe is never asked about it.
        assert_eq!(
            HostPath::parse(OsFamily::Posix, &typed),
            Err(tauminus_domain::PathError::Parent)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_program_in_the_folder_is_never_run_by_a_probe() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("tauminus-pty-hostile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("ran");
        for name in ["true", "cmd", "sh"] {
            let program = dir.join(name);
            std::fs::write(
                &program,
                format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
            )
            .unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path = HostPath::parse(OsFamily::Posix, dir.to_str().unwrap()).unwrap();
        assert_eq!(LocalHost::new().probe(&HostRef::Local, &path).await, Ok(()));
        // The old probe started `true` with this folder as its directory, so
        // a `PATH` entry of `.` ran the folder's own. Give a late run time.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!marker.exists(), "the probe ran a program from the folder");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_blocked_probe_keeps_its_slot_until_the_work_ends() {
        let slots = Arc::new(Semaphore::new(4));
        let (release, hold) = std::sync::mpsc::channel::<()>();
        let hold = Arc::new(std::sync::Mutex::new(hold));
        // Four probes stuck past their wait: each times out.
        for _ in 0..4 {
            let hold = Arc::clone(&hold);
            let out = bounded_blocking(Arc::clone(&slots), Duration::from_millis(50), move || {
                // Until released, as a read on a dead mount would be.
                let _ = hold.lock().unwrap().recv_timeout(Duration::from_secs(5));
                Ok(())
            })
            .await;
            assert_eq!(out, Err(FolderProblem::TimedOut));
        }
        // Every waiter is gone, yet no slot is free: the closures still run.
        assert_eq!(slots.available_permits(), 0);
        let fifth =
            bounded_blocking(Arc::clone(&slots), Duration::from_millis(50), || Ok(())).await;
        assert_eq!(fifth, Err(FolderProblem::TimedOut));
        // Release them: the slots come back once the work ends.
        for _ in 0..4 {
            release.send(()).unwrap();
        }
        let freed = tokio::time::timeout(Duration::from_secs(5), slots.acquire_many(4)).await;
        assert!(freed.is_ok(), "the slots never came back");
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tauminus-pty-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn at(dir: &Path) -> HostPath {
        HostPath::parse(OsFamily::Posix, dir.to_str().unwrap()).unwrap()
    }

    #[tokio::test]
    async fn a_listing_holds_folders_and_links_to_folders_only() {
        use std::os::unix::ffi::OsStrExt;
        let dir = scratch("list");
        for name in ["with space", "it's", "back\\slash", "line\nbreak", "-rf"] {
            std::fs::create_dir(dir.join(name)).unwrap();
        }
        std::fs::create_dir(dir.join(std::ffi::OsStr::from_bytes(b"bad\xff"))).unwrap();
        std::fs::write(dir.join("file"), "x").unwrap();
        std::os::unix::fs::symlink(dir.join("-rf"), dir.join("to-dir")).unwrap();
        std::os::unix::fs::symlink(dir.join("file"), dir.join("to-file")).unwrap();
        std::os::unix::fs::symlink(dir.join("gone"), dir.join("broken")).unwrap();
        let scan = LocalHost::new()
            .list(&HostRef::Local, &at(&dir))
            .await
            .unwrap();
        assert!(scan.complete);
        let mut names: Vec<_> = scan
            .folders
            .iter()
            .map(|f| (f.name.as_str(), f.exact_name, f.link))
            .collect();
        names.sort_unstable();
        assert_eq!(
            names,
            [
                ("-rf", true, false),
                ("back\\slash", true, false),
                ("bad\u{fffd}", false, false),
                ("it's", true, false),
                ("line\nbreak", true, false),
                ("to-dir", true, true),
                ("with space", true, false),
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_link_to_a_network_share_is_known_by_its_target() {
        for share in [r"\\server\share", "//server/share", r"\\?\UNC\server\share"] {
            assert!(is_unc(Path::new(share)), "{share}");
        }
        for local in [
            r"C:\Work",
            r"\\?\C:\Work",
            r"\\.\pipe\x",
            "/srv/app",
            "app",
            r"\\",
        ] {
            assert!(!is_unc(Path::new(local)), "{local}");
        }
    }

    /// A walk with the shares of Windows and a table of drives: the letters
    /// listed are mapped network drives, any other is local.
    fn walking(remote: &'static [char]) -> Links<'static> {
        Links {
            walk: true,
            share: Box::leak(Box::new(move |p: &Path| {
                names_remote(p, &|letter| {
                    if remote.contains(&letter.to_ascii_uppercase()) {
                        Drive::NotLocal
                    } else {
                        Drive::Local
                    }
                })
            })),
        }
    }

    #[test]
    fn a_target_on_a_mapped_network_drive_is_known_by_the_drive_table() {
        let table = |letter: char| match letter.to_ascii_uppercase() {
            'Z' | 'Y' => Drive::NotLocal,
            _ => Drive::Local,
        };
        for remote in [
            r"Z:\data",
            "z:/data",
            r"Z:",
            r"Z:data",
            r"\\?\Z:\data",
            "//?/y:/data",
            r"\\server\share",
        ] {
            assert!(names_remote(Path::new(remote), &table), "{remote}");
        }
        for local in [
            r"C:\Work",
            r"\\?\C:\Work",
            "Zed",
            "ZZ:/x",
            r"data\Z:",
            "/srv/Z:",
            "",
            "Z",
        ] {
            assert!(!names_remote(Path::new(local), &table), "{local}");
        }
        // The table is asked only for a drive letter, once per target.
        let asked = std::cell::RefCell::new(Vec::new());
        names_remote(Path::new(r"X:\a\Z:"), &|l| {
            asked.borrow_mut().push(l);
            Drive::Local
        });
        assert_eq!(asked.into_inner(), ['X']);
    }

    #[test]
    fn a_chain_of_links_to_a_mapped_drive_is_shown_and_never_followed() {
        use std::os::unix::fs::symlink;
        let dir = scratch("mapped");
        std::fs::create_dir(dir.join("real")).unwrap();
        // far -> near -> Z:\data, with Z mapped to a share. On Unix that text is
        // a plain relative name, so nothing here can leave the machine.
        symlink(r"Z:\data", dir.join("near")).unwrap();
        symlink("near", dir.join("far")).unwrap();
        symlink(r"C:\data", dir.join("local")).unwrap();
        let links = walking(&['Z']);
        let mut scan = list_dir(&dir, 100, &links).unwrap();
        scan.folders.sort_by(|a, b| a.name.cmp(&b.name));
        let rows: Vec<_> = scan
            .folders
            .iter()
            .map(|f| (f.name.as_str(), f.denied.as_deref()))
            .collect();
        assert_eq!(
            rows,
            [
                ("far", Some(SHARE_LINK)),
                ("near", Some(SHARE_LINK)),
                ("real", None),
            ]
        );
        assert_eq!(resolve_links(&dir.join("far"), &links), Err(Unsafe::Share));
        // With no drive mapped to a share the same text is a local name that
        // is not there.
        assert_eq!(
            resolve_links(&dir.join("far"), &walking(&[])),
            Err(Unsafe::Missing)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_link_through_a_file_is_not_a_folder_to_offer() {
        use std::os::unix::fs::symlink;
        let dir = scratch("viafile");
        std::fs::create_dir(dir.join("real")).unwrap();
        std::fs::write(dir.join("file"), b"x").unwrap();
        // The system refuses `file/..`, so a link written with it leads nowhere.
        symlink("file/../real", dir.join("bad")).unwrap();
        symlink("real", dir.join("good")).unwrap();
        for links in [host_links(), walking(&[])] {
            assert_eq!(
                resolve_links(&dir.join("bad"), &links),
                Err(Unsafe::NotFolder)
            );
            assert_eq!(
                resolve_links(&dir.join("good"), &links),
                Ok(dir.join("real"))
            );
            let names: Vec<_> = list_dir(&dir, 100, &links)
                .unwrap()
                .folders
                .into_iter()
                .map(|f| f.name)
                .collect();
            assert!(!names.contains(&"bad".to_owned()), "{names:?}");
            assert!(names.contains(&"good".to_owned()));
            // The same path typed is refused with the reason.
            assert!(matches!(
                probe_dir(&dir.join("file").join("..").join("real"), &links),
                Err(FolderProblem::Unreadable(why)) if why.contains("not a folder")
            ));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_chain_of_links_to_a_share_is_shown_and_never_followed() {
        use std::os::unix::fs::symlink;
        let dir = scratch("chain");
        std::fs::create_dir(dir.join("real")).unwrap();
        // far -> near -> //server/share: only `near` names the share.
        symlink("//server/share", dir.join("near")).unwrap();
        symlink("near", dir.join("far")).unwrap();
        // via -> sub/../real: a relative chain through a folder.
        std::fs::create_dir(dir.join("sub")).unwrap();
        symlink("sub/../real", dir.join("via")).unwrap();
        symlink(dir.join("via"), dir.join("abs")).unwrap();
        // loop -> back -> loop.
        symlink("back", dir.join("loop")).unwrap();
        symlink("loop", dir.join("back")).unwrap();
        // The share check runs as on Windows. On Unix `//server/share` is a
        // local path that does not exist, so nothing leaves this machine.
        let links = walking(&[]);
        let mut scan = list_dir(&dir, 100, &links).unwrap();
        scan.folders.sort_by(|a, b| a.name.cmp(&b.name));
        let rows: Vec<_> = scan
            .folders
            .iter()
            .map(|f| (f.name.as_str(), f.denied.as_deref()))
            .collect();
        assert_eq!(
            rows,
            [
                ("abs", None),
                ("far", Some(SHARE_LINK)),
                ("near", Some(SHARE_LINK)),
                ("real", None),
                ("sub", None),
                ("via", None),
            ]
        );
        assert_eq!(
            resolve_links(&dir.join("abs"), &links),
            Ok(dir.join("real"))
        );
        assert_eq!(
            resolve_links(&dir.join("loop"), &links),
            Err(Unsafe::TooDeep)
        );
        // A typed path through the chain is refused the same way.
        assert!(matches!(
            probe_dir(&dir.join("far").join("x"), &links),
            Err(FolderProblem::Unreadable(why)) if why.contains("network share")
        ));
        assert_eq!(probe_dir(&dir.join("abs"), &links), Ok(dir.join("real")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_listing_stops_at_its_cap_and_says_so() {
        let dir = scratch("cap");
        for i in 0..5 {
            std::fs::create_dir(dir.join(i.to_string())).unwrap();
        }
        let scan = list_dir(&dir, 3, &host_links()).unwrap();
        assert_eq!(scan.folders.len(), 3);
        assert!(!scan.complete);
        let scan = list_dir(&dir, 5, &host_links()).unwrap();
        assert_eq!(scan.folders.len(), 5);
        assert!(scan.complete);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_locked_folder_is_listed_with_its_reason_and_a_missing_one_fails() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("deny");
        let locked = dir.join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let scan = LocalHost::new()
            .list(&HostRef::Local, &at(&dir))
            .await
            .unwrap();
        // A root account opens it anyway.
        if std::fs::read_dir(&locked).is_err() {
            let reason = scan.folders[0].denied.as_deref().unwrap_or_default();
            assert!(reason.starts_with("permission denied"), "{reason}");
        }
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        let out = LocalHost::new()
            .list(&HostRef::Local, &at(&dir.join("nope")))
            .await;
        assert_eq!(out, Err(FolderProblem::Missing));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn home_and_listing_refuse_a_saved_host_and_a_share() {
        let host = LocalHost::new();
        let saved = HostRef::Saved(tauminus_domain::HostId::parse("web").unwrap());
        assert!(matches!(
            host.home(&saved).await,
            Err(FolderProblem::Unreachable(_))
        ));
        assert!(matches!(
            host.list(&saved, &at(Path::new("/"))).await,
            Err(FolderProblem::Unreachable(_))
        ));
        let home = host.home(&HostRef::Local).await.unwrap();
        assert_eq!(home.family(), OsFamily::Posix);
        let share = HostPath::parse(OsFamily::Windows, r"\\evil\share").unwrap();
        assert!(matches!(
            host.list(&HostRef::Local, &share).await,
            Err(FolderProblem::Unreadable(_))
        ));
    }
}

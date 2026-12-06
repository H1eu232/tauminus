// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Local filesystem implementation of [`ProjectFs`] for This computer
//! (ADR 0041, ADR 0010).
//!
//! Runs blocking filesystem operations on Tokio's blocking pool, enforces
//! ADR 0010 listing caps (100 000 entries / 32 MiB of names), marks unreadable
//! entries as [`EntryKind::NoAccess`], and enforces the Unix hard-link and
//! owner/group checks for [`FsError::CannotReplace`].

use std::ffi::OsStr;
use std::fs::{File, Metadata};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use tauminus_app::ports::{
    Admission, BoxFuture, EntryKind, FsError, FsStat, ProjectFs, ProjectReadHandle, ProjectStage,
    PublishTarget, RemoteEntry,
};
use tauminus_domain::OsFamily;
use tauminus_domain::project_files::{LIST_MAX_ENTRIES, LIST_MAX_NAME_BYTES};

/// Chunk size for streaming copies into a staged file (ADR 0041).
const COPY_CHUNK: usize = 256 * 1024;
/// Longest single filename kept in a listing (ADR 0010).
const MAX_LIST_NAME: usize = 4096;

#[cfg(unix)]
#[path = "local_fs/unix.rs"]
mod platform;
#[cfg(windows)]
#[path = "local_fs/windows.rs"]
mod platform;

use platform::{Located, Root};

#[cfg(windows)]
pub(crate) use platform::create_private_directory;
#[cfg(all(windows, test))]
pub(crate) use platform::tests::{git_test_dacl, git_test_link_count, set_test_dacl};

/// Own Git lockfiles and newly created ref directories. Locate each entry
/// relative to the pinned repository directory, without following components.
pub(crate) struct GitLocks {
    root: Root,
    path: PathBuf,
    entries: Vec<(PathBuf, EntryKind)>,
}

impl GitLocks {
    pub(crate) fn open(path: &Path) -> Result<Self, FsError> {
        Ok(Self {
            root: Root::open(path.to_owned())?,
            path: path.to_owned(),
            entries: Vec::new(),
        })
    }

    pub(crate) fn lock(&mut self, name: &Path) -> Result<(), FsError> {
        let path = self.path.join(name);
        self.root.locate(&path)?.create(false)?;
        self.entries.push((path, EntryKind::File));
        Ok(())
    }

    #[cfg(windows)]
    pub(crate) fn protect_git_index(&self, temporary: &Path) -> Result<(), FsError> {
        self.root.locate(temporary)?.protect_git_index()
    }

    #[cfg(windows)]
    pub(crate) fn publish_git_index(
        &self,
        temporary: &Path,
        had_index: bool,
    ) -> Result<(), FsError> {
        self.publish_git_index_with(temporary, had_index, || Ok(()))
    }

    #[cfg(windows)]
    pub(crate) fn publish_git_index_with(
        &self,
        temporary: &Path,
        had_index: bool,
        before_publish: impl FnOnce() -> std::io::Result<()>,
    ) -> Result<(), FsError> {
        let source = self.root.locate(temporary)?;
        let destination = self.root.locate(&self.path.join("index"))?;
        // Our empty index.lock was created normally inside .git, just as
        // Git would create a new index. It carries the resulting inherited ACL.
        let policy = if had_index {
            self.root.locate(&self.path.join("index"))?
        } else {
            self.root.locate(&self.path.join("index.lock"))?
        };
        source.publish_git_index(&destination, &policy, had_index, before_publish)
    }

    #[cfg(unix)]
    pub(crate) fn publish_git_index(&self, temporary: &Path) -> std::io::Result<()> {
        std::fs::rename(temporary, self.path.join("index"))
    }

    pub(crate) fn create_ref_parents(&mut self, parent: &Path) -> Result<(), FsError> {
        let mut path = self.path.clone();
        for component in parent.components() {
            let std::path::Component::Normal(name) = component else {
                return Err(FsError::EscapesRoot);
            };
            path.push(name);
            let entry = self.root.locate(&path)?;
            match entry.mkdir() {
                Ok(()) => self.entries.push((path.clone(), EntryKind::Dir)),
                Err(FsError::AlreadyExists(_)) if entry.lstat()?.entry.kind == EntryKind::Dir => (),
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

impl Drop for GitLocks {
    fn drop(&mut self) {
        for (path, kind) in self.entries.iter().rev() {
            if let Ok(entry) = self.root.locate(path) {
                let _ = entry.remove_git_entry(*kind);
            }
        }
    }
}

#[derive(Clone, Copy)]
enum RenameMode {
    NoReplace,
    Replace,
    PublishReplace(PublishTarget),
}

/// Local filesystem adapter for This computer.
#[derive(Debug, Default)]
pub struct LocalProjectFs {
    root: Option<Arc<Root>>,
    #[cfg(all(test, unix))]
    after_copy: Option<fn(&Path)>,
}

impl LocalProjectFs {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            root: None,
            #[cfg(all(test, unix))]
            after_copy: None,
        }
    }

    fn rooted<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Arc<Root>) -> Result<T, FsError> + Send + 'static,
    ) -> BoxFuture<'static, Result<T, FsError>> {
        let root = self.root.clone();
        Box::pin(async move {
            let root = root.ok_or_else(|| FsError::Io("local project root is not open".into()))?;
            run_blocking(move || work(&root)).await
        })
    }

    fn rename(
        &self,
        from: &str,
        to: &str,
        mode: RenameMode,
    ) -> BoxFuture<'static, Result<(), FsError>> {
        let (from, to) = (PathBuf::from(from), PathBuf::from(to));
        self.rooted(move |root| {
            let from = root.locate(&from)?;
            let to = root.locate(&to)?;
            #[cfg(unix)]
            let mode = if matches!(mode, RenameMode::Replace) {
                match to.lstat() {
                    Ok(target) => {
                        check_replacement(&from.lstat()?, &target, to.path())?;
                        mode
                    }
                    Err(FsError::NotFound(_)) => RenameMode::NoReplace,
                    Err(error) => return Err(error),
                }
            } else {
                mode
            };
            from.rename(&to, mode)
        })
    }
}

impl ProjectFs for LocalProjectFs {
    fn bind_root(
        self: Arc<Self>,
        root: &str,
    ) -> BoxFuture<'_, Result<Arc<dyn ProjectFs>, FsError>> {
        let root = PathBuf::from(root);
        Box::pin(async move {
            let root = run_blocking(move || Root::open(root)).await?;
            Ok(Arc::new(Self {
                root: Some(Arc::new(root)),
                #[cfg(all(test, unix))]
                after_copy: self.after_copy,
            }) as Arc<dyn ProjectFs>)
        })
    }

    fn family(&self) -> OsFamily {
        if cfg!(windows) {
            OsFamily::Windows
        } else {
            OsFamily::Posix
        }
    }

    fn canonicalize<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<String, FsError>> {
        let path = PathBuf::from(path);
        self.rooted(move |root| {
            let resolved = root.canonicalize(&path)?;
            resolved
                .into_os_string()
                .into_string()
                .map_err(|_| FsError::Io(format!("{}: path is not valid UTF-8", path.display())))
        })
    }

    fn stat<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<FsStat, FsError>> {
        let path = PathBuf::from(path);
        self.rooted(move |root| {
            let resolved = root.canonicalize(&path)?;
            root.locate(&resolved)?.lstat()
        })
    }

    fn lstat<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<FsStat, FsError>> {
        let path = PathBuf::from(path);
        self.rooted(move |root| root.locate(&path)?.lstat())
    }

    fn list<'a>(&'a self, dir: &'a str) -> BoxFuture<'a, Result<Vec<RemoteEntry>, FsError>> {
        let dir = PathBuf::from(dir);
        self.rooted(move |root| root.locate(&dir)?.list())
    }

    fn open_read<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<Box<dyn ProjectReadHandle>, FsError>> {
        let path = PathBuf::from(path);
        self.rooted(move |root| {
            let file = root.locate(&path)?.open_regular(false)?;
            Ok(Box::new(LocalRead {
                file: Arc::new(Mutex::new(file)),
                path,
            }) as Box<dyn ProjectReadHandle>)
        })
    }

    fn probe_writable<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<(), FsError>> {
        let path = PathBuf::from(path);
        self.rooted(move |root| root.locate(&path)?.open_regular(true).map(drop))
    }

    fn write_staged<'a>(
        &'a self,
        staged_path: &'a str,
        data: &'a [u8],
        mode: Option<u32>,
    ) -> BoxFuture<'a, Result<Box<dyn ProjectStage>, FsError>> {
        let staged = PathBuf::from(staged_path);
        let data = data.to_vec();
        self.rooted(move |root| {
            let staged = root.locate(&staged)?;
            write_staged_file(root, &staged, mode, |file| {
                file.write_all(&data)
                    .map_err(|error| map_io(error, staged.path()))
            })
        })
    }

    fn copy_to_staged<'a>(
        &'a self,
        from: &'a str,
        staged_to: &'a str,
        mode: Option<u32>,
    ) -> BoxFuture<'a, Result<Box<dyn ProjectStage>, FsError>> {
        let from = PathBuf::from(from);
        let staged = PathBuf::from(staged_to);
        #[cfg(all(test, unix))]
        let after_copy = self.after_copy;
        self.rooted(move |root| {
            let mut source = root.locate(&from)?.open_regular(false)?;
            let staged = root.locate(&staged)?;
            write_staged_file(root, &staged, mode, |file| {
                let mut buf = vec![0; COPY_CHUNK];
                loop {
                    let count = source
                        .read(&mut buf)
                        .map_err(|error| map_io(error, &from))?;
                    if count == 0 {
                        #[cfg(all(test, unix))]
                        if let Some(hook) = after_copy {
                            hook(&from);
                        }
                        return Ok(());
                    }
                    file.write_all(&buf[..count])
                        .map_err(|error| map_io(error, staged.path()))?;
                }
            })
        })
    }

    fn rename_no_replace<'a>(
        &'a self,
        from: &'a str,
        to: &'a str,
    ) -> BoxFuture<'a, Result<(), FsError>> {
        self.rename(from, to, RenameMode::NoReplace)
    }

    fn rename_replace<'a>(
        &'a self,
        from: &'a str,
        to: &'a str,
    ) -> BoxFuture<'a, Result<(), FsError>> {
        self.rename(from, to, RenameMode::Replace)
    }

    fn mkdir<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<(), FsError>> {
        let path = PathBuf::from(path);
        self.rooted(move |root| root.locate(&path)?.mkdir())
    }

    fn create_empty_file<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<(), FsError>> {
        let path = PathBuf::from(path);
        self.rooted(move |root| root.locate(&path)?.create(false).map(drop))
    }
}

struct LocalRead {
    file: Arc<Mutex<File>>,
    path: PathBuf,
}

impl ProjectReadHandle for LocalRead {
    fn stat(&self) -> BoxFuture<'_, Result<FsStat, FsError>> {
        let file = self.file.clone();
        let path = self.path.clone();
        Box::pin(async move {
            run_blocking(move || {
                let file = file
                    .lock()
                    .map_err(|error| FsError::Io(error.to_string()))?;
                let meta = file.metadata().map_err(|error| map_io(error, &path))?;
                meta_to_stat(&path, &meta)
            })
            .await
        })
    }

    fn read_at(&self, offset: u64, len: u64) -> BoxFuture<'_, Result<Vec<u8>, FsError>> {
        let file = self.file.clone();
        let path = self.path.clone();
        Box::pin(async move {
            run_blocking(move || {
                let mut file = file
                    .lock()
                    .map_err(|error| FsError::Io(error.to_string()))?;
                file.seek(SeekFrom::Start(offset))
                    .map_err(|error| map_io(error, &path))?;
                let mut bytes = Vec::new();
                (&mut *file)
                    .take(len)
                    .read_to_end(&mut bytes)
                    .map_err(|error| map_io(error, &path))?;
                Ok(bytes)
            })
            .await
        })
    }
}

async fn run_blocking<T, F>(work: F) -> Result<T, FsError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, FsError> + Send + 'static,
{
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| FsError::Io(e.to_string()))?
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "used directly as a `Result::map_err` callback"
)]
fn map_io(error: std::io::Error, path: &Path) -> FsError {
    let label = path.display().to_string();
    match error.kind() {
        ErrorKind::NotFound => FsError::NotFound(label),
        ErrorKind::PermissionDenied => FsError::PermissionDenied(label),
        ErrorKind::AlreadyExists => FsError::AlreadyExists(label),
        ErrorKind::NotADirectory => FsError::NotADirectory(label),
        ErrorKind::CrossesDevices => FsError::CrossDevice,
        _ => FsError::Io(format!("{label}: {error}")),
    }
}

fn read_listing<N: AsRef<OsStr>>(
    items: impl IntoIterator<Item = Result<N, FsError>>,
    stat: impl Fn(&OsStr) -> Result<FsStat, FsError>,
) -> Result<Vec<RemoteEntry>, FsError> {
    let mut entries = Vec::new();
    let mut name_bytes = 0;
    let mut seen = 0;
    for item in items {
        let item = match item {
            Ok(item) => item,
            Err(FsError::PermissionDenied(_)) => continue,
            Err(error) => return Err(error),
        };
        let raw = item.as_ref();
        if raw == "." || raw == ".." {
            continue;
        }
        let len = raw.as_encoded_bytes().len();
        seen += 1;
        name_bytes += len;
        if seen > LIST_MAX_ENTRIES || name_bytes > LIST_MAX_NAME_BYTES {
            return Err(FsError::TooManyEntries(LIST_MAX_ENTRIES));
        }
        let Some(name) = raw.to_str().filter(|_| len <= MAX_LIST_NAME) else {
            continue;
        };
        match stat(raw) {
            Ok(meta) => entries.push(meta.entry),
            Err(FsError::PermissionDenied(_)) => entries.push(RemoteEntry {
                name: name.to_owned(),
                kind: EntryKind::NoAccess,
                size: 0,
                modified: None,
                mode: None,
                uid: None,
                gid: None,
                owner: None,
                group: None,
            }),
            Err(_) => {}
        }
    }
    Ok(entries)
}

fn relative_path<'a>(
    path: &'a Path,
    original: &Path,
    canonical: &Path,
) -> Result<&'a Path, FsError> {
    let relative = path
        .strip_prefix(canonical)
        .or_else(|_| path.strip_prefix(original))
        .map_err(|_| FsError::EscapesRoot)?;
    if relative
        .components()
        .any(|part| !matches!(part, std::path::Component::Normal(_)))
    {
        return Err(FsError::EscapesRoot);
    }
    Ok(relative)
}

#[cfg(all(test, target_os = "linux"))]
mod acl_test_hooks {
    use std::cell::RefCell;
    use std::fs::File;
    use std::os::unix::fs::PermissionsExt as _;

    use xattr::FileExt as _;

    type Action = Box<dyn FnOnce()>;
    pub(super) type State = (u32, Option<Vec<u8>>);

    #[derive(Default)]
    pub(super) struct Hooks {
        pub(super) states: Vec<State>,
        pub(super) after_apply_acl: Option<Action>,
        pub(super) before_rename: Option<Action>,
    }

    thread_local! {
        pub(super) static HOOKS: RefCell<Option<Hooks>> = const { RefCell::new(None) };
    }

    pub(super) fn record(file: &File) {
        HOOKS.with_borrow_mut(|hooks| {
            if let Some(hooks) = hooks {
                let mode = file.metadata().unwrap().permissions().mode() & 0o777;
                let acl = file.get_xattr("system.posix_acl_access").unwrap();
                hooks.states.push((mode, acl));
            }
        });
    }

    pub(super) fn run(take: impl FnOnce(&mut Hooks) -> Option<Action>) {
        let action = HOOKS.with_borrow_mut(|hooks| hooks.as_mut().and_then(take));
        if let Some(action) = action {
            action();
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod macos_acl_test_hooks {
    use std::cell::RefCell;
    use std::fs::File;
    use std::os::unix::fs::PermissionsExt as _;

    type Action = Box<dyn FnOnce()>;

    #[derive(Default)]
    pub(super) struct Hooks {
        pub(super) states: Vec<(u32, u64)>,
        pub(super) before_create: Option<Action>,
        pub(super) before_target_verify: Option<Action>,
        pub(super) before_rename: Option<Action>,
    }

    thread_local! {
        pub(super) static HOOKS: RefCell<Option<Hooks>> = const { RefCell::new(None) };
    }

    pub(super) fn record(file: &File) {
        HOOKS.with_borrow_mut(|hooks| {
            if let Some(hooks) = hooks {
                let meta = file.metadata().unwrap();
                hooks
                    .states
                    .push((meta.permissions().mode() & 0o777, meta.len()));
            }
        });
    }

    pub(super) fn run(take: impl FnOnce(&mut Hooks) -> Option<Action>) {
        let action = HOOKS.with_borrow_mut(|hooks| hooks.as_mut().and_then(take));
        if let Some(action) = action {
            action();
        }
    }
}

#[cfg(unix)]
fn apply_mode(file: &File, mode: Option<u32>, path: &Path) -> Result<(), FsError> {
    use std::os::unix::fs::PermissionsExt as _;
    let bits = mode.unwrap_or_else(|| platform::local_umask().map_or(0o600, |mask| 0o644 & !mask));
    file.set_permissions(std::fs::Permissions::from_mode(bits & 0o777))
        .map_err(|error| map_io(error, path))?;
    #[cfg(all(test, target_os = "linux"))]
    acl_test_hooks::record(file);
    #[cfg(all(test, target_os = "macos"))]
    macos_acl_test_hooks::record(file);
    Ok(())
}

#[cfg(unix)]
fn make_stage_private(file: &File, path: &Path) -> Result<(), FsError> {
    // On Linux this also zeroes the ACL mask before removing the access ACL.
    apply_mode(file, Some(0o600), path)?;
    #[cfg(target_os = "linux")]
    platform::strip_posix_acl(file)
        .and_then(|()| platform::verify_no_posix_acl(file))
        .map_err(|error| map_io(error, path))?;
    #[cfg(target_os = "macos")]
    platform::verify_no_macos_acl(file, path)?;
    Ok(())
}

fn write_staged_file(
    root: &Arc<Root>,
    staged: &Located,
    mode: Option<u32>,
    write: impl FnOnce(&mut File) -> Result<(), FsError>,
) -> Result<Box<dyn ProjectStage>, FsError> {
    #[cfg(not(unix))]
    let _ = mode;
    #[cfg(target_os = "macos")]
    staged.ensure_private_staging_parent()?;
    #[cfg(all(test, target_os = "macos"))]
    macos_acl_test_hooks::run(|hooks| hooks.before_create.take());
    let mut file = staged.create(true)?;
    #[cfg(unix)]
    let identity = platform::stage_identity(&file, staged.path())?;
    let result = (|| {
        // Even an umask that strips owner bits leaves the stage at 0600.
        // Verify the still-empty stage in case inheritance changed during creation.
        #[cfg(unix)]
        make_stage_private(&file, staged.path())?;
        write(&mut file)?;
        file.sync_all()
            .map_err(|error| map_io(error, staged.path()))?;
        let meta = file
            .metadata()
            .map_err(|error| map_io(error, staged.path()))?;
        meta_to_stat(staged.path(), &meta)
    })();
    match result {
        Ok(stat) => Ok(Box::new(LocalStage {
            root: Arc::clone(root),
            path: staged.path().to_owned(),
            file,
            #[cfg(unix)]
            identity,
            #[cfg(unix)]
            desired_mode: mode,
            stat,
            finished: false,
        })),
        Err(primary) => {
            #[cfg(unix)]
            let cleanup = staged.discard_stage(&file, identity);
            #[cfg(windows)]
            let cleanup = staged.discard_stage(&file);
            Err(match cleanup {
                Ok(()) => primary,
                Err(error) => attach_cleanup_error(primary, staged.path(), &error.to_string()),
            })
        }
    }
}

fn attach_cleanup_error(primary: FsError, stage_path: &Path, detail: &str) -> FsError {
    append_error_detail(
        primary,
        &format!(
            "; staged file may remain at {}: {detail}",
            stage_path.display()
        ),
    )
}

fn append_error_detail(mut primary: FsError, detail: &str) -> FsError {
    match &mut primary {
        FsError::CannotReplace { reason, .. }
        | FsError::NotFound(reason)
        | FsError::PermissionDenied(reason)
        | FsError::AlreadyExists(reason)
        | FsError::NotADirectory(reason)
        | FsError::NotAFile(reason)
        | FsError::Disconnected(reason)
        | FsError::Unsupported(reason)
        | FsError::NotAdmitted(reason)
        | FsError::WithContext { detail: reason, .. }
        | FsError::Io(reason) => reason.push_str(detail),
        FsError::EscapesRoot | FsError::CrossDevice | FsError::TooManyEntries(_) => {
            return FsError::WithContext {
                primary: Box::new(primary),
                detail: detail.to_owned(),
            };
        }
    }
    primary
}

struct LocalStage {
    root: Arc<Root>,
    path: PathBuf,
    file: File,
    #[cfg(unix)]
    identity: platform::StageIdentity,
    #[cfg(unix)]
    desired_mode: Option<u32>,
    stat: FsStat,
    finished: bool,
}

impl LocalStage {
    fn publish(
        mut self: Box<Self>,
        to: &str,
        mode: RenameMode,
        admit: Option<Admission>,
    ) -> BoxFuture<'static, Result<(), FsError>> {
        let to = PathBuf::from(to);
        run_blocking_future(move || {
            // This computer has no policy to change, but a stage honours the
            // same last word as any other: nothing is awaited from here to
            // the rename.
            let result = match admit {
                Some(admit) => admit()
                    .map_err(FsError::NotAdmitted)
                    .and_then(|()| self.publish_to(&to, mode)),
                None => self.publish_to(&to, mode),
            };
            self.finished = true;
            result.map_err(|primary| match self.cleanup() {
                Ok(()) => primary,
                Err(error) => attach_cleanup_error(primary, &self.path, &error.to_string()),
            })
        })
    }

    fn publish_to(&self, to: &Path, mode: RenameMode) -> Result<(), FsError> {
        let target = self.root.locate(to)?;
        #[cfg(unix)]
        {
            let staged = self
                .root
                .locate(&self.path)
                .map_err(|_| stage_changed(&self.path))?;
            let source_stat = staged.verify_stage(&self.file, self.identity)?;
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            let mut access = None;
            if let RenameMode::PublishReplace(expected) = mode {
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                let (target_stat, identity) = target.lstat_with_identity()?;
                #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                let target_stat = target.lstat()?;
                check_publish_target(self.desired_mode, &target_stat, expected, target.path())?;
                check_replacement(&source_stat, &target_stat, target.path())?;
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                if expected.kind == EntryKind::File {
                    access = Some(target.capture_publish_acl(target_stat, identity)?);
                }
            } else if matches!(mode, RenameMode::NoReplace) {
                match target.lstat() {
                    Ok(_) => {
                        return Err(FsError::AlreadyExists(target.path().display().to_string()));
                    }
                    Err(FsError::NotFound(_)) => {}
                    Err(error) => return Err(error),
                }
            }
            let result = (|| {
                #[cfg(target_os = "linux")]
                platform::verify_no_posix_acl(&self.file)
                    .map_err(|error| map_io(error, staged.path()))?;
                #[cfg(target_os = "macos")]
                platform::verify_no_macos_acl(&self.file, staged.path())?;
                #[cfg(all(test, target_os = "macos"))]
                macos_acl_test_hooks::run(|hooks| hooks.before_target_verify.take());
                // Keep the stage private until the destination checks succeed.
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                if let Some(access) = &access {
                    access.verify(&target)?;
                }
                #[cfg(target_os = "linux")]
                {
                    if let Some(access) = &access {
                        access.apply_to(&self.file, staged.path(), &target)?;
                        access.verify(&target)?;
                    } else {
                        apply_mode(&self.file, self.desired_mode, staged.path())?;
                    }
                }
                #[cfg(not(target_os = "linux"))]
                apply_mode(&self.file, self.desired_mode, staged.path())?;
                #[cfg(all(test, target_os = "linux"))]
                acl_test_hooks::run(|hooks| hooks.before_rename.take());
                #[cfg(all(test, target_os = "macos"))]
                macos_acl_test_hooks::run(|hooks| hooks.before_rename.take());
                staged.rename(&target, mode)
            })();
            if let Err(error) = result {
                return Err(match make_stage_private(&self.file, staged.path()) {
                    Ok(()) => error,
                    Err(rollback) => attach_cleanup_error(
                        error,
                        staged.path(),
                        &format!("permission rollback failed: {rollback}"),
                    ),
                });
            }
        }
        #[cfg(windows)]
        target.publish_stage(&self.file, mode)?;
        Ok(())
    }

    fn cleanup(&self) -> Result<(), FsError> {
        #[cfg(unix)]
        return self
            .root
            .locate(&self.path)?
            .discard_stage(&self.file, self.identity);
        #[cfg(windows)]
        platform::discard_stage(&self.file, &self.path)
    }
}

impl Drop for LocalStage {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.cleanup();
        }
    }
}

impl ProjectStage for LocalStage {
    fn stat(&self) -> &FsStat {
        &self.stat
    }

    fn publish_replace_if(
        self: Box<Self>,
        to: &str,
        expected: PublishTarget,
        admit: Option<Admission>,
    ) -> BoxFuture<'static, Result<(), FsError>> {
        self.publish(to, RenameMode::PublishReplace(expected), admit)
    }

    fn publish_no_replace(self: Box<Self>, to: &str) -> BoxFuture<'static, Result<(), FsError>> {
        self.publish(to, RenameMode::NoReplace, None)
    }

    fn discard(mut self: Box<Self>) -> BoxFuture<'static, Result<(), FsError>> {
        run_blocking_future(move || {
            self.finished = true;
            self.cleanup()
        })
    }
}

fn run_blocking_future<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, FsError> + Send + 'static,
) -> BoxFuture<'static, Result<T, FsError>> {
    Box::pin(run_blocking(work))
}

#[cfg(unix)]
fn stage_changed(path: &Path) -> FsError {
    FsError::CannotReplace {
        path: path.display().to_string(),
        reason: "staged file changed before publication".into(),
    }
}

#[cfg(unix)]
fn check_replacement(source: &FsStat, target: &FsStat, to: &Path) -> Result<(), FsError> {
    let cannot_replace = |reason: &str| FsError::CannotReplace {
        path: to.display().to_string(),
        reason: reason.into(),
    };
    if source.entry.kind == EntryKind::Dir || target.entry.kind == EntryKind::Dir {
        return Err(cannot_replace(
            "atomic replacement requires non-directory entries",
        ));
    }
    if target.hard_links.is_some_and(|count| count > 1) {
        return Err(cannot_replace("target has multiple hard links"));
    }
    if source.entry.uid != target.entry.uid || source.entry.gid != target.entry.gid {
        return Err(cannot_replace("owner or group differs from target"));
    }
    Ok(())
}

#[cfg(unix)]
fn check_publish_target(
    desired_mode: Option<u32>,
    target: &FsStat,
    expected: PublishTarget,
    path: &Path,
) -> Result<(), FsError> {
    let cannot_replace = |reason: &str| FsError::CannotReplace {
        path: path.display().to_string(),
        reason: reason.into(),
    };
    if target.entry.kind != expected.kind {
        return Err(cannot_replace("target type changed before replacement"));
    }
    if expected.kind == EntryKind::File {
        let target_mode = target.entry.mode.map(|mode| mode & 0o777);
        let desired_mode = desired_mode.map(|mode| mode & 0o777);
        if target_mode.is_none() || target_mode != expected.mode || target_mode != desired_mode {
            return Err(cannot_replace(
                "target permissions changed before replacement",
            ));
        }
    }
    Ok(())
}

fn utf8_name<'a>(name: &'a OsStr, path: &Path) -> Result<&'a str, FsError> {
    name.to_str()
        .ok_or_else(|| FsError::Io(format!("{}: filename is not valid UTF-8", path.display())))
}

fn meta_to_stat(path: &Path, meta: &Metadata) -> Result<FsStat, FsError> {
    let name = utf8_name(path.file_name().unwrap_or(path.as_os_str()), path)?;
    Ok(FsStat {
        entry: meta_to_entry(name.to_owned(), meta),
        known_size: Some(meta.len()),
        hard_links: hard_links_of(meta),
    })
}

fn meta_to_entry(name: String, meta: &Metadata) -> RemoteEntry {
    let kind = if is_link(meta) {
        EntryKind::Link
    } else if meta.is_dir() {
        EntryKind::Dir
    } else if meta.is_file() {
        EntryKind::File
    } else {
        EntryKind::Other
    };
    let modified = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs());
    RemoteEntry {
        name,
        kind,
        size: meta.len(),
        modified,
        mode: mode_of(meta),
        uid: uid_of(meta),
        gid: gid_of(meta),
        owner: None,
        group: None,
    }
}

#[cfg(unix)]
fn is_link(meta: &Metadata) -> bool {
    meta.file_type().is_symlink()
}

#[cfg(windows)]
fn is_link(meta: &Metadata) -> bool {
    platform::is_reparse(meta)
}

#[cfg(unix)]
#[expect(clippy::unnecessary_wraps, reason = "Windows returns None")]
fn mode_of(meta: &Metadata) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt as _;
    Some(meta.permissions().mode() & 0o7777)
}

#[cfg(not(unix))]
fn mode_of(_meta: &Metadata) -> Option<u32> {
    None
}

#[cfg(unix)]
#[expect(clippy::unnecessary_wraps, reason = "Windows returns None")]
fn uid_of(meta: &Metadata) -> Option<u32> {
    use std::os::unix::fs::MetadataExt as _;
    Some(meta.uid())
}

#[cfg(not(unix))]
fn uid_of(_meta: &Metadata) -> Option<u32> {
    None
}

#[cfg(unix)]
#[expect(clippy::unnecessary_wraps, reason = "Windows returns None")]
fn gid_of(meta: &Metadata) -> Option<u32> {
    use std::os::unix::fs::MetadataExt as _;
    Some(meta.gid())
}

#[cfg(not(unix))]
fn gid_of(_meta: &Metadata) -> Option<u32> {
    None
}

#[cfg(unix)]
#[expect(clippy::unnecessary_wraps, reason = "Windows returns None")]
fn hard_links_of(meta: &Metadata) -> Option<u64> {
    use std::os::unix::fs::MetadataExt as _;
    Some(meta.nlink())
}

#[cfg(not(unix))]
fn hard_links_of(_meta: &Metadata) -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    use tauminus_app::ports::ProjectFs as _;
    use tauminus_app::project_files::contract::run_project_fs_contract;
    use tauminus_domain::HostPath;

    use super::LocalProjectFs;

    pub(super) fn temp_dir(label: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "tauminus-local-fs-{label}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn rename_without_replacement_is_atomic_for_files_and_directories() {
        use tauminus_app::ports::FsError;

        let root = temp_dir("exclusive-rename");
        let fs = Arc::new(LocalProjectFs::new())
            .bind_root(root.to_str().unwrap())
            .await
            .unwrap();
        let source_file = root.join("source.txt");
        let dest_file = root.join("dest.txt");
        std::fs::write(&source_file, b"source").unwrap();
        std::fs::write(&dest_file, b"destination").unwrap();
        assert!(matches!(
            fs.rename_no_replace(source_file.to_str().unwrap(), dest_file.to_str().unwrap())
                .await,
            Err(FsError::AlreadyExists(_))
        ));
        assert_eq!(std::fs::read(&dest_file).unwrap(), b"destination");
        std::fs::remove_file(&dest_file).unwrap();
        fs.rename_no_replace(source_file.to_str().unwrap(), dest_file.to_str().unwrap())
            .await
            .unwrap();
        assert_eq!(std::fs::read(&dest_file).unwrap(), b"source");

        let source_dir = root.join("source-dir");
        let dest_dir = root.join("dest-dir");
        std::fs::create_dir(&source_dir).unwrap();
        std::fs::create_dir(&dest_dir).unwrap();
        std::fs::write(source_dir.join("marker"), b"source").unwrap();
        assert!(matches!(
            fs.rename_no_replace(source_dir.to_str().unwrap(), dest_dir.to_str().unwrap())
                .await,
            Err(FsError::AlreadyExists(_))
        ));
        assert_eq!(std::fs::read_dir(&dest_dir).unwrap().count(), 0);
        std::fs::remove_dir(&dest_dir).unwrap();
        fs.rename_no_replace(source_dir.to_str().unwrap(), dest_dir.to_str().unwrap())
            .await
            .unwrap();
        assert_eq!(std::fs::read(dest_dir.join("marker")).unwrap(), b"source");
        drop(fs);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn listing_marks_children_without_search_access() {
        use std::os::unix::fs::PermissionsExt as _;
        #[allow(
            unsafe_code,
            reason = "nix builds without its user feature in this crate"
        )]
        // SAFETY: geteuid takes no arguments and has no memory safety preconditions.
        let uid = unsafe { nix::libc::geteuid() };
        if uid == 0 {
            return;
        }
        let root = temp_dir("no-search");
        let sub = root.join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("child"), b"contents").unwrap();
        let fs = Arc::new(LocalProjectFs::new())
            .bind_root(root.to_str().unwrap())
            .await
            .unwrap();
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o444)).unwrap();
        let result = fs.list(sub.to_str().unwrap()).await;
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::remove_dir_all(root).unwrap();
        let entries = result.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "child");
        assert_eq!(entries[0].kind, tauminus_app::ports::EntryKind::NoAccess);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn writing_a_new_local_file_respects_umask() {
        use std::os::unix::fs::PermissionsExt as _;
        use tauminus_app::project_files::contract::project_files_for_test;
        use tauminus_app::{ProjectScope, WriteOptions};
        use tauminus_domain::{HostRef, OsFamily};
        let root = temp_dir("write-umask");
        let files = project_files_for_test(Arc::new(LocalProjectFs::new()));
        let scope = ProjectScope {
            host: HostRef::Local,
            root: HostPath::parse(OsFamily::Posix, root.to_str().unwrap()).unwrap(),
        };
        files
            .write(&scope, "new", "content", WriteOptions::default())
            .await
            .unwrap();
        let mode = std::fs::metadata(root.join("new"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        std::fs::remove_dir_all(root).unwrap();
        #[cfg(target_os = "linux")]
        let expected = std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|status| {
                status.lines().find_map(|line| {
                    u32::from_str_radix(line.strip_prefix("Umask:")?.trim(), 8).ok()
                })
            })
            .map_or(0o600, |mask| 0o644 & !mask);
        #[cfg(not(target_os = "linux"))]
        let expected = 0o600;
        assert_eq!(mode, expected);
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_details_keep_a_primary_error_without_a_message() {
        use std::path::Path;
        use tauminus_app::ports::FsError;

        let error = super::attach_cleanup_error(
            FsError::EscapesRoot,
            Path::new("/project/stage"),
            "could not verify stage identity",
        );
        assert!(matches!(
            &error,
            FsError::WithContext { primary, .. } if **primary == FsError::EscapesRoot
        ));
        assert!(error.to_string().contains("/project/stage"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn swapped_stage_is_neither_published_nor_removed() {
        use tauminus_app::ports::{EntryKind, FsError, PublishTarget};
        let root = temp_dir("swapped-stage");
        let fs = Arc::new(LocalProjectFs::new())
            .bind_root(root.to_str().unwrap())
            .await
            .unwrap();
        let target = root.join("target");
        let source = root.join("source");
        let staged = root.join("staged");
        std::fs::write(&target, b"original").unwrap();
        std::fs::write(&source, b"source").unwrap();
        let target_path = target.to_str().unwrap();
        let staged_path = staged.to_str().unwrap();
        for copy in [false, true] {
            let stage = if copy {
                fs.copy_to_staged(source.to_str().unwrap(), staged_path, None)
                    .await
                    .unwrap()
            } else {
                fs.write_staged(staged_path, b"staged", None).await.unwrap()
            };
            assert_eq!(std::fs::read(&target).unwrap(), b"original");
            std::fs::rename(&staged, root.join("retired")).unwrap();
            std::fs::write(&staged, b"foreign").unwrap();
            let expected = PublishTarget {
                kind: EntryKind::File,
                mode: fs.lstat(target_path).await.unwrap().entry.mode,
            };
            let error = stage
                .publish_replace(target_path, expected)
                .await
                .unwrap_err();
            assert!(
                matches!(
                    error,
                    FsError::CannotReplace { ref reason, .. }
                        if reason.contains("staged file may remain at") && reason.contains(staged_path)
                ),
                "{error}"
            );
            assert_eq!(std::fs::read(&target).unwrap(), b"original");
            assert_eq!(std::fs::read(&staged).unwrap(), b"foreign");
            std::fs::remove_file(&staged).unwrap();
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn publish_refuses_permissions_tightened_after_staging() {
        use std::os::unix::fs::PermissionsExt as _;
        use tauminus_app::ports::FsError;

        let root = temp_dir("publish-mode-change");
        let path = root.to_str().unwrap();
        let fs = Arc::new(LocalProjectFs::new())
            .bind_root(path)
            .await
            .unwrap();
        let target = root.join("target.txt");
        let staged = root.join("staged.txt");
        let staged_path = staged.to_str().unwrap();
        let target_path = target.to_str().unwrap();
        std::fs::write(&target, b"original").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        let stage = fs
            .write_staged(staged_path, b"staged", Some(0o644))
            .await
            .unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();

        let result = stage
            .publish_replace(
                target_path,
                tauminus_app::ports::PublishTarget {
                    kind: tauminus_app::ports::EntryKind::File,
                    mode: Some(0o644),
                },
            )
            .await;
        assert!(
            matches!(result, Err(FsError::CannotReplace { .. })),
            "{result:?}"
        );
        assert!(!staged.exists());
        assert_eq!(std::fs::read(&target).unwrap(), b"original");
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn publish_keeps_the_original_and_removes_the_stage_when_its_last_word_refuses() {
        use std::os::unix::fs::PermissionsExt as _;
        use tauminus_app::ports::{Admission, FsError};

        let root = temp_dir("publish-last-word");
        let path = root.to_str().unwrap();
        let fs = Arc::new(LocalProjectFs::new())
            .bind_root(path)
            .await
            .unwrap();
        let target = root.join("target.txt");
        let staged = root.join("staged.txt");
        let (staged_path, target_path) = (staged.to_str().unwrap(), target.to_str().unwrap());
        std::fs::write(&target, b"original").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        let expected = tauminus_app::ports::PublishTarget {
            kind: tauminus_app::ports::EntryKind::File,
            mode: Some(0o644),
        };
        let refuse: Admission = Box::new(|| Err("guarded".into()));
        let stage = fs
            .write_staged(staged_path, b"staged", Some(0o644))
            .await
            .unwrap();
        let result = stage
            .publish_replace_if(target_path, expected, Some(refuse))
            .await;
        assert!(
            matches!(&result, Err(FsError::NotAdmitted(reason)) if reason == "guarded"),
            "{result:?}"
        );
        assert!(!staged.exists());
        assert_eq!(std::fs::read(&target).unwrap(), b"original");

        let admit: Admission = Box::new(|| Ok(()));
        let stage = fs
            .write_staged(staged_path, b"staged", Some(0o644))
            .await
            .unwrap();
        stage
            .publish_replace_if(target_path, expected, Some(admit))
            .await
            .unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"staged");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    mod acl_test_project {
        use std::path::Path;
        use std::sync::Arc;

        use tauminus_app::ports::{
            BoxFuture, DecodedFileText, FileCodec, FsError, HostFs, ProjectFs,
        };
        use tauminus_app::project_files::{ProjectFiles, ProjectScope};
        use tauminus_domain::project_files::FileEncoding;
        use tauminus_domain::{HostPath, HostRef, OsFamily};

        use super::LocalProjectFs;

        struct LocalFiles(Arc<LocalProjectFs>);

        impl HostFs for LocalFiles {
            fn open<'a>(
                &'a self,
                _: &'a HostRef,
            ) -> BoxFuture<'a, Result<Arc<dyn ProjectFs>, FsError>> {
                Box::pin(async { Ok(Arc::clone(&self.0) as Arc<dyn ProjectFs>) })
            }
        }

        struct Utf8;

        impl FileCodec for Utf8 {
            fn decode(
                &self,
                bytes: &[u8],
                _: Option<FileEncoding>,
            ) -> Result<DecodedFileText, String> {
                Ok(DecodedFileText {
                    text: std::str::from_utf8(bytes)
                        .map_err(|error| error.to_string())?
                        .into(),
                    encoding: FileEncoding::Utf8,
                    bom: false,
                })
            }

            fn encode(&self, text: &str, _: FileEncoding, _: bool) -> Result<Vec<u8>, String> {
                Ok(text.as_bytes().to_vec())
            }
        }

        pub(super) fn project(
            root: &Path,
            after_copy: Option<fn(&Path)>,
        ) -> (ProjectFiles, ProjectScope) {
            let fs = Arc::new(LocalProjectFs {
                after_copy,
                ..LocalProjectFs::new()
            });
            (
                ProjectFiles::new(Arc::new(LocalFiles(fs)), Arc::new(Utf8)),
                ProjectScope {
                    host: HostRef::Local,
                    root: HostPath::parse(OsFamily::Posix, root.to_str().unwrap()).unwrap(),
                },
            )
        }
    }

    #[cfg(target_os = "linux")]
    mod linux_acl_tests {
        use std::fs::{self, File, Permissions};
        use std::io::Write as _;
        use std::os::unix::fs::PermissionsExt as _;
        use std::path::{Path, PathBuf};
        use std::sync::Arc;

        use nix::errno::Errno;
        use tauminus_app::ports::{EntryKind, FsError, PublishTarget};
        use tauminus_app::project_files::{ProjectFiles, ProjectScope, WriteOptions};
        use xattr::FileExt as _;

        use crate::local_fs::acl_test_hooks::{HOOKS, Hooks};
        use crate::local_fs::{
            LocalStage, RenameMode, Root, make_stage_private, meta_to_stat, platform,
        };

        use super::{acl_test_project, temp_dir};

        const ACCESS: &str = "system.posix_acl_access";
        const DEFAULT: &str = "system.posix_acl_default";

        fn named_read_acl(uid: u32, group_permissions: u16) -> Vec<u8> {
            let entries = [
                (0x01_u16, 6_u16, u32::MAX),         // ACL_USER_OBJ
                (0x02, 4, uid),                      // ACL_USER
                (0x04, group_permissions, u32::MAX), // ACL_GROUP_OBJ
                (0x10, 4, u32::MAX),                 // ACL_MASK
                (0x20, 0, u32::MAX),                 // ACL_OTHER
            ];
            let mut bytes = 2_u32.to_le_bytes().to_vec();
            for (tag, perm, id) in entries {
                bytes.extend(tag.to_le_bytes());
                bytes.extend(perm.to_le_bytes());
                bytes.extend(id.to_le_bytes());
            }
            bytes
        }

        struct AclDirectory(PathBuf);

        impl AclDirectory {
            #[expect(
                clippy::print_stderr,
                reason = "the uncaptured test run distinguishes unsupported filesystems from exercised ACLs"
            )]
            fn new() -> Option<Self> {
                let dir = Self(temp_dir("linux-posix-acl"));
                let file = File::open(&dir.0).unwrap();
                match file.set_xattr(DEFAULT, &named_read_acl(65_534, 4)) {
                    Ok(()) => Some(dir),
                    Err(error)
                        if matches!(
                            error.raw_os_error().map(Errno::from_raw),
                            Some(Errno::EOPNOTSUPP | Errno::ENOSYS)
                        ) =>
                    {
                        eprintln!("skipping Linux POSIX ACL test: {error}");
                        None
                    }
                    Err(error) => panic!("failed to create a Linux default ACL: {error}"),
                }
            }

            fn project(&self, after_copy: Option<fn(&Path)>) -> (ProjectFiles, ProjectScope) {
                acl_test_project::project(&self.0, after_copy)
            }
        }

        impl Drop for AclDirectory {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        fn assert_private_stage(source: &Path) {
            let stage = fs::read_dir(source.parent().unwrap())
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .find(|path| {
                    path.file_name()
                        .unwrap()
                        .to_str()
                        .unwrap()
                        .contains(".tauminus-save-")
                })
                .expect("copy must have an unpublished stage");
            let file = File::open(stage).unwrap();
            assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
            assert_eq!(file.get_xattr(ACCESS).unwrap(), None);
        }

        #[tokio::test]
        async fn save_and_copy_do_not_grant_an_inherited_named_user_access() {
            let Some(dir) = AclDirectory::new() else {
                return;
            };
            let target = dir.0.join("target.txt");
            fs::write(&target, b"original").unwrap();
            fs::set_permissions(&target, Permissions::from_mode(0o640)).unwrap();
            File::open(&target).unwrap().remove_xattr(ACCESS).unwrap();
            fs::write(dir.0.join("source.txt"), b"copied").unwrap();
            let (project, scope) = dir.project(Some(assert_private_stage));
            project
                .write(&scope, "target.txt", "written", WriteOptions::default())
                .await
                .unwrap();
            let written_acl = File::open(&target).unwrap().get_xattr(ACCESS).unwrap();
            assert_eq!(
                fs::metadata(&target).unwrap().permissions().mode() & 0o777,
                0o640
            );
            project
                .copy(&scope, "source.txt", "target.txt", true)
                .await
                .unwrap();
            assert_eq!(fs::read(&target).unwrap(), b"copied");
            assert_eq!(
                fs::metadata(&target).unwrap().permissions().mode() & 0o777,
                0o640
            );
            assert_eq!(written_acl, None);
            assert_eq!(
                File::open(&target).unwrap().get_xattr(ACCESS).unwrap(),
                None
            );
        }

        fn assert_no_group_access_window(
            states: &[crate::local_fs::acl_test_hooks::State],
            acl: &[u8],
        ) {
            assert_ne!(states, []);
            for (mode, current_acl) in states {
                if mode & 0o070 != 0 {
                    assert_eq!(
                        current_acl.as_deref(),
                        Some(acl),
                        "unsafe stage state at mode {mode:o}"
                    );
                }
            }
        }

        #[test]
        fn stage_acl_transitions_keep_the_owning_group_excluded_during_publish() {
            exercise_acl_transition(false);
        }

        #[test]
        fn stage_acl_transitions_keep_the_owning_group_excluded_during_rollback() {
            exercise_acl_transition(true);
        }

        const REPLACE_0640: RenameMode = RenameMode::PublishReplace(PublishTarget {
            kind: EntryKind::File,
            mode: Some(0o640),
        });

        fn stage_replacement(dir: &AclDirectory, acl: &[u8]) -> (PathBuf, LocalStage) {
            let target = dir.0.join("target.txt");
            let staged = dir.0.join("staged.txt");
            fs::write(&target, b"original").unwrap();
            File::open(&target).unwrap().set_xattr(ACCESS, acl).unwrap();
            assert_eq!(
                fs::metadata(&target).unwrap().permissions().mode() & 0o777,
                0o640
            );

            let root = Arc::new(Root::open(dir.0.clone()).unwrap());
            let mut file = root.locate(&staged).unwrap().create(true).unwrap();
            let identity = platform::stage_identity(&file, &staged).unwrap();
            make_stage_private(&file, &staged).unwrap();
            file.write_all(b"replacement").unwrap();
            let stat = meta_to_stat(&staged, &file.metadata().unwrap()).unwrap();
            let stage = LocalStage {
                root,
                path: staged,
                file,
                identity,
                desired_mode: Some(0o640),
                stat,
                finished: false,
            };
            (target, stage)
        }

        fn exercise_acl_transition(fail_rename: bool) {
            let Some(dir) = AclDirectory::new() else {
                return;
            };
            // GROUP_OBJ is zero; the group mode bits are the named-user mask.
            let acl = named_read_acl(65_533, 0);
            let (target, stage) = stage_replacement(&dir, &acl);
            let target_at_rename = target.clone();
            HOOKS.replace(Some(Hooks {
                before_rename: fail_rename.then(|| {
                    Box::new(move || {
                        fs::rename(
                            &target_at_rename,
                            target_at_rename.with_file_name("original.txt"),
                        )
                        .unwrap();
                        fs::create_dir(target_at_rename).unwrap();
                    }) as Box<dyn FnOnce()>
                }),
                ..Hooks::default()
            }));
            let outcome = stage.publish_to(&target, REPLACE_0640);
            let states = HOOKS.take().unwrap().states;
            if fail_rename {
                assert!(outcome.is_err());
                let rollback_start = states
                    .iter()
                    .rposition(|(mode, current)| *mode == 0o640 && current.as_ref() == Some(&acl))
                    .expect("stage should have the destination ACL before rollback");
                assert_no_group_access_window(&states[rollback_start..], &acl);
                assert_eq!(states.last(), Some(&(0o600, None)));
                assert_eq!(fs::read(dir.0.join("original.txt")).unwrap(), b"original");
                stage.cleanup().unwrap();
                assert!(!stage.path.exists());
            } else {
                outcome.unwrap();
                assert_no_group_access_window(&states, &acl);
                assert_eq!(states.last(), Some(&(0o640, Some(acl.clone()))));
                assert_eq!(
                    File::open(&target).unwrap().get_xattr(ACCESS).unwrap(),
                    Some(acl)
                );
                assert_eq!(fs::read(&target).unwrap(), b"replacement");
            }
        }

        #[test]
        fn target_acl_change_during_stage_acl_application_rolls_back_publish() {
            let Some(dir) = AclDirectory::new() else {
                return;
            };
            let original_acl = named_read_acl(65_533, 0);
            let changed_acl = named_read_acl(65_532, 0);
            let (target, stage) = stage_replacement(&dir, &original_acl);
            let target_for_hook = target.clone();
            let acl_for_hook = changed_acl.clone();
            HOOKS.replace(Some(Hooks {
                after_apply_acl: Some(Box::new(move || {
                    File::open(target_for_hook)
                        .unwrap()
                        .set_xattr(ACCESS, &acl_for_hook)
                        .unwrap();
                })),
                ..Hooks::default()
            }));

            let result = stage.publish_to(&target, REPLACE_0640);
            let states = HOOKS.take().unwrap().states;
            assert!(
                matches!(
                    &result,
                    Err(FsError::CannotReplace { reason, .. })
                        if reason == "cannot verify target access control list"
                ),
                "{result:?}"
            );
            assert!(states.contains(&(0o640, Some(original_acl))));
            assert_eq!(
                stage.file.metadata().unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(stage.file.get_xattr(ACCESS).unwrap(), None);
            assert_eq!(fs::read(&target).unwrap(), b"original");
            assert_eq!(
                File::open(&target).unwrap().get_xattr(ACCESS).unwrap(),
                Some(changed_acl)
            );
            stage.cleanup().unwrap();
            assert!(!stage.path.exists());
        }

        #[tokio::test]
        async fn save_preserves_the_destinations_distinct_named_user_acl() {
            let Some(dir) = AclDirectory::new() else {
                return;
            };
            let target = dir.0.join("target.txt");
            fs::write(&target, b"original").unwrap();
            let acl = named_read_acl(65_533, 4);
            File::open(&target)
                .unwrap()
                .set_xattr(ACCESS, &acl)
                .unwrap();
            let (project, scope) = dir.project(None);
            project
                .write(&scope, "target.txt", "replacement", WriteOptions::default())
                .await
                .unwrap();
            assert_eq!(
                File::open(&target).unwrap().get_xattr(ACCESS).unwrap(),
                Some(acl)
            );
            assert_eq!(fs::read(&target).unwrap(), b"replacement");
        }
    }

    #[cfg(target_os = "macos")]
    mod macos_acl_tests {
        use std::fs::{self, Permissions};
        use std::io::{self, Write as _};
        use std::os::unix::fs::PermissionsExt as _;
        use std::path::{Path, PathBuf};
        use std::process::{Command, Output};
        use std::sync::Arc;

        use nix::errno::Errno;
        use tauminus_app::ports::{EntryKind, FsError, PublishTarget};
        use tauminus_app::project_files::{ProjectFilesError, WriteOptions};

        use crate::local_fs::macos_acl_test_hooks::{HOOKS, Hooks};
        use crate::local_fs::{
            LocalStage, RenameMode, Root, make_stage_private, meta_to_stat, platform,
            write_staged_file,
        };

        use super::{acl_test_project, temp_dir};

        const INHERITABLE_READ: &str = "everyone allow read,file_inherit,directory_inherit";
        const DENY_DELETE: &str = "everyone deny delete";

        #[expect(
            clippy::disallowed_methods,
            reason = "fixture setup and Drop both need synchronous chmod"
        )]
        fn chmod(args: &[&str], path: &Path) -> io::Result<Output> {
            Command::new("/bin/chmod")
                .env("LC_ALL", "C")
                .args(args)
                .arg(path)
                .output()
        }

        fn assert_chmod(args: &[&str], path: &Path) {
            let output = chmod(args, path).unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }

        struct AclDirectory(PathBuf);

        impl AclDirectory {
            #[expect(
                clippy::print_stderr,
                reason = "the uncaptured test run distinguishes unsupported filesystems from exercised ACLs"
            )]
            fn new(entry: &str) -> Option<Self> {
                let dir = Self(temp_dir("macos-acl"));
                let output = chmod(&["+a", entry], &dir.0).unwrap();
                let stderr = String::from_utf8_lossy(&output.stderr);
                if !output.status.success()
                    && [Errno::ENOTSUP, Errno::EOPNOTSUPP, Errno::ENOSYS]
                        .iter()
                        .any(|errno| stderr.trim_end().ends_with(errno.desc()))
                {
                    eprintln!("skipping macOS ACL test: {}", stderr.trim_end());
                    return None;
                }
                assert!(output.status.success(), "{stderr}");
                Some(dir)
            }

            fn make_files(&self) -> PathBuf {
                let target = self.0.join("target.txt");
                fs::write(&target, b"original").unwrap();
                fs::set_permissions(&target, Permissions::from_mode(0o600)).unwrap();
                fs::write(self.0.join("source.txt"), b"copied").unwrap();
                target
            }

            fn assert_no_stage(&self) {
                assert!(fs::read_dir(&self.0).unwrap().all(|entry| {
                    !entry
                        .unwrap()
                        .file_name()
                        .to_string_lossy()
                        .contains(".tauminus-save-")
                }));
            }
        }

        impl Drop for AclDirectory {
            fn drop(&mut self) {
                // A fixture may have a deny-delete ACL on the target or directory.
                let _ = chmod(&["-N"], &self.0.join("target.txt"));
                let _ = chmod(&["-N"], &self.0);
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        #[tokio::test]
        async fn save_and_copy_refuse_staging_in_a_directory_with_an_inheritable_read_acl() {
            const PARENT_ACL: &str = "parent directory has an inheritable access control list that can expose staged files";
            let Some(dir) = AclDirectory::new(INHERITABLE_READ) else {
                return;
            };
            let target = dir.make_files();
            assert_chmod(&["-N"], &target);
            let (project, scope) = acl_test_project::project(&dir.0, None);
            let result = project
                .write(&scope, "target.txt", "secret", WriteOptions::default())
                .await;
            assert!(
                matches!(
                    &result,
                    Err(ProjectFilesError::Fs(FsError::CannotReplace { reason, .. }))
                        if reason == PARENT_ACL
                ),
                "{result:?}"
            );
            assert_eq!(fs::read(&target).unwrap(), b"original");
            dir.assert_no_stage();

            let result = project.copy(&scope, "source.txt", "target.txt", true).await;
            assert!(
                matches!(
                    &result,
                    Err(ProjectFilesError::Fs(FsError::CannotReplace { reason, .. }))
                        if reason == PARENT_ACL
                ),
                "{result:?}"
            );
            assert_eq!(fs::read(&target).unwrap(), b"original");
            dir.assert_no_stage();
        }

        #[tokio::test]
        async fn save_allows_non_inheritable_directory_acl_and_refuses_target_extended_acl() {
            let Some(dir) = AclDirectory::new(DENY_DELETE) else {
                return;
            };
            let target = dir.make_files();
            let (project, scope) = acl_test_project::project(&dir.0, None);
            project
                .write(&scope, "target.txt", "written", WriteOptions::default())
                .await
                .unwrap();
            assert_eq!(fs::read(&target).unwrap(), b"written");
            project
                .copy(&scope, "source.txt", "target.txt", true)
                .await
                .unwrap();
            assert_eq!(fs::read(&target).unwrap(), b"copied");
            dir.assert_no_stage();

            assert_chmod(&["+a", DENY_DELETE], &target);
            let result = project
                .write(&scope, "target.txt", "secret", WriteOptions::default())
                .await;
            assert!(
                matches!(
                    &result,
                    Err(ProjectFilesError::Fs(FsError::CannotReplace { reason, .. }))
                        if reason == "cannot preserve target access control list"
                ),
                "{result:?}"
            );
            assert_eq!(fs::read(&target).unwrap(), b"copied");
            dir.assert_no_stage();
        }

        #[test]
        fn acl_inherited_after_parent_check_discards_empty_stage_before_writing() {
            let Some(dir) = AclDirectory::new(DENY_DELETE) else {
                return;
            };
            let root = Arc::new(Root::open(dir.0.clone()).unwrap());
            let staged = root
                .locate(&dir.0.join(".target.txt.tauminus-save-race"))
                .unwrap();
            let parent = dir.0.clone();
            HOOKS.replace(Some(Hooks {
                before_create: Some(Box::new(move || {
                    assert_chmod(&["+a", INHERITABLE_READ], &parent);
                })),
                ..Hooks::default()
            }));

            let mut writer_calls = 0;
            let result = write_staged_file(&root, &staged, Some(0o644), |file| {
                writer_calls += 1;
                file.write_all(b"secret").unwrap();
                Ok(())
            });
            let states = HOOKS.take().unwrap().states;
            let Err(error) = result else {
                panic!("stage inherited an ACL and should have been rejected");
            };
            assert!(
                matches!(
                    &error,
                    FsError::CannotReplace { reason, .. }
                        if reason == "staged file has an extended access control list"
                ),
                "{error:?}"
            );
            assert_eq!(writer_calls, 0);
            assert_eq!(states, [(0o600, 0)]);
            dir.assert_no_stage();
        }

        fn stage_replacement(dir: &AclDirectory) -> (PathBuf, LocalStage) {
            let target = dir.make_files();
            fs::set_permissions(&target, Permissions::from_mode(0o644)).unwrap();
            let root = Arc::new(Root::open(dir.0.clone()).unwrap());
            let staged = root
                .locate(&dir.0.join(".target.txt.tauminus-save-replace"))
                .unwrap();
            let path = staged.path().to_owned();
            let mut file = staged.create(true).unwrap();
            let identity = platform::stage_identity(&file, &path).unwrap();
            make_stage_private(&file, &path).unwrap();
            file.write_all(b"replacement").unwrap();
            let stat = meta_to_stat(&path, &file.metadata().unwrap()).unwrap();
            (
                target,
                LocalStage {
                    root,
                    path,
                    file,
                    identity,
                    desired_mode: Some(0o644),
                    stat,
                    finished: false,
                },
            )
        }

        const REPLACE_0644: RenameMode = RenameMode::PublishReplace(PublishTarget {
            kind: EntryKind::File,
            mode: Some(0o644),
        });

        #[test]
        fn late_target_acl_rejects_publish_without_widening_stage_mode() {
            let Some(dir) = AclDirectory::new(DENY_DELETE) else {
                return;
            };
            let (target, stage) = stage_replacement(&dir);
            let target_for_hook = target.clone();
            HOOKS.replace(Some(Hooks {
                // Mutate after capture so the recheck, rather than capture, rejects it.
                before_target_verify: Some(Box::new(move || {
                    assert_chmod(&["+a", DENY_DELETE], &target_for_hook);
                })),
                ..Hooks::default()
            }));

            let result = stage.publish_to(&target, REPLACE_0644);
            let states = HOOKS.take().unwrap().states;
            assert!(
                matches!(
                    &result,
                    Err(FsError::CannotReplace { reason, .. })
                        if reason == "cannot verify target access control list"
                ),
                "{result:?}"
            );
            assert!(states.iter().all(|&(mode, _)| mode == 0o600), "{states:?}");
            assert_eq!(
                stage.file.metadata().unwrap().permissions().mode() & 0o777,
                0o600
            );
            stage.cleanup().unwrap();
            dir.assert_no_stage();
            assert_eq!(fs::read(&target).unwrap(), b"original");
        }

        #[test]
        fn rename_failure_rolls_stage_mode_back_to_private() {
            let dir = AclDirectory(temp_dir("macos-acl-rollback"));
            let (target, stage) = stage_replacement(&dir);
            let target_for_hook = target.clone();
            HOOKS.replace(Some(Hooks {
                before_rename: Some(Box::new(move || {
                    fs::rename(
                        &target_for_hook,
                        target_for_hook.with_file_name("original.txt"),
                    )
                    .unwrap();
                    fs::create_dir(target_for_hook).unwrap();
                })),
                ..Hooks::default()
            }));

            let result = stage.publish_to(&target, REPLACE_0644);
            let states = HOOKS.take().unwrap().states;
            assert!(result.is_err(), "{result:?}");
            assert_eq!(
                states.iter().map(|&(mode, _)| mode).collect::<Vec<_>>(),
                [0o644, 0o600]
            );
            assert_eq!(
                stage.file.metadata().unwrap().permissions().mode() & 0o777,
                0o600
            );
            stage.cleanup().unwrap();
            dir.assert_no_stage();
            assert!(target.is_dir());
            assert_eq!(fs::read(dir.0.join("original.txt")).unwrap(), b"original");
        }

        #[tokio::test]
        async fn copy_replaces_write_only_target_and_preserves_mode() {
            copy_preserves_target_mode(0o200).await;
        }

        #[tokio::test]
        #[allow(
            unsafe_code,
            reason = "geteuid is used only to skip this permissions test as root"
        )]
        async fn copy_replaces_acl_free_mode_zero_target() {
            // SAFETY: geteuid takes no arguments and returns the current effective UID.
            if unsafe { nix::libc::geteuid() } == 0 {
                return;
            }
            copy_preserves_target_mode(0o000).await;
        }

        async fn copy_preserves_target_mode(mode: u32) {
            let dir = AclDirectory(temp_dir("macos-acl-copy-mode"));
            let target = dir.make_files();
            fs::set_permissions(&target, Permissions::from_mode(mode)).unwrap();
            let (project, scope) = acl_test_project::project(&dir.0, None);

            project
                .copy(&scope, "source.txt", "target.txt", true)
                .await
                .unwrap();

            assert_eq!(
                fs::metadata(&target).unwrap().permissions().mode() & 0o777,
                mode
            );
            fs::set_permissions(&target, Permissions::from_mode(0o600)).unwrap();
            assert_eq!(fs::read(&target).unwrap(), b"copied");
            dir.assert_no_stage();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn copy_refuses_permissions_tightened_during_staging() {
        use std::fs::File;
        use std::os::unix::fs::PermissionsExt as _;

        use tauminus_app::ports::{EntryKind, FsError, PublishTarget};

        let root = temp_dir("copy-mode-change");
        let source = root.join("source.txt");
        let target = root.join("target.txt");
        let staged = root.join("staged.txt");
        std::fs::write(&source, b"source").unwrap();
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(&target, b"original").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();

        let fs = Arc::new(LocalProjectFs {
            after_copy: Some(|source| {
                assert_eq!(
                    std::fs::metadata(source.with_file_name("staged.txt"))
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o777,
                    0o600
                );
                std::fs::set_permissions(
                    source.with_file_name("target.txt"),
                    std::fs::Permissions::from_mode(0o600),
                )
                .unwrap();
            }),
            ..LocalProjectFs::new()
        })
        .bind_root(root.to_str().unwrap())
        .await
        .unwrap();
        let stage = fs
            .copy_to_staged(
                source.to_str().unwrap(),
                staged.to_str().unwrap(),
                Some(0o644),
            )
            .await
            .unwrap();
        let staged_file = File::open(&staged).unwrap();
        let staged_mode = || staged_file.metadata().unwrap().permissions().mode() & 0o777;
        let mode_before_publish = staged_mode();
        let result = stage
            .publish_replace(
                target.to_str().unwrap(),
                PublishTarget {
                    kind: EntryKind::File,
                    mode: Some(0o644),
                },
            )
            .await;
        assert!(
            matches!(result, Err(FsError::CannotReplace { .. })),
            "{result:?}"
        );
        assert!(!staged.exists());
        assert_eq!(mode_before_publish, 0o600);
        assert_eq!(staged_mode(), 0o600);
        assert_eq!(std::fs::read(&target).unwrap(), b"original");
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 2);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn listing_never_returns_a_lossy_filename() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt as _;

        use tauminus_app::project_files::contract::project_files_for_test;
        use tauminus_app::project_files::{ProjectScope, WriteOptions};
        use tauminus_domain::HostRef;

        let root = temp_dir("non-utf8-listing");
        let invalid = root.join(OsStr::from_bytes(b"note-\xff.txt"));
        let valid_name = "note-\u{FFFD}.txt";
        let valid = root.join(valid_name);
        std::fs::write(&invalid, b"non-UTF-8 name").unwrap();
        std::fs::write(&valid, b"UTF-8 name").unwrap();

        let fs = Arc::new(LocalProjectFs::new());
        let path = root.to_str().unwrap();
        let scope = ProjectScope {
            host: HostRef::Local,
            root: HostPath::parse(fs.family(), path).unwrap(),
        };
        let bound = Arc::clone(&fs).bind_root(path).await.unwrap();
        let entries = bound.list(path).await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, valid_name);

        let project = project_files_for_test(fs);
        let listing = project.list(&scope, path).await.unwrap();
        assert_eq!(listing.entries.len(), 1);
        let raw_name = &listing.entries[0].raw_name;
        assert_eq!(raw_name, valid_name);
        project
            .write(&scope, raw_name, "edited", WriteOptions::default())
            .await
            .unwrap();
        assert_eq!(std::fs::read(&valid).unwrap(), b"edited");
        assert_eq!(std::fs::read(&invalid).unwrap(), b"non-UTF-8 name");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn copy_over_symlink_publishes_with_source_mode() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        use tauminus_app::project_files::ProjectScope;
        use tauminus_app::project_files::contract::project_files_for_test;
        use tauminus_domain::HostRef;

        let root = temp_dir("copy-over-symlink");
        let source = root.join("source.txt");
        let target = root.join("target.txt");
        let referent = root.join("referent.txt");
        std::fs::write(&source, b"source contents").unwrap();
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(&referent, b"referent contents").unwrap();
        symlink("referent.txt", &target).unwrap();

        let fs = Arc::new(LocalProjectFs::new());
        let scope = ProjectScope {
            host: HostRef::Local,
            root: HostPath::parse(fs.family(), root.to_str().unwrap()).unwrap(),
        };
        let project = project_files_for_test(fs);
        project
            .copy(&scope, "source.txt", "target.txt", true)
            .await
            .unwrap();

        let published = std::fs::symlink_metadata(&target).unwrap();
        assert!(published.is_file());
        assert_eq!(published.permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read(&target).unwrap(), b"source contents");
        assert_eq!(std::fs::read(&referent).unwrap(), b"referent contents");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn bound_root_preserves_the_selected_directory_identity() {
        let fixture = temp_dir("root-identity");
        let root = fixture.join("project");
        let moved = fixture.join("original");
        std::fs::create_dir(&root).unwrap();
        let fs = Arc::new(LocalProjectFs::new())
            .bind_root(root.to_str().unwrap())
            .await
            .unwrap();

        #[cfg(unix)]
        {
            std::fs::rename(&root, &moved).unwrap();
            std::fs::create_dir(&root).unwrap();
        }
        #[cfg(windows)]
        assert!(std::fs::rename(&root, &moved).is_err());

        fs.create_empty_file(root.join("created.txt").to_str().unwrap())
            .await
            .unwrap();
        #[cfg(unix)]
        {
            assert!(moved.join("created.txt").is_file());
            assert!(!root.join("created.txt").exists());
        }
        #[cfg(windows)]
        assert!(root.join("created.txt").is_file());

        drop(fs);
        std::fs::remove_dir_all(&fixture).unwrap();
    }

    #[tokio::test]
    async fn passes_shared_project_fs_contract() {
        let root_dir = temp_dir("contract");
        let outside_dir = temp_dir("outside");
        let outside_file = outside_dir.join("secret.txt");
        std::fs::write(&outside_file, "secret").unwrap();

        // Try creating an escaping symlink; on Windows without Developer Mode
        // symlink creation returns ERROR_PRIVILEGE_NOT_HELD, so only test when allowed.
        let link_path = root_dir.join("escape-link");
        let link_created = {
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&outside_file, &link_path).is_ok()
            }
            #[cfg(windows)]
            {
                std::os::windows::fs::symlink_file(&outside_file, &link_path).is_ok()
            }
        };

        let fs = Arc::new(LocalProjectFs::new());
        let root_str = root_dir.to_string_lossy().into_owned();
        let root_host = HostPath::parse(fs.family(), &root_str).unwrap();

        run_project_fs_contract(fs, root_host, link_created.then_some("escape-link")).await;

        let _ = std::fs::remove_dir_all(&root_dir);
        let _ = std::fs::remove_dir_all(&outside_dir);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn passes_shared_project_fs_contract_through_a_windows_junction() {
        let fixture = temp_dir("junction-contract");
        let real_root = fixture.join("real");
        let junction = fixture.join("link");
        std::fs::create_dir(&real_root).unwrap();

        let status = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                junction.to_str().unwrap(),
                real_root.to_str().unwrap(),
            ])
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J failed: {status}");

        let fs = Arc::new(LocalProjectFs::new());
        let root_str = junction.to_string_lossy().into_owned();
        let root_host = HostPath::parse(fs.family(), &root_str).unwrap();

        run_project_fs_contract(fs, root_host, None).await;

        let _ = std::fs::remove_dir(&junction);
        let _ = std::fs::remove_dir_all(&fixture);
    }
}

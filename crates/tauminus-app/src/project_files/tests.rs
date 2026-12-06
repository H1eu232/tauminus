// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tauminus_domain::project_files::{
    FileEncoding, LineEnding, MAX_EDIT_BYTES, MAX_READ_ONLY_BYTES,
};
use tauminus_domain::{HostPath, HostRef, OsFamily};

use crate::ports::{
    Admission, BoxFuture, DecodedFileText, EntryKind, FileCodec, FsError, FsStat, HostFs,
    ProjectFs, ProjectReadHandle, ProjectStage, PublishTarget, RemoteEntry,
};
use crate::project_files::{
    Baseline, CreateKind, Expected, FsEntry, MetadataReason, ProjectFiles, ProjectFilesError,
    ProjectScope, ReadOutcome, SaveGate, WriteOptions, sha256_hex,
};

use super::BINARY_WINDOW;

struct TestCodec;

impl FileCodec for TestCodec {
    fn decode(
        &self,
        bytes: &[u8],
        _forced: Option<FileEncoding>,
    ) -> Result<DecodedFileText, String> {
        let text = std::str::from_utf8(bytes).map_err(|e| e.to_string())?;
        Ok(DecodedFileText {
            text: text.to_owned(),
            encoding: FileEncoding::Utf8,
            bom: false,
        })
    }

    fn encode(&self, text: &str, encoding: FileEncoding, _bom: bool) -> Result<Vec<u8>, String> {
        if encoding == FileEncoding::Windows1252 {
            return text
                .chars()
                .map(|c| u8::try_from(u32::from(c)).map_err(|e| e.to_string()))
                .collect();
        }
        Ok(text.as_bytes().to_vec())
    }
}

#[derive(Clone, Copy, Default)]
enum ModeOnRead {
    #[default]
    Unchanged,
    Set(Option<u32>),
}

#[derive(Default)]
struct FakeFsState {
    handle_mtime: Option<u64>,
    opened_name: Option<String>,
    max_read_len: Option<usize>,
    read_requests: Arc<Mutex<Vec<(u64, u64)>>>,
    close_error: Option<&'static str>,
    entries: HashMap<String, (EntryKind, Vec<u8>, Option<u32>)>,
    /// Optional simulated reported size (for the 100 MiB boundary test
    /// without allocating 100 MiB in RAM).
    reported_size: HashMap<String, u64>,
    modified_on_range_read: Option<u64>,
    size_on_read: Option<u64>,
    mode_on_read: ModeOnRead,
    /// Symlink map: `link_path` -> `canonical_target`.
    symlinks: HashMap<String, String>,
    /// Entries returned by `list(dir)` verbatim (for `NoAccess` / hostile names).
    list_override: HashMap<String, Vec<RemoteEntry>>,
    /// If true, `rename_replace` returns `CannotReplace`.
    forbid_replace: bool,
    /// If true, `rename_replace` fails with a generic I/O error.
    fail_rename: bool,
    /// If true, the next non-staged `rename_no_replace` returns `CrossDevice`.
    cross_device_rename: bool,
    connection: FakeConnection,
    tighten_on_stage: Option<String>,
    contents_on_stage: Option<(String, Vec<u8>)>,
    discard_error: Option<FsError>,
    family: Option<OsFamily>,
    /// Recorded sequence of staged writes and renames.
    ops: Vec<String>,
}

impl FakeFsState {
    fn finish_staging(&mut self) {
        if let Some((path, contents)) = self.contents_on_stage.take() {
            self.entries.get_mut(&path).unwrap().1 = contents;
        }
        if let Some(path) = self.tighten_on_stage.take() {
            self.symlinks.remove(&path);
            self.entries
                .insert(path, (EntryKind::File, b"original".to_vec(), Some(0o600)));
        }
    }
}

#[derive(Default, PartialEq, Eq)]
enum FakeConnection {
    #[default]
    Connected,
    DisconnectAfterMutation,
    Disconnected,
}

impl FakeConnection {
    fn finish_mutation(&mut self) {
        if *self == Self::DisconnectAfterMutation {
            *self = Self::Disconnected;
        }
    }
}

struct FakeFs {
    state: Arc<Mutex<FakeFsState>>,
}

impl FakeFs {
    fn new() -> (Arc<Self>, Arc<Mutex<FakeFsState>>) {
        let state = Arc::new(Mutex::new(FakeFsState {
            handle_mtime: Some(1_700_000_000),
            ..FakeFsState::default()
        }));
        (
            Arc::new(Self {
                state: Arc::clone(&state),
            }),
            state,
        )
    }

    fn entry_for(path: &str, kind: EntryKind, size: u64, mode: Option<u32>) -> RemoteEntry {
        let name = path.rsplit('/').next().unwrap_or(path).to_owned();
        RemoteEntry {
            name,
            kind,
            size,
            modified: Some(1_700_000_000),
            mode,
            uid: Some(1000),
            gid: Some(1000),
            owner: Some("alice".into()),
            group: Some("dev".into()),
        }
    }

    fn replace<'a>(
        &'a self,
        from: &'a str,
        to: &'a str,
        operation: &'static str,
        expected: Option<PublishTarget>,
    ) -> BoxFuture<'a, Result<(), FsError>> {
        Box::pin(async move {
            let mut guard = self.state.lock().unwrap();
            if guard.cross_device_rename && !from.contains(".tauminus-save-") {
                return Err(FsError::CrossDevice);
            }
            if guard.forbid_replace {
                return Err(FsError::CannotReplace {
                    path: to.to_owned(),
                    reason: "server lacks posix-rename@openssh.com".into(),
                });
            }
            if guard.fail_rename {
                return Err(FsError::Io("simulated rename failure".into()));
            }
            if let Some(expected) = expected {
                let (kind, actual_mode) = if guard.symlinks.contains_key(to) {
                    (EntryKind::Link, None)
                } else {
                    let (kind, _, mode) = guard
                        .entries
                        .get(to)
                        .ok_or_else(|| FsError::NotFound(to.to_owned()))?;
                    (*kind, mode.map(|mode| mode & 0o777))
                };
                if kind != expected.kind || actual_mode != expected.mode {
                    return Err(FsError::CannotReplace {
                        path: to.to_owned(),
                        reason: "target changed before replacement".into(),
                    });
                }
            }
            let item = guard
                .entries
                .remove(from)
                .ok_or_else(|| FsError::NotFound(from.to_owned()))?;
            guard.symlinks.remove(to);
            guard.entries.insert(to.to_owned(), item);
            guard.ops.push(format!("{operation}:{from}->{to}"));
            guard.connection.finish_mutation();
            Ok(())
        })
    }
}

impl ProjectFs for FakeFs {
    fn bind_root(self: Arc<Self>, _: &str) -> BoxFuture<'_, Result<Arc<dyn ProjectFs>, FsError>> {
        Box::pin(async move { Ok(self as Arc<dyn ProjectFs>) })
    }

    fn family(&self) -> OsFamily {
        self.state.lock().unwrap().family.unwrap_or(OsFamily::Posix)
    }

    fn canonicalize<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<String, FsError>> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            let guard = state.lock().unwrap();
            if let Some(target) = guard.symlinks.get(path) {
                return Ok(target.clone());
            }
            if guard.entries.contains_key(path) || guard.list_override.contains_key(path) {
                return Ok(path.to_owned());
            }
            Err(FsError::NotFound(path.to_owned()))
        })
    }

    fn stat<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<FsStat, FsError>> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            let guard = state.lock().unwrap();
            if guard.connection == FakeConnection::Disconnected {
                return Err(FsError::Disconnected("simulated connection loss".into()));
            }
            let resolved = guard.symlinks.get(path).map_or(path, String::as_str);
            let (kind, data, mode) = guard
                .entries
                .get(resolved)
                .ok_or_else(|| FsError::NotFound(path.to_owned()))?;
            let size = guard
                .reported_size
                .get(resolved)
                .copied()
                .unwrap_or(data.len() as u64);
            Ok(FsStat {
                entry: Self::entry_for(resolved, *kind, size, *mode),
                known_size: Some(size),
                hard_links: Some(1),
            })
        })
    }

    fn lstat<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<FsStat, FsError>> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            let guard = state.lock().unwrap();
            if guard.connection == FakeConnection::Disconnected {
                return Err(FsError::Disconnected("simulated connection loss".into()));
            }
            if guard.symlinks.contains_key(path) {
                return Ok(FsStat {
                    entry: Self::entry_for(path, EntryKind::Link, 0, Some(0o777)),
                    known_size: Some(0),
                    hard_links: Some(1),
                });
            }
            let (kind, data, mode) = guard
                .entries
                .get(path)
                .ok_or_else(|| FsError::NotFound(path.to_owned()))?;
            let size = guard
                .reported_size
                .get(path)
                .copied()
                .unwrap_or(data.len() as u64);
            Ok(FsStat {
                entry: Self::entry_for(path, *kind, size, *mode),
                known_size: Some(size),
                hard_links: Some(1),
            })
        })
    }

    fn list<'a>(&'a self, dir: &'a str) -> BoxFuture<'a, Result<Vec<RemoteEntry>, FsError>> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            let guard = state.lock().unwrap();
            if let Some(entries) = guard.list_override.get(dir) {
                return Ok(entries.clone());
            }
            let prefix = if dir == "/" {
                "/".to_owned()
            } else {
                format!("{dir}/")
            };
            let mut out = Vec::new();
            for (path, (kind, data, mode)) in &guard.entries {
                if let Some(rest) = path.strip_prefix(&prefix)
                    && !rest.is_empty()
                    && !rest.contains('/')
                {
                    let size = guard
                        .reported_size
                        .get(path)
                        .copied()
                        .unwrap_or(data.len() as u64);
                    out.push(Self::entry_for(path, *kind, size, *mode));
                }
            }
            Ok(out)
        })
    }

    fn open_read<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<Box<dyn ProjectReadHandle>, FsError>> {
        Box::pin(async move {
            self.state
                .lock()
                .unwrap()
                .ops
                .push(format!("open_read:{path}"));
            let mut stat = self.stat(path).await?;
            let state = self.state.lock().unwrap();
            stat.entry.modified = state.handle_mtime;
            if let Some(name) = &state.opened_name {
                stat.entry.name.clone_from(name);
            }
            Ok(Box::new(FakeRead {
                max_read_len: state.max_read_len,
                read_requests: Arc::clone(&state.read_requests),
                close_error: state.close_error,
                stat: Mutex::new(stat),
                data: state.entries[path].1.clone(),
                modified_on_range_read: state.modified_on_range_read,
                size_on_read: state.size_on_read,
                mode_on_read: state.mode_on_read,
            }) as Box<dyn ProjectReadHandle>)
        })
    }

    fn probe_writable<'a>(&'a self, _path: &'a str) -> BoxFuture<'a, Result<(), FsError>> {
        Box::pin(async { Ok(()) })
    }

    fn write_staged<'a>(
        &'a self,
        staged_path: &'a str,
        data: &'a [u8],
        mode: Option<u32>,
    ) -> BoxFuture<'a, Result<Box<dyn ProjectStage>, FsError>> {
        let state = Arc::clone(&self.state);
        let data = data.to_vec();
        Box::pin(async move {
            let mut guard = state.lock().unwrap();
            guard.ops.push(format!("write_staged:{staged_path}"));
            let len = data.len() as u64;
            guard
                .entries
                .insert(staged_path.to_owned(), (EntryKind::File, data, mode));
            guard.finish_staging();
            Ok(Box::new(FakeStage {
                fs: FakeFs {
                    state: Arc::clone(&state),
                },
                path: staged_path.to_owned(),
                stat: FsStat {
                    entry: Self::entry_for(
                        staged_path,
                        EntryKind::File,
                        len,
                        (guard.family != Some(OsFamily::Windows)).then_some(0o600),
                    ),
                    known_size: Some(len),
                    hard_links: Some(1),
                },
                published: false,
            }) as Box<dyn ProjectStage>)
        })
    }

    fn copy_to_staged<'a>(
        &'a self,
        from: &'a str,
        staged_to: &'a str,
        mode: Option<u32>,
    ) -> BoxFuture<'a, Result<Box<dyn ProjectStage>, FsError>> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            let mut guard = state.lock().unwrap();
            let (_, data, _) = guard
                .entries
                .get(from)
                .cloned()
                .ok_or_else(|| FsError::NotFound(from.to_owned()))?;
            let len = data.len() as u64;
            guard
                .entries
                .insert(staged_to.to_owned(), (EntryKind::File, data, mode));
            guard.finish_staging();
            Ok(Box::new(FakeStage {
                fs: FakeFs {
                    state: Arc::clone(&state),
                },
                path: staged_to.to_owned(),
                stat: FsStat {
                    entry: Self::entry_for(
                        staged_to,
                        EntryKind::File,
                        len,
                        (guard.family != Some(OsFamily::Windows)).then_some(0o600),
                    ),
                    known_size: Some(len),
                    hard_links: Some(1),
                },
                published: false,
            }) as Box<dyn ProjectStage>)
        })
    }

    fn rename_no_replace<'a>(
        &'a self,
        from: &'a str,
        to: &'a str,
    ) -> BoxFuture<'a, Result<(), FsError>> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            let mut guard = state.lock().unwrap();
            if guard.cross_device_rename && !from.contains(".tauminus-save-") {
                return Err(FsError::CrossDevice);
            }
            if guard.entries.contains_key(to) {
                return Err(FsError::AlreadyExists(to.to_owned()));
            }
            let item = guard
                .entries
                .remove(from)
                .ok_or_else(|| FsError::NotFound(from.to_owned()))?;
            guard.entries.insert(to.to_owned(), item);
            guard.ops.push(format!("rename_no_replace:{from}->{to}"));
            guard.connection.finish_mutation();
            Ok(())
        })
    }

    fn rename_replace<'a>(
        &'a self,
        from: &'a str,
        to: &'a str,
    ) -> BoxFuture<'a, Result<(), FsError>> {
        self.replace(from, to, "rename_replace", None)
    }

    fn mkdir<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<(), FsError>> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            let mut guard = state.lock().unwrap();
            if guard.entries.contains_key(path) {
                return Err(FsError::AlreadyExists(path.to_owned()));
            }
            guard
                .entries
                .insert(path.to_owned(), (EntryKind::Dir, Vec::new(), Some(0o755)));
            guard.connection.finish_mutation();
            Ok(())
        })
    }

    fn create_empty_file<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<(), FsError>> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            let mut guard = state.lock().unwrap();
            if guard.entries.contains_key(path) {
                return Err(FsError::AlreadyExists(path.to_owned()));
            }
            guard
                .entries
                .insert(path.to_owned(), (EntryKind::File, Vec::new(), Some(0o644)));
            guard.connection.finish_mutation();
            Ok(())
        })
    }
}

struct FakeStage {
    fs: FakeFs,
    path: String,
    stat: FsStat,
    published: bool,
}

impl Drop for FakeStage {
    fn drop(&mut self) {
        if !self.published {
            let mut state = self.fs.state.lock().unwrap();
            state.ops.push(format!("remove_staged:{}", self.path));
            state.entries.remove(&self.path);
        }
    }
}

impl ProjectStage for FakeStage {
    fn stat(&self) -> &FsStat {
        &self.stat
    }

    fn publish_replace_if(
        mut self: Box<Self>,
        to: &str,
        expected: PublishTarget,
        admit: Option<Admission>,
    ) -> BoxFuture<'static, Result<(), FsError>> {
        let to = to.to_owned();
        Box::pin(async move {
            // The last word, as a stage asks it: nothing awaited before the
            // rename. Dropping the stage removes its file.
            if let Some(admit) = admit {
                admit().map_err(FsError::NotAdmitted)?;
            }
            self.fs
                .replace(&self.path, &to, "publish_replace", Some(expected))
                .await?;
            self.published = true;
            Ok(())
        })
    }

    fn publish_no_replace(
        mut self: Box<Self>,
        to: &str,
    ) -> BoxFuture<'static, Result<(), FsError>> {
        let to = to.to_owned();
        Box::pin(async move {
            self.fs.rename_no_replace(&self.path, &to).await?;
            self.published = true;
            Ok(())
        })
    }

    fn discard(self: Box<Self>) -> BoxFuture<'static, Result<(), FsError>> {
        Box::pin(async move {
            let error = {
                let mut state = self.fs.state.lock().unwrap();
                state.ops.push("discard_stage".into());
                state.discard_error.take()
            };
            if let Some(error) = error {
                return Err(error);
            }
            drop(self);
            Ok(())
        })
    }
}

struct FakeRead {
    max_read_len: Option<usize>,
    read_requests: Arc<Mutex<Vec<(u64, u64)>>>,
    close_error: Option<&'static str>,
    stat: Mutex<FsStat>,
    data: Vec<u8>,
    modified_on_range_read: Option<u64>,
    size_on_read: Option<u64>,
    mode_on_read: ModeOnRead,
}

impl ProjectReadHandle for FakeRead {
    fn close(self: Box<Self>) -> BoxFuture<'static, Result<(), FsError>> {
        Box::pin(async move {
            if let Some(message) = self.close_error {
                Err(FsError::Io(message.into()))
            } else {
                Ok(())
            }
        })
    }

    fn stat(&self) -> BoxFuture<'_, Result<FsStat, FsError>> {
        Box::pin(async { Ok(self.stat.lock().unwrap().clone()) })
    }

    fn read_at(&self, offset: u64, len: u64) -> BoxFuture<'_, Result<Vec<u8>, FsError>> {
        Box::pin(async move {
            self.read_requests.lock().unwrap().push((offset, len));
            if let ModeOnRead::Set(mode) = self.mode_on_read {
                self.stat.lock().unwrap().entry.mode = mode;
            }
            if let Some(size) = self.size_on_read {
                self.stat.lock().unwrap().known_size = Some(size);
            }
            if offset > 0
                && let Some(modified) = self.modified_on_range_read
            {
                self.stat.lock().unwrap().entry.modified = Some(modified);
            }
            let start = usize::try_from(offset)
                .unwrap_or(self.data.len())
                .min(self.data.len());
            let end = start
                .saturating_add(
                    usize::try_from(len)
                        .unwrap_or(usize::MAX)
                        .min(self.max_read_len.unwrap_or(usize::MAX)),
                )
                .min(self.data.len());
            Ok(self.data[start..end].to_vec())
        })
    }
}

struct FakeHostFs(Arc<FakeFs>);

impl HostFs for FakeHostFs {
    fn open_live<'a>(
        &'a self,
        host: &'a HostRef,
    ) -> BoxFuture<'a, Result<Arc<dyn ProjectFs>, FsError>> {
        self.open(host)
    }

    fn open<'a>(
        &'a self,
        _host: &'a HostRef,
    ) -> BoxFuture<'a, Result<Arc<dyn ProjectFs>, FsError>> {
        let fs: Arc<dyn ProjectFs> = self.0.clone();
        Box::pin(async move { Ok(fs) })
    }
}

fn scope() -> ProjectScope {
    ProjectScope {
        host: HostRef::Local,
        root: HostPath::parse(OsFamily::Posix, "/srv/project").unwrap(),
    }
}

struct GitMetadata {
    core_file_mode_value: &'static str,
    index_mode: &'static str,
    head_mode: &'static str,
}

impl crate::ports::HostExec for GitMetadata {
    fn run<'a>(
        &'a self,
        _host: &'a HostRef,
        request: crate::ports::ExecRequest,
    ) -> BoxFuture<'a, Result<crate::ports::ExecOutput, crate::ports::ExecError>> {
        Box::pin(async move {
            assert!(request.live_only);
            let has = |arg: &str| request.argv.iter().any(|value| value == arg);
            let oid = "45b983be36b73c0788dc9cbcb76cbb80fc7bb057"; // blob "hi\n"
            let stdout = if has("--version") {
                b"git version 2.45.0\n".to_vec()
            } else if has("config") {
                assert!(has("--type=bool") && has("--default=true") && has("core.fileMode"));
                self.core_file_mode_value.as_bytes().to_vec()
            } else if has("--show-prefix") {
                b"\n".to_vec()
            } else if has("--stage") {
                let tag = if has("-v") { "H " } else { "" };
                format!("{tag}{} {oid} 0\tscript\0", self.index_mode).into_bytes()
            } else if has("ls-tree") {
                format!("{} blob {oid}\tscript\0", self.head_mode).into_bytes()
            } else if has("--verify") {
                format!("{oid}\n").into_bytes()
            } else if has("--show-object-format") {
                b"sha1\n".to_vec()
            } else if has("--others") {
                b"loose\0".to_vec()
            } else if has("symbolic-ref") {
                b"main\n".to_vec()
            } else if has("cat-file") {
                b"hi\n".to_vec()
            } else {
                panic!("unexpected Git metadata request")
            };
            Ok(crate::ports::ExecOutput {
                post_pin_error: None,
                code: Some(0),
                stdout,
                stderr: Vec::new(),
                truncated: false,
                stopped_at_cap: false,
            })
        })
    }
}

fn git_mode_fixture(
    metadata: GitMetadata,
    mode: Option<u32>,
    mode_on_read: ModeOnRead,
) -> (crate::project_git::ProjectGit, Arc<Mutex<FakeFsState>>) {
    let (fs, state) = FakeFs::new();
    {
        let mut state = state.lock().unwrap();
        state
            .entries
            .insert("/srv/project".into(), (EntryKind::Dir, Vec::new(), None));
        state.entries.insert(
            "/srv/project/script".into(),
            (EntryKind::File, b"hi\n".to_vec(), mode),
        );
        state.mode_on_read = mode_on_read;
    }
    let files = Arc::new(ProjectFiles::new(
        Arc::new(FakeHostFs(fs)),
        Arc::new(TestCodec),
    ));
    (
        crate::project_git::ProjectGit::new(Arc::new(metadata), files),
        state,
    )
}

#[tokio::test]
async fn git_diff_describes_verified_mode_transitions_after_classifying_snapshots() {
    for staged in [false, true] {
        for (old, new) in [("100644", "100755"), ("100755", "100644")] {
            let (reader, state) = git_mode_fixture(
                GitMetadata {
                    core_file_mode_value: "true\n",
                    index_mode: if staged { new } else { old },
                    head_mode: old,
                },
                Some(if new == "100755" { 0o755 } else { 0o644 }),
                ModeOnRead::Unchanged,
            );
            let expected = format!("old mode {old}\nnew mode {new}\n");
            assert_eq!(
                reader.diff(&scope(), "script", staged).await.unwrap(),
                expected.as_bytes()
            );
            if !staged {
                state
                    .lock()
                    .unwrap()
                    .entries
                    .get_mut("/srv/project/script")
                    .unwrap()
                    .1 = b"changed\n".to_vec();
                let diff = String::from_utf8(reader.diff(&scope(), "script", false).await.unwrap())
                    .unwrap();
                assert!(diff.starts_with(&expected));
                assert!(diff.contains("-hi\n+changed\n"));
                for bytes in [
                    b"binary\0".to_vec(),
                    b"-----BEGIN OPENSSH PRIVATE KEY-----\nsecret\n".to_vec(),
                    vec![b'a'; 2 * 1024 * 1024 + 1],
                ] {
                    state
                        .lock()
                        .unwrap()
                        .entries
                        .get_mut("/srv/project/script")
                        .unwrap()
                        .1 = bytes;
                    assert!(reader.diff(&scope(), "script", false).await.is_err());
                }
            }
        }
    }
}

#[tokio::test]
async fn git_diff_omits_unverified_or_disabled_working_mode_changes() {
    use ModeOnRead::{Set, Unchanged};
    for (config, mode, after) in [
        ("false\n", Some(0o755), Unchanged),
        ("true\n", None, Unchanged),
        ("true\n", Some(0o755), Set(Some(0o644))),
    ] {
        let (reader, _) = git_mode_fixture(
            GitMetadata {
                core_file_mode_value: config,
                index_mode: "100644",
                head_mode: "100644",
            },
            mode,
            after,
        );
        assert_eq!(
            reader.diff(&scope(), "script", false).await.unwrap(),
            Vec::<u8>::new()
        );
    }
}

async fn assert_git_mode_status(
    reader: &crate::project_git::ProjectGit,
    changed: Option<&str>,
    skipped: usize,
) {
    let mut target = scope();
    target.host = HostRef::Saved(tauminus_domain::HostId::parse("remote-posix").unwrap());
    let status = reader.status(&target).await.unwrap();
    assert_eq!(
        status
            .changes
            .iter()
            .find(|c| c.path == "script")
            .map(|c| c.status.as_str()),
        changed
    );
    assert_eq!(status.skipped, skipped);
    assert_eq!(status.branch.as_deref(), Some("main"));
    assert!(
        status
            .changes
            .iter()
            .any(|c| c.path == "loose" && c.status == "??")
    );
}

#[tokio::test]
async fn posix_git_status_compares_owner_exec_from_bounded_handle_snapshots() {
    use ModeOnRead::{Set, Unchanged};
    for (config, index, head, mode, after, changed, skipped) in [
        (
            "true\n",
            "100644",
            "100644",
            Some(0o755),
            Unchanged,
            Some(" M"),
            0,
        ),
        (
            "true\n",
            "100755",
            "100755",
            Some(0o644),
            Unchanged,
            Some(" M"),
            0,
        ),
        (
            "false\n",
            "100644",
            "100644",
            Some(0o755),
            Unchanged,
            None,
            0,
        ),
        (
            "true\n",
            "100644",
            "100644",
            Some(0o655),
            Unchanged,
            None,
            0,
        ),
        (
            "true\n",
            "100755",
            "100644",
            Some(0o644),
            Unchanged,
            Some("MM"),
            0,
        ),
        ("true\n", "100644", "100644", None, Unchanged, None, 1),
        ("false\n", "100644", "100644", None, Unchanged, None, 0),
        ("true\n", "100644", "100755", None, Unchanged, Some("M "), 1),
        (
            "true\n",
            "100644",
            "100644",
            Some(0o644),
            Set(Some(0o755)),
            None,
            1,
        ),
        (
            "true\n",
            "100644",
            "100644",
            Some(0o644),
            Set(None),
            None,
            1,
        ),
    ] {
        let (reader, state) = git_mode_fixture(
            GitMetadata {
                core_file_mode_value: config,
                index_mode: index,
                head_mode: head,
            },
            mode,
            after,
        );
        assert_git_mode_status(&reader, changed, skipped).await;
        assert!(
            state
                .lock()
                .unwrap()
                .ops
                .iter()
                .all(|op| op.starts_with("open_read:"))
        );
    }
}

#[tokio::test]
async fn git_mode_inspection_limits_preserve_metadata_and_count_each_skip_once() {
    for expired in [false, true] {
        let (reader, state) = git_mode_fixture(
            GitMetadata {
                core_file_mode_value: "true\n",
                index_mode: "100755",
                head_mode: "100644",
            },
            None,
            ModeOnRead::Unchanged,
        );
        if !expired {
            state
                .lock()
                .unwrap()
                .reported_size
                .insert("/srv/project/script".into(), 2 * 1024 * 1024 + 1);
        }
        let reader = if expired {
            reader.with_working_budget(std::time::Duration::ZERO)
        } else {
            reader
        };
        let status = reader.status(&scope()).await.unwrap();
        assert_eq!(status.skipped, 1);
        assert_eq!(
            status
                .changes
                .iter()
                .find(|c| c.path == "script")
                .unwrap()
                .status,
            "M "
        );
        assert_eq!(status.branch.as_deref(), Some("main"));
        assert!(
            status
                .changes
                .iter()
                .any(|c| c.path == "loose" && c.status == "??")
        );
    }
}

#[tokio::test]
async fn a_failed_raw_snapshot_still_consumes_its_reserved_read_budget() {
    let (fs, state) = FakeFs::new();
    {
        let mut s = state.lock().unwrap();
        s.entries
            .insert("/srv/project".into(), (EntryKind::Dir, Vec::new(), None));
        s.entries.insert(
            "/srv/project/partial".into(),
            (EntryKind::File, b"x".to_vec(), None),
        );
        s.reported_size.insert("/srv/project/partial".into(), 4);
    }
    let files = ProjectFiles::new(Arc::new(FakeHostFs(fs)), Arc::new(TestCodec));
    let mut budget = 5;
    assert!(
        files
            .comparison_snapshot(&scope(), "partial", 5, &mut budget)
            .await
            .is_err()
    );
    assert_eq!(budget, 1);
    assert!(
        files
            .comparison_snapshot(&scope(), "partial", 5, &mut budget)
            .await
            .is_err()
    );
    assert_eq!(budget, 1);
}

#[tokio::test]
async fn explicit_directory_links_reveal_canonical_targets_and_reject_escapes() {
    let (fs, state) = FakeFs::new();
    {
        let mut s = state.lock().unwrap();
        for path in ["/srv/project", "/srv/project/real", "/outside"] {
            s.entries
                .insert(path.into(), (EntryKind::Dir, Vec::new(), None));
        }
        s.symlinks
            .insert("/srv/project/alias".into(), "/srv/project/real".into());
        s.symlinks
            .insert("/srv/project/real/back".into(), "/srv/project".into());
        s.symlinks
            .insert("/srv/project/escape".into(), "/outside".into());
    }
    let files = ProjectFiles::new(Arc::new(FakeHostFs(fs)), Arc::new(TestCodec));
    assert_eq!(
        files
            .live_only()
            .link_target(&scope(), "alias")
            .await
            .unwrap(),
        ("real".into(), true)
    );
    assert_eq!(
        files
            .live_only()
            .link_target(&scope(), "real/back")
            .await
            .unwrap(),
        (String::new(), true)
    );
    assert!(matches!(
        files.live_only().link_target(&scope(), "escape").await,
        Err(ProjectFilesError::EscapesRoot)
    ));
    assert!(
        !state
            .lock()
            .unwrap()
            .ops
            .iter()
            .any(|op| op.starts_with("write") || op.starts_with("mkdir"))
    );
}

#[tokio::test]
async fn age_identity_with_windows_1252_comment_header_is_blocked_by_both_reads() {
    let (fs, state) = FakeFs::new();
    {
        let mut s = state.lock().unwrap();
        s.entries
            .insert("/srv/project".into(), (EntryKind::Dir, Vec::new(), None));
        s.entries.insert(
            "/srv/project/identity.txt".into(),
            (
                EntryKind::File,
                b"# created: caf\xe9\n# public key: age1example\nAGE-SECRET-KEY-1EXAMPLE\n"
                    .to_vec(),
                Some(0o600),
            ),
        );
    }
    let pf = ProjectFiles::new(Arc::new(FakeHostFs(fs)), Arc::new(TestCodec));
    assert!(matches!(
        pf.read(&scope(), "identity.txt", None).await.unwrap(),
        ReadOutcome::MetadataOnly {
            reason: MetadataReason::PrivateKey,
            ..
        }
    ));
    assert!(matches!(
        pf.read_range(&scope(), "identity.txt", 0, 64).await,
        Err(ProjectFilesError::PrivateKey)
    ));
}

fn disconnecting_project_files() -> (ProjectFiles, Arc<Mutex<FakeFsState>>) {
    let (fs, state) = FakeFs::new();
    {
        let mut s = state.lock().unwrap();
        s.entries
            .insert("/srv/project".into(), (EntryKind::Dir, Vec::new(), None));
        s.entries.insert(
            "/srv/project/source.txt".into(),
            (EntryKind::File, b"source".to_vec(), Some(0o640)),
        );
        s.entries.insert(
            "/srv/project/target.txt".into(),
            (EntryKind::File, b"target bytes".to_vec(), Some(0o644)),
        );
        s.connection = FakeConnection::DisconnectAfterMutation;
    }
    (
        ProjectFiles::new(Arc::new(FakeHostFs(fs)), Arc::new(TestCodec)),
        state,
    )
}

#[tokio::test]
async fn write_requires_an_editable_existing_target() {
    let (pf, state) = disconnecting_project_files();
    let cases = [
        ("identity.txt", b"AGE-SECRET-KEY-1XYZ\n".as_slice(), None),
        ("binary.txt", b"binary\0", None),
        ("large.txt", b"text", Some(MAX_EDIT_BYTES + 1)),
        ("huge.txt", b"text", Some(MAX_READ_ONLY_BYTES + 1)),
    ];
    for (name, bytes, size) in cases {
        let path = format!("/srv/project/{name}");
        {
            let mut state = state.lock().unwrap();
            state
                .entries
                .insert(path.clone(), (EntryKind::File, bytes.to_vec(), Some(0o644)));
            if let Some(size) = size {
                state.reported_size.insert(path.clone(), size);
            }
        }
        let err = pf
            .write(&scope(), name, "updated", WriteOptions::default())
            .await
            .unwrap_err();
        assert!(
            match name {
                "identity.txt" => matches!(err, ProjectFilesError::PrivateKey),
                "binary.txt" => matches!(err, ProjectFilesError::BinaryFile),
                _ => matches!(err, ProjectFilesError::TooLargeToEdit),
            },
            "{err:?}"
        );
        assert_eq!(state.lock().unwrap().entries[&path].1, bytes);
    }
}

#[tokio::test]
async fn private_key_symlink_name_blocks_content_access() {
    let (pf, state) = disconnecting_project_files();
    state.lock().unwrap().symlinks.insert(
        "/srv/project/id_ed25519".into(),
        "/srv/project/target.txt".into(),
    );
    assert!(matches!(
        pf.read(&scope(), "id_ed25519", None).await.unwrap(),
        ReadOutcome::MetadataOnly {
            reason: MetadataReason::PrivateKey,
            ..
        }
    ));
    assert!(matches!(
        pf.read_range(&scope(), "id_ed25519", 0, 1).await,
        Err(ProjectFilesError::PrivateKey)
    ));
    assert!(matches!(
        pf.write(&scope(), "id_ed25519", "updated", WriteOptions::default())
            .await,
        Err(ProjectFilesError::PrivateKey)
    ));
}

#[tokio::test]
async fn write_reports_the_staged_path_when_discard_fails() {
    let (pf, state) = disconnecting_project_files();
    {
        let mut state = state.lock().unwrap();
        state.contents_on_stage = Some(("/srv/project/target.txt".into(), b"binary\0".to_vec()));
        state.discard_error = Some(FsError::Io("remove refused".into()));
    }
    let error = pf
        .write(&scope(), "target.txt", "updated", WriteOptions::default())
        .await
        .unwrap_err()
        .to_string();
    let state = state.lock().unwrap();
    let path = state
        .ops
        .iter()
        .find_map(|op| op.strip_prefix("write_staged:"))
        .unwrap();
    assert!(
        error.contains(&ProjectFilesError::BinaryFile.to_string()),
        "{error}"
    );
    assert!(
        error.contains(path) && error.contains("remove refused"),
        "{error}"
    );
}

#[tokio::test]
async fn new_local_write_reports_unknown_umask_mode_after_post_stat_failure() {
    let (pf, _) = disconnecting_project_files();
    let outcome = pf
        .write(&scope(), "new.txt", "new", WriteOptions::default())
        .await
        .unwrap();
    assert_eq!(outcome.entry.mode, None);
}

#[tokio::test]
async fn windows_write_and_copy_report_no_posix_mode_after_post_stat_failure() {
    for copy in [false, true] {
        let (fs, state) = FakeFs::new();
        {
            let mut state = state.lock().unwrap();
            state.family = Some(OsFamily::Windows);
            state.connection = FakeConnection::DisconnectAfterMutation;
            state
                .entries
                .insert(r"C:\project".into(), (EntryKind::Dir, Vec::new(), None));
            state.entries.insert(
                r"C:\project\source.txt".into(),
                (EntryKind::File, b"source".to_vec(), None),
            );
            state.entries.insert(
                r"C:\project\target.txt".into(),
                (EntryKind::File, b"target".to_vec(), None),
            );
        }
        let project = ProjectFiles::new(Arc::new(FakeHostFs(fs)), Arc::new(TestCodec));
        let scope = ProjectScope {
            host: HostRef::Local,
            root: HostPath::parse(OsFamily::Windows, "C:/project").unwrap(),
        };
        let entry = if copy {
            project
                .copy(&scope, "source.txt", "target.txt", true)
                .await
                .unwrap()
        } else {
            project
                .write(&scope, "target.txt", "text", WriteOptions::default())
                .await
                .unwrap()
                .entry
        };
        assert_eq!(entry.mode, None);
    }
}

#[tokio::test]
async fn write_discards_the_stage_when_the_target_becomes_uneditable() {
    let target = "/srv/project/target.txt";
    for (contents, expected) in [
        (b"binary\0".to_vec(), ProjectFilesError::BinaryFile),
        (
            b"AGE-SECRET-KEY-1XYZ\n".to_vec(),
            ProjectFilesError::PrivateKey,
        ),
        (
            vec![b'a'; usize::try_from(MAX_EDIT_BYTES + 1).unwrap()],
            ProjectFilesError::TooLargeToEdit,
        ),
    ] {
        let (pf, state) = disconnecting_project_files();
        state.lock().unwrap().contents_on_stage = Some((target.into(), contents.clone()));
        let result = pf
            .write(&scope(), "target.txt", "updated", WriteOptions::default())
            .await;
        assert_eq!(result.unwrap_err(), expected);
        let state = state.lock().unwrap();
        assert_eq!(state.entries[target].1, contents);
        assert!(state.ops.iter().any(|op| op == "discard_stage"));
        assert!(
            state
                .ops
                .iter()
                .all(|op| !op.starts_with("publish_replace:"))
        );
        assert!(
            state
                .entries
                .keys()
                .all(|path| !path.contains(".tauminus-save-"))
        );
    }
}

#[tokio::test]
async fn a_file_that_grows_past_the_edit_limit_uses_its_larger_read_tier() {
    let target = "/srv/project/target.txt";
    for size in [MAX_EDIT_BYTES + 1, MAX_READ_ONLY_BYTES + 1] {
        let (pf, state) = disconnecting_project_files();
        {
            let mut state = state.lock().unwrap();
            state.reported_size.insert(target.into(), MAX_EDIT_BYTES);
            state.entries.get_mut(target).unwrap().1 =
                vec![b'a'; usize::try_from(MAX_EDIT_BYTES + 1).unwrap()];
            state.size_on_read = Some(size);
        }
        let outcome = pf.read(&scope(), "target.txt", None).await.unwrap();
        match outcome {
            ReadOutcome::ReadOnlyRange { entry, .. } if size <= MAX_READ_ONLY_BYTES => {
                assert_eq!(entry.size, size);
            }
            ReadOutcome::MetadataOnly {
                entry,
                reason: MetadataReason::TooLarge,
            } if size > MAX_READ_ONLY_BYTES => {
                assert_eq!(entry.size, size);
            }
            other => panic!("unexpected read outcome: {other:?}"),
        }
    }
}

#[tokio::test]
async fn whole_read_requires_agreement_with_handle_size() {
    let (pf, state) = disconnecting_project_files();
    state
        .lock()
        .unwrap()
        .reported_size
        .insert("/srv/project/target.txt".into(), 25);
    assert!(matches!(
        pf.read(&scope(), "target.txt", None).await,
        Err(ProjectFilesError::Fs(FsError::Io(message))) if message == "file size changed during read"
    ));
}

#[tokio::test]
async fn zero_length_range_returns_no_bytes_before_eof() {
    let (pf, _) = disconnecting_project_files();
    let result = pf.read_range(&scope(), "target.txt", 1, 0).await.unwrap();
    assert_eq!(result.bytes, [] as [u8; 0]);
    assert!(!result.eof);
}

#[tokio::test]
async fn range_read_refuses_an_incomplete_reply_with_unchanged_size() {
    // Small files are read whole while sniffing. Larger files use a separate
    // range request after sniffing.
    for (size, expected) in [
        (100, "file size changed during read"),
        (MAX_EDIT_BYTES + 1, "incomplete range read"),
    ] {
        let (pf, state) = disconnecting_project_files();
        {
            let mut state = state.lock().unwrap();
            let path = "/srv/project/target.txt";
            state.entries.get_mut(path).unwrap().1 = b"abcd".to_vec();
            state.reported_size.insert(path.into(), size);
        }
        assert!(matches!(
            pf.read_range(&scope(), "target.txt", 0, 10).await,
            Err(ProjectFilesError::Fs(FsError::Io(message))) if message == expected
        ));
    }
}

#[tokio::test]
async fn range_reuses_the_classified_prefix_across_its_boundary() {
    let (pf, state) = disconnecting_project_files();
    let requests = {
        let mut state = state.lock().unwrap();
        let path = "/srv/project/target.txt";
        let mut data = vec![b'x'; BINARY_WINDOW];
        data.extend_from_slice(b"tail");
        state.entries.get_mut(path).unwrap().1 = data;
        state.reported_size.insert(path.into(), MAX_EDIT_BYTES + 1);
        Arc::clone(&state.read_requests)
    };
    let start = BINARY_WINDOW as u64 - 2;
    assert_eq!(
        pf.read_range(&scope(), "target.txt", start, 6)
            .await
            .unwrap()
            .bytes,
        b"xxtail"
    );
    assert_eq!(
        *requests.lock().unwrap(),
        [(0, BINARY_WINDOW as u64), (BINARY_WINDOW as u64, 4)]
    );
}

#[tokio::test]
async fn download_checks_the_name_reported_by_the_open_handle() {
    let (pf, state) = disconnecting_project_files();
    state.lock().unwrap().opened_name = Some("identity".into());
    let dir = tempfile::tempdir().unwrap();
    let (progress, _) = tokio::sync::watch::channel(crate::ports::TransferProgress::default());
    let (_stop, mut cancel) = tokio::sync::watch::channel(());
    let err = pf
        .download_to(
            &scope(),
            "target.txt",
            &dir.path().join("copy"),
            &progress,
            &mut cancel,
        )
        .await
        .unwrap_err();
    assert_eq!(err, ProjectFilesError::PrivateKey.to_string());
    assert!(
        state
            .lock()
            .unwrap()
            .read_requests
            .lock()
            .unwrap()
            .is_empty()
    );
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn range_read_refuses_a_file_that_changed_during_the_read() {
    let (pf, state) = disconnecting_project_files();
    {
        let mut state = state.lock().unwrap();
        state
            .reported_size
            .insert("/srv/project/target.txt".into(), MAX_EDIT_BYTES + 1);
        state.entries.get_mut("/srv/project/target.txt").unwrap().1 = vec![b'x'; BINARY_WINDOW + 8];
        state.modified_on_range_read = Some(1_700_000_001);
    }
    assert!(matches!(
        pf.read_range(&scope(), "target.txt", BINARY_WINDOW as u64, 2).await,
        Err(ProjectFilesError::Fs(FsError::Io(message))) if message == "file changed during range read"
    ));
}

#[tokio::test]
async fn write_returns_published_mode_after_post_mutation_disconnect() {
    let (pf, state) = disconnecting_project_files();
    let outcome = pf
        .write(&scope(), "target.txt", "updated", WriteOptions::default())
        .await
        .unwrap();
    assert_eq!(outcome.entry.mode, Some(0o644));
    assert_eq!(
        state.lock().unwrap().entries["/srv/project/target.txt"].1,
        b"updated"
    );
}

#[tokio::test]
async fn create_returns_known_metadata_after_post_mutation_disconnect() {
    for (kind, entry_kind) in [
        (CreateKind::File, EntryKind::File),
        (CreateKind::Dir, EntryKind::Dir),
    ] {
        let (pf, state) = disconnecting_project_files();
        let entry = pf.create(&scope(), "new", kind).await.unwrap();
        assert_eq!(
            entry,
            FsEntry::from_remote(RemoteEntry {
                name: "new".into(),
                kind: entry_kind,
                size: 0,
                modified: None,
                mode: None,
                uid: None,
                gid: None,
                owner: None,
                group: None,
            })
        );
        assert_eq!(
            state.lock().unwrap().entries["/srv/project/new"].0,
            entry_kind
        );
    }
}

#[tokio::test]
async fn rename_returns_source_metadata_after_post_mutation_disconnect() {
    let (pf, state) = disconnecting_project_files();
    let entry = pf
        .rename(&scope(), "source.txt", "target.txt", true)
        .await
        .unwrap();
    assert_eq!(
        entry,
        FsEntry::from_remote(FakeFs::entry_for(
            "target.txt",
            EntryKind::File,
            6,
            Some(0o640)
        ))
    );
    let s = state.lock().unwrap();
    assert!(!s.entries.contains_key("/srv/project/source.txt"));
    assert_eq!(s.entries["/srv/project/target.txt"].1, b"source");
}

#[tokio::test]
async fn copy_returns_staged_metadata_after_post_mutation_disconnect() {
    let (pf, state) = disconnecting_project_files();
    state
        .lock()
        .unwrap()
        .reported_size
        .insert("/srv/project/source.txt".into(), 10);
    let entry = pf
        .copy(&scope(), "source.txt", "target.txt", true)
        .await
        .unwrap();
    assert_eq!(
        entry,
        FsEntry::from_remote(FakeFs::entry_for(
            "target.txt",
            EntryKind::File,
            6,
            Some(0o644)
        ))
    );
    let s = state.lock().unwrap();
    assert_eq!(s.entries["/srv/project/source.txt"].1, b"source");
    assert_eq!(s.entries["/srv/project/target.txt"].1, b"source");
    assert!(s.ops.iter().any(|op| op.starts_with("publish_replace:")));
}

#[tokio::test]
async fn copy_over_symlink_uses_source_mode_and_keeps_referent() {
    let (fs, state) = FakeFs::new();
    {
        let mut s = state.lock().unwrap();
        s.entries
            .insert("/srv/project".into(), (EntryKind::Dir, Vec::new(), None));
        s.entries.insert(
            "/srv/project/source.txt".into(),
            (EntryKind::File, b"source".to_vec(), Some(0o600)),
        );
        s.entries.insert(
            "/srv/project/referent.txt".into(),
            (EntryKind::File, b"referent".to_vec(), Some(0o644)),
        );
        s.symlinks.insert(
            "/srv/project/target.txt".into(),
            "/srv/project/referent.txt".into(),
        );
    }
    let pf = ProjectFiles::new(Arc::new(FakeHostFs(fs)), Arc::new(TestCodec));
    pf.copy(&scope(), "source.txt", "target.txt", true)
        .await
        .unwrap();

    let s = state.lock().unwrap();
    let (_, bytes, staged_mode) = &s.entries["/srv/project/target.txt"];
    assert_eq!(*staged_mode, Some(0o600));
    assert_eq!(bytes, b"source");
    assert_eq!(s.entries["/srv/project/referent.txt"].1, b"referent");
    assert!(!s.symlinks.contains_key("/srv/project/target.txt"));
    assert!(s.ops.iter().any(|op| op.starts_with("publish_replace:")));
}

#[tokio::test]
async fn listing_distinguishes_kinds_and_sanitizes_host_names() {
    let (fs, state) = FakeFs::new();
    {
        let mut s = state.lock().unwrap();
        s.entries.insert(
            "/srv/project".into(),
            (EntryKind::Dir, Vec::new(), Some(0o755)),
        );
        s.list_override.insert(
            "/srv/project".into(),
            vec![
                FakeFs::entry_for("evil\u{202E}txt.exe\n", EntryKind::File, 12, Some(0o644)),
                FakeFs::entry_for("sub", EntryKind::Dir, 0, Some(0o755)),
                FakeFs::entry_for("link", EntryKind::Link, 0, Some(0o777)),
                FakeFs::entry_for("secret-dir", EntryKind::NoAccess, 0, None),
            ],
        );
    }
    let pf = ProjectFiles::new(Arc::new(FakeHostFs(fs)), Arc::new(TestCodec));
    let listing = pf.list(&scope(), "").await.unwrap();
    assert_eq!(listing.entries[0].kind, EntryKind::Dir);
    assert_eq!(listing.entries[0].display_name, "sub");
    let evil = listing
        .entries
        .iter()
        .find(|e| e.kind == EntryKind::File)
        .unwrap();
    assert_eq!(evil.display_name, "eviltxt.exe");
    assert!(listing.entries.iter().any(|e| e.kind == EntryKind::Link));
    assert!(
        listing
            .entries
            .iter()
            .any(|e| e.kind == EntryKind::NoAccess)
    );
}

#[tokio::test]
async fn oversized_neutral_names_read_only_the_private_key_prefix() {
    let (fs, state) = FakeFs::new();
    let requests = Arc::clone(&state.lock().unwrap().read_requests);
    let files = ProjectFiles::new(Arc::new(FakeHostFs(fs)), Arc::new(TestCodec));
    for (path, header, reason) in [
        (
            "report.bin",
            "-----BEGIN TEST PRIVATE KEY-----",
            MetadataReason::PrivateKey,
        ),
        ("log.bin", "ordinary log", MetadataReason::TooLarge),
    ] {
        {
            let mut s = state.lock().unwrap();
            s.entries
                .insert("/srv/project".into(), (EntryKind::Dir, Vec::new(), None));
            let full = format!("/srv/project/{path}");
            let mut data = vec![b'x'; 4096];
            data[..header.len()].copy_from_slice(header.as_bytes());
            data[header.len()] = b'\n';
            s.entries
                .insert(full.clone(), (EntryKind::File, data, Some(0o600)));
            s.reported_size.insert(full, MAX_READ_ONLY_BYTES + 1);
        }
        requests.lock().unwrap().clear();
        assert!(
            matches!(files.read(&scope(),path,None).await.unwrap(),ReadOutcome::MetadataOnly{reason:actual,..} if actual==reason)
        );
        assert_eq!(*requests.lock().unwrap(), [(0, 512)]);
    }
}

#[tokio::test]
async fn range_detects_late_windows1252_and_searches_byte_offsets() {
    let (fs, state) = FakeFs::new();
    let len = 50 * 1024 * 1024;
    let hit = len - 4;
    let mut bytes = vec![b'a'; len];
    bytes[hit..].copy_from_slice(b"caf\xe9");
    {
        let mut state = state.lock().unwrap();
        state
            .entries
            .insert("/srv/project".into(), (EntryKind::Dir, Vec::new(), None));
        state
            .entries
            .insert("/srv/project/log".into(), (EntryKind::File, bytes, None));
    }
    let requests = Arc::clone(&state.lock().unwrap().read_requests);
    let files = ProjectFiles::new(Arc::new(FakeHostFs(fs)), Arc::new(TestCodec));
    assert!(matches!(
        files.read(&scope(), "log", None).await.unwrap(),
        ReadOutcome::ReadOnlyRange {
            encoding: FileEncoding::Utf8,
            encoding_provisional: true,
            ..
        }
    ));
    assert_eq!(*requests.lock().unwrap(), [(0, BINARY_WINDOW as u64)]);
    let last_page = u64::try_from(len).unwrap() - super::RANGE_BYTES;
    files
        .read_range(&scope(), "log", last_page, super::RANGE_BYTES)
        .await
        .unwrap();
    assert_eq!(
        requests.lock().unwrap().last(),
        Some(&(last_page, super::RANGE_BYTES))
    );
    let page = files
        .search_range(
            &scope(),
            "log",
            u32::try_from(len - 1024 * 1024).unwrap(),
            "caf\u{e9}",
            None,
            (len as u64, Some(1_700_000_000), super::RangeBom::None),
        )
        .await
        .unwrap();
    assert!(page.invalid_utf8);
    assert_eq!(page.matches, [] as [u32; 0]);
    assert_eq!(page.windows1252_matches, [u32::try_from(hit).unwrap()]);
}

#[tokio::test]
async fn range_search_refuses_stale_size_or_timestamp_including_missing_timestamp() {
    let (files, state) = disconnecting_project_files();
    let size = state.lock().unwrap().entries["/srv/project/target.txt"]
        .1
        .len() as u64;
    for expected in [
        (size + 1, Some(1_700_000_000)),
        (size, None),
        (size, Some(1_700_000_001)),
    ] {
        let error = files
            .search_range(
                &scope(),
                "target.txt",
                0,
                "text",
                Some(FileEncoding::Utf8),
                (expected.0, expected.1, super::RangeBom::None),
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("Reopen"), "{error}");
    }
}

#[tokio::test]
async fn range_search_rejects_changed_bom_at_a_nonzero_offset_until_reopened() {
    let (files, state) = disconnecting_project_files();
    let path = "/srv/project/target.txt";
    let size = usize::try_from(MAX_EDIT_BYTES + 1).unwrap();
    state.lock().unwrap().entries.get_mut(path).unwrap().1 = vec![b'a'; size];
    for mtime in [None, Some(1_700_000_000)] {
        state.lock().unwrap().handle_mtime = mtime;
        let mut previous = super::RangeBom::None;
        let hit = 3 * 1024 * 1024;
        let mut previous_encoding = None;
        for (prefix, bom, encoded) in [
            (
                b"\xef\xbb\xbf".as_slice(),
                super::RangeBom::Utf8,
                b"Q!".as_slice(),
            ),
            (b"\xff\xfe", super::RangeBom::Utf16Le, b"Q\0!\0"),
            (b"\xfe\xff", super::RangeBom::Utf16Be, b"\0Q\0!"),
            (b"abc", super::RangeBom::None, b"Q!"),
        ] {
            {
                let mut state = state.lock().unwrap();
                let data = &mut state.entries.get_mut(path).unwrap().1;
                data[..3].fill(b'a');
                data[..prefix.len()].copy_from_slice(prefix);
                data[hit..hit + 4].fill(b'a');
                data[hit..hit + encoded.len()].copy_from_slice(encoded);
            }
            let offset = u32::try_from(hit).unwrap();
            let version = (size as u64, mtime, previous);
            assert!(
                files
                    .search_range(
                        &scope(),
                        "target.txt",
                        offset,
                        "Q!",
                        previous_encoding,
                        version
                    )
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("Reopen")
            );
            let ReadOutcome::ReadOnlyRange {
                bom: opened,
                encoding,
                encoding_provisional,
                ..
            } = files.read(&scope(), "target.txt", None).await.unwrap()
            else {
                panic!("expected range")
            };
            assert_eq!(opened, bom);
            let search_encoding = (!encoding_provisional).then_some(encoding);
            let hits = files
                .search_range(
                    &scope(),
                    "target.txt",
                    offset,
                    "Q!",
                    search_encoding,
                    (version.0, version.1, opened),
                )
                .await
                .unwrap();
            assert_eq!(hits.matches, [offset]);
            previous = bom;
            previous_encoding = search_encoding;
        }
    }
}

#[tokio::test]
async fn search_ignores_only_the_initial_byte_order_mark() {
    use super::RangeBom;
    let (files, state) = disconnecting_project_files();
    for (mark, bom, encoding) in [
        (
            b"\xef\xbb\xbf".as_slice(),
            RangeBom::Utf8,
            FileEncoding::Utf8,
        ),
        (b"\xff\xfe", RangeBom::Utf16Le, FileEncoding::Utf16Le),
        (b"\xfe\xff", RangeBom::Utf16Be, FileEncoding::Utf16Be),
    ] {
        let bytes = mark.repeat(3);
        state
            .lock()
            .unwrap()
            .entries
            .get_mut("/srv/project/target.txt")
            .unwrap()
            .1
            .clone_from(&bytes);
        let version = (bytes.len() as u64, Some(1_700_000_000), bom);
        let width = u32::try_from(mark.len()).unwrap();
        for offset in [0, width] {
            let hits = files
                .search_range(
                    &scope(),
                    "target.txt",
                    offset,
                    "\u{feff}",
                    Some(encoding),
                    version,
                )
                .await
                .unwrap();
            assert_eq!(hits.matches, [width, width * 2]);
        }
    }
}

#[tokio::test]
async fn ranged_search_reports_utf16_byte_offsets_across_page_boundaries() {
    use super::RANGE_BYTES;
    let query = "caf\u{e9}\u{1f642}";
    for little in [true, false] {
        let (fs, state) = FakeFs::new();
        let mut bytes = vec![b' '; usize::try_from(MAX_EDIT_BYTES + 2).unwrap()];
        bytes[..2].copy_from_slice(if little { &[0xff, 0xfe] } else { &[0xfe, 0xff] });
        let encoded: Vec<u8> = query
            .encode_utf16()
            .flat_map(|c| {
                if little {
                    c.to_le_bytes()
                } else {
                    c.to_be_bytes()
                }
            })
            .collect();
        let hit = usize::try_from(RANGE_BYTES).unwrap() - 4;
        bytes[hit..hit + encoded.len()].copy_from_slice(&encoded);
        {
            let mut s = state.lock().unwrap();
            s.entries
                .insert("/srv/project".into(), (EntryKind::Dir, Vec::new(), None));
            s.entries.insert(
                "/srv/project/log".into(),
                (EntryKind::File, bytes, Some(0o644)),
            );
        }
        let files = ProjectFiles::new(Arc::new(FakeHostFs(fs)), Arc::new(TestCodec));
        assert_eq!(
            files
                .search_range(
                    &scope(),
                    "log",
                    0,
                    query,
                    Some(if little {
                        FileEncoding::Utf16Le
                    } else {
                        FileEncoding::Utf16Be
                    }),
                    (
                        MAX_EDIT_BYTES + 2,
                        Some(1_700_000_000),
                        if little {
                            super::RangeBom::Utf16Le
                        } else {
                            super::RangeBom::Utf16Be
                        }
                    )
                )
                .await
                .unwrap()
                .matches,
            vec![u32::try_from(hit).unwrap()]
        );
        assert_eq!(
            files
                .search_range(
                    &scope(),
                    "log",
                    u32::try_from(RANGE_BYTES).unwrap(),
                    query,
                    Some(if little {
                        FileEncoding::Utf16Le
                    } else {
                        FileEncoding::Utf16Be
                    }),
                    (
                        MAX_EDIT_BYTES + 2,
                        Some(1_700_000_000),
                        if little {
                            super::RangeBom::Utf16Le
                        } else {
                            super::RangeBom::Utf16Be
                        }
                    )
                )
                .await
                .unwrap()
                .matches,
            Vec::<u32>::new()
        );
    }
}

#[tokio::test]
async fn project_download_classifies_the_copied_prefix_across_short_reads() {
    let (fs, state) = FakeFs::new();
    let bytes = vec![b'x'; 517];
    let requests = {
        let mut s = state.lock().unwrap();
        s.max_read_len = Some(7);
        s.entries
            .insert("/srv/project".into(), (EntryKind::Dir, Vec::new(), None));
        for (name, data) in [
            ("notes", bytes.clone()),
            (
                "sample",
                b"-----BEGIN PRIVATE KEY-----\nsynthetic marker only".to_vec(),
            ),
        ] {
            s.entries.insert(
                format!("/srv/project/{name}"),
                (EntryKind::File, data, None),
            );
        }
        Arc::clone(&s.read_requests)
    };
    let files = ProjectFiles::new(Arc::new(FakeHostFs(fs)), Arc::new(TestCodec));
    let dir = tempfile::tempdir().unwrap();
    let (progress, _) = tokio::sync::watch::channel(crate::ports::TransferProgress::default());
    let (_stop, mut cancel) = tokio::sync::watch::channel(());
    let destination = dir.path().join("notes");
    files
        .download_to(&scope(), "notes", &destination, &progress, &mut cancel)
        .await
        .unwrap();
    assert_eq!(std::fs::read(&destination).unwrap(), bytes);
    let offsets: Vec<_> = requests
        .lock()
        .unwrap()
        .iter()
        .map(|&(offset, _)| offset)
        .collect();
    assert_eq!(offsets, (0..517).step_by(7).collect::<Vec<_>>());
    for size in [0, 511, 512, 513] {
        let expected = bytes[..size].to_vec();
        state
            .lock()
            .unwrap()
            .entries
            .get_mut("/srv/project/notes")
            .unwrap()
            .1
            .clone_from(&expected);
        std::fs::remove_file(&destination).unwrap();
        files
            .download_to(&scope(), "notes", &destination, &progress, &mut cancel)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&destination).unwrap(), expected);
    }
    let err = files
        .download_to(
            &scope(),
            "sample",
            &dir.path().join("sample"),
            &progress,
            &mut cancel,
        )
        .await
        .unwrap_err();
    assert_eq!(err, ProjectFilesError::PrivateKey.to_string());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[tokio::test]
async fn project_downloads_use_the_transfer_queue_and_confined_handle() {
    use crate::{Connections, Files, TransferStatus};
    let (fs, state) = FakeFs::new();
    let bytes = b"\x89PNG\r\n\x1a\n\0raster";
    {
        let mut s = state.lock().unwrap();
        s.entries
            .insert("/srv/project".into(), (EntryKind::Dir, Vec::new(), None));
        s.entries.insert(
            "/srv/project/test.png".into(),
            (EntryKind::File, bytes.to_vec(), Some(0o600)),
        );
        s.entries.insert(
            "/srv/project/id_ed25519".into(),
            (EntryKind::File, bytes.to_vec(), Some(0o600)),
        );
    }
    let files = Arc::new(ProjectFiles::new(
        Arc::new(FakeHostFs(fs)),
        Arc::new(TestCodec),
    ));
    assert!(
        matches!(files.read(&scope(),"test.png",None).await.unwrap(),ReadOutcome::Image{mime:"image/png",bytes:ref data,..} if data==bytes)
    );
    assert!(matches!(
        files.read(&scope(), "id_ed25519", None).await.unwrap(),
        ReadOutcome::MetadataOnly {
            reason: MetadataReason::PrivateKey,
            ..
        }
    ));
    let queue = Files::new(Arc::new(Connections::new(Arc::new(
        crate::fakes::FakeConnector::default(),
    ))));
    let retry_dir = tempfile::tempdir().unwrap();
    state.lock().unwrap().close_error = Some("source close failed");
    let retry = queue
        .download_project(files.clone(), scope(), "test.png", retry_dir.path())
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !queue
            .transfers()
            .iter()
            .any(|r| r.id == retry && r.status == TransferStatus::Failed)
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(std::fs::read_dir(retry_dir.path()).unwrap().count(), 0);
    state.lock().unwrap().close_error = None;
    queue.retry(retry).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !queue
            .transfers()
            .iter()
            .any(|r| r.id == retry && r.status == TransferStatus::Completed)
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        std::fs::read(retry_dir.path().join("test.png")).unwrap(),
        bytes
    );
    for host in [
        HostRef::Local,
        HostRef::Saved(tauminus_domain::HostId::parse("test").unwrap()),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let project = ProjectScope { host, ..scope() };
        let id = queue
            .download_project(files.clone(), project.clone(), "test.png", dir.path())
            .unwrap();
        let private = queue
            .download_project(files.clone(), project, "id_ed25519", dir.path())
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let rows = queue.transfers();
                if rows
                    .iter()
                    .any(|r| r.id == id && r.status == TransferStatus::Completed)
                    && rows
                        .iter()
                        .any(|r| r.id == private && r.status == TransferStatus::Failed)
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(std::fs::read(dir.path().join("test.png")).unwrap(), bytes);
        assert!(!dir.path().join("id_ed25519").exists());
    }
}

#[tokio::test]
async fn size_boundaries_10mb_10mb_plus_1_and_over_100mb() {
    let edit_limit = usize::try_from(MAX_EDIT_BYTES).unwrap();
    let (fs, state) = FakeFs::new();
    {
        let mut s = state.lock().unwrap();
        s.entries
            .insert("/srv/project".into(), (EntryKind::Dir, Vec::new(), None));
        s.entries.insert(
            "/srv/project/exact10.txt".into(),
            (EntryKind::File, vec![b'a'; edit_limit], Some(0o644)),
        );

        s.entries.insert(
            "/srv/project/over10.txt".into(),
            (EntryKind::File, vec![b'b'; edit_limit + 1], Some(0o644)),
        );
        s.entries.get_mut("/srv/project/over10.txt").unwrap().1[edit_limit] = b'z';

        s.entries.insert(
            "/srv/project/over100.txt".into(),
            (EntryKind::File, b"huge\n".to_vec(), Some(0o644)),
        );
        s.reported_size
            .insert("/srv/project/over100.txt".into(), MAX_READ_ONLY_BYTES + 1);
    }
    let pf = ProjectFiles::new(Arc::new(FakeHostFs(fs)), Arc::new(TestCodec));

    let ReadOutcome::Text { bytes, .. } = pf.read(&scope(), "exact10.txt", None).await.unwrap()
    else {
        panic!("expected the full editable file");
    };
    assert_eq!(bytes.len(), edit_limit);
    assert!(bytes.iter().all(|&byte| byte == b'a'));
    assert!(matches!(
        pf.read(&scope(), "over10.txt", None).await.unwrap(),
        ReadOutcome::ReadOnlyRange { .. }
    ));
    let range = pf
        .read_range(&scope(), "over10.txt", MAX_EDIT_BYTES - 8, 16)
        .await
        .unwrap();
    assert_eq!(range.bytes, b"bbbbbbbbz");
    assert!(range.eof);
    assert!(matches!(
        pf.read(&scope(), "over100.txt", None).await.unwrap(),
        ReadOutcome::MetadataOnly {
            reason: MetadataReason::TooLarge,
            ..
        }
    ));
}

#[tokio::test]
async fn write_stages_first_and_cleans_up_on_cannot_replace_or_failure() {
    let (fs, state) = FakeFs::new();
    {
        let mut s = state.lock().unwrap();
        s.entries
            .insert("/srv/project".into(), (EntryKind::Dir, Vec::new(), None));
        s.entries.insert(
            "/srv/project/app.rs".into(),
            (EntryKind::File, b"original".to_vec(), Some(0o644)),
        );
    }
    let pf = ProjectFiles::new(Arc::new(FakeHostFs(Arc::clone(&fs))), Arc::new(TestCodec));

    // 1. Happy path: staged write precedes atomic publication.
    pf.write(
        &scope(),
        "app.rs",
        "updated",
        WriteOptions {
            line_ending: LineEnding::Lf,
            ..WriteOptions::default()
        },
    )
    .await
    .unwrap();
    {
        let s = state.lock().unwrap();
        assert_eq!(s.ops.len(), 4);
        assert_eq!(s.ops[0], "open_read:/srv/project/app.rs");
        assert!(s.ops[1].starts_with("write_staged:/srv/project/.app.rs.tauminus-save-"));
        assert_eq!(s.ops[2], "open_read:/srv/project/app.rs");
        assert!(s.ops[3].starts_with("publish_replace:/srv/project/.app.rs.tauminus-save-"));
        assert_eq!(s.entries["/srv/project/app.rs"].1, b"updated");
    }

    // 2. Transport without rename-over returns CannotReplace, leaves original, removes staged.
    state.lock().unwrap().forbid_replace = true;
    let err = pf
        .write(&scope(), "app.rs", "blocked", WriteOptions::default())
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        ProjectFilesError::Fs(FsError::CannotReplace { .. })
    ));
    {
        let s = state.lock().unwrap();
        assert_eq!(s.entries["/srv/project/app.rs"].1, b"updated");
        assert!(
            !s.entries.keys().any(|k| k.contains(".tauminus-save-")),
            "staged file must be removed on CannotReplace"
        );
    }

    // 3. Failed rename keeps original and removes staged file.
    {
        let mut s = state.lock().unwrap();
        s.forbid_replace = false;
        s.fail_rename = true;
    }
    assert!(
        pf.write(&scope(), "app.rs", "broken", WriteOptions::default())
            .await
            .is_err()
    );
    {
        let s = state.lock().unwrap();
        assert_eq!(s.entries["/srv/project/app.rs"].1, b"updated");
        assert!(!s.entries.keys().any(|k| k.contains(".tauminus-save-")));
    }
}

#[tokio::test]
async fn symlink_escape_is_refused() {
    let (fs, state) = FakeFs::new();
    {
        let mut s = state.lock().unwrap();
        s.entries
            .insert("/srv/project".into(), (EntryKind::Dir, Vec::new(), None));
        s.entries.insert(
            "/etc/passwd".into(),
            (EntryKind::File, b"root:x:0:0".to_vec(), Some(0o644)),
        );
        s.symlinks
            .insert("/srv/project/escape".into(), "/etc/passwd".into());
    }
    let pf = ProjectFiles::new(Arc::new(FakeHostFs(fs)), Arc::new(TestCodec));
    assert!(matches!(
        pf.read(&scope(), "escape", None).await,
        Err(ProjectFilesError::EscapesRoot)
    ));
    assert!(matches!(
        pf.write(&scope(), "escape", "pwn", WriteOptions::default())
            .await,
        Err(ProjectFilesError::EscapesRoot)
    ));
}

#[tokio::test]
async fn ranges_use_the_full_content_policy() {
    let (fs, state) = FakeFs::new();
    {
        let mut s = state.lock().unwrap();
        s.entries
            .insert("/srv/project".into(), (EntryKind::Dir, Vec::new(), None));
        s.entries.insert(
            "/srv/project/document.txt".into(),
            (
                EntryKind::File,
                b"-----BEGIN OPENSSH PRIVATE KEY-----\nplaceholder\n".to_vec(),
                None,
            ),
        );
        let mut late_nul = vec![b'x'; BINARY_WINDOW + 16];
        late_nul[BINARY_WINDOW + 8] = 0;
        s.entries.insert(
            "/srv/project/late-nul.txt".into(),
            (EntryKind::File, late_nul, None),
        );
    }
    let pf = ProjectFiles::new(Arc::new(FakeHostFs(fs)), Arc::new(TestCodec));
    assert_eq!(
        pf.read_range(&scope(), "document.txt", 0, 10).await,
        Err(ProjectFilesError::PrivateKey)
    );
    assert_eq!(
        pf.read_range(&scope(), "late-nul.txt", 0, 10).await,
        Err(ProjectFilesError::BinaryFile)
    );
}

#[tokio::test]
async fn editor_save_through_link_preserves_link_and_referent_mode() {
    let (fs, state) = FakeFs::new();
    {
        let mut s = state.lock().unwrap();
        s.entries
            .insert("/srv/project".into(), (EntryKind::Dir, Vec::new(), None));
        s.entries.insert(
            "/srv/project/sub".into(),
            (EntryKind::Dir, Vec::new(), None),
        );
        s.entries.insert(
            "/srv/project/sub/original.txt".into(),
            (EntryKind::File, b"old".to_vec(), Some(0o640)),
        );
        s.symlinks.insert(
            "/srv/project/edit.txt".into(),
            "/srv/project/sub/original.txt".into(),
        );
    }
    let pf = ProjectFiles::new(Arc::new(FakeHostFs(fs.clone())), Arc::new(TestCodec));
    pf.write(&scope(), "edit.txt", "new", WriteOptions::default())
        .await
        .unwrap();
    assert_eq!(
        fs.lstat("/srv/project/edit.txt").await.unwrap().entry.kind,
        EntryKind::Link
    );
    let s = state.lock().unwrap();
    let (_, bytes, mode) = &s.entries["/srv/project/sub/original.txt"];
    assert_eq!(bytes, b"new");
    assert_eq!(*mode, Some(0o640));
    assert!(
        s.ops[1].starts_with("write_staged:/srv/project/sub/"),
        "{:?}",
        s.ops
    );
}

#[tokio::test]
async fn read_range_rejects_non_regular_file_before_opening() {
    let (fs, state) = FakeFs::new();
    {
        let mut s = state.lock().unwrap();
        s.entries
            .insert("/srv/project".into(), (EntryKind::Dir, Vec::new(), None));
        s.entries.insert(
            "/srv/project/pipe".into(),
            (EntryKind::Other, Vec::new(), None),
        );
    }
    let pf = ProjectFiles::new(Arc::new(FakeHostFs(fs)), Arc::new(TestCodec));
    let err = pf.read_range(&scope(), "pipe", 0, 16).await.unwrap_err();
    assert!(matches!(err, ProjectFilesError::Fs(FsError::NotAFile(_))));
    let ops = &state.lock().unwrap().ops;
    assert!(
        !ops.iter().any(|op| op.starts_with("open_read:")),
        "non-regular file must not be opened before type check: {ops:?}"
    );
}

#[tokio::test]
async fn cross_device_move_refuses_without_modifying_source_or_destination() {
    let (fs, state) = FakeFs::new();
    {
        let mut s = state.lock().unwrap();
        s.entries
            .insert("/srv/project".into(), (EntryKind::Dir, Vec::new(), None));
        s.entries.insert(
            "/srv/project/src.txt".into(),
            (EntryKind::File, b"source-bytes".to_vec(), Some(0o644)),
        );
        s.entries.insert(
            "/srv/project/dst.txt".into(),
            (EntryKind::File, b"existing-dest".to_vec(), Some(0o644)),
        );
        s.cross_device_rename = true;
    }
    let pf = ProjectFiles::new(Arc::new(FakeHostFs(fs)), Arc::new(TestCodec));
    let err = pf
        .rename(&scope(), "src.txt", "dst.txt", true)
        .await
        .unwrap_err();
    assert!(matches!(err, ProjectFilesError::Fs(FsError::CrossDevice)));
    let s = state.lock().unwrap();
    assert_eq!(s.entries["/srv/project/src.txt"].1, b"source-bytes");
    assert_eq!(s.entries["/srv/project/dst.txt"].1, b"existing-dest");
    assert!(
        !s.entries.keys().any(|k| k.contains(".tauminus-save-")),
        "no staged copy should be created when refusing cross-device move"
    );
}

#[tokio::test]
async fn publication_refuses_destination_changes_during_staging() {
    for (copy, initial_link) in [(true, false), (false, false), (true, true)] {
        let (fs, state) = FakeFs::new();
        let target = "/srv/project/target.txt";
        {
            let mut s = state.lock().unwrap();
            s.entries
                .insert("/srv/project".into(), (EntryKind::Dir, Vec::new(), None));
            s.entries.insert(
                "/srv/project/source.txt".into(),
                (EntryKind::File, b"source".to_vec(), Some(0o644)),
            );
            if initial_link {
                s.symlinks
                    .insert(target.into(), "/srv/project/source.txt".into());
            } else {
                s.entries.insert(
                    target.into(),
                    (EntryKind::File, b"original".to_vec(), Some(0o644)),
                );
            }
            s.tighten_on_stage = Some(target.into());
        }
        let pf = ProjectFiles::new(Arc::new(FakeHostFs(fs)), Arc::new(TestCodec));
        let result = if copy {
            pf.copy(&scope(), "source.txt", "target.txt", true)
                .await
                .map(drop)
        } else {
            pf.write(&scope(), "target.txt", "edited", WriteOptions::default())
                .await
                .map(drop)
        };
        assert!(
            matches!(
                result,
                Err(ProjectFilesError::Fs(FsError::CannotReplace { .. }))
            ),
            "{result:?}"
        );
        let s = state.lock().unwrap();
        assert_eq!(
            s.entries[target],
            (EntryKind::File, b"original".to_vec(), Some(0o600))
        );
        assert!(
            s.entries
                .keys()
                .all(|path| !path.contains(".tauminus-save-"))
        );
    }
}

#[tokio::test]
async fn copy_tree_preserves_structure_and_counts_files() {
    let (fs, state) = FakeFs::new();
    state
        .lock()
        .unwrap()
        .entries
        .insert("/srv/project".into(), (EntryKind::Dir, Vec::new(), None));
    let pf = ProjectFiles::new(Arc::new(FakeHostFs(fs)), Arc::new(TestCodec));
    let scope = scope();
    for path in ["src", "src/child", "src/empty"] {
        pf.create(&scope, path, CreateKind::Dir).await.unwrap();
    }
    for path in ["src/a", "src/child/b"] {
        pf.create(&scope, path, CreateKind::File).await.unwrap();
    }
    assert!(
        pf.copy_tree(&scope, "src", "src/child/mirror", false)
            .await
            .is_err()
    );
    assert_eq!(pf.copy_tree(&scope, "src", "dst", false).await.unwrap(), 2);
    assert_eq!(
        pf.stat(&scope, "dst/empty").await.unwrap().kind,
        EntryKind::Dir
    );
    assert_eq!(
        pf.stat(&scope, "dst/child/b").await.unwrap().kind,
        EntryKind::File
    );
    state.lock().unwrap().entries.insert(
        "/srv/project/src/zz-special".into(),
        (EntryKind::Other, Vec::new(), None),
    );
    let failure = pf
        .copy_tree(&scope, "src", "partial", false)
        .await
        .unwrap_err();
    assert!(failure.to_string().contains("copied 1 files to partial"));
    assert!(failure.to_string().contains("src/zz-special"));
    assert!(pf.stat(&scope, "partial/a").await.is_ok());
    assert!(matches!(
        pf.copy_tree(&scope, "src", "dst", true).await,
        Err(ProjectFilesError::IsADirectory)
    ));
}

/// A project with `app.rs` holding `text`, and its use case.
fn saving_project(text: &[u8]) -> (ProjectFiles, Arc<Mutex<FakeFsState>>) {
    let (fs, state) = FakeFs::new();
    {
        let mut s = state.lock().unwrap();
        s.entries
            .insert("/srv/project".into(), (EntryKind::Dir, Vec::new(), None));
        s.entries.insert(
            "/srv/project/app.rs".into(),
            (EntryKind::File, text.to_vec(), Some(0o644)),
        );
    }
    let pf = ProjectFiles::new(Arc::new(FakeHostFs(Arc::clone(&fs))), Arc::new(TestCodec));
    (pf, state)
}

/// What the fake reports for `text`: its size, the fake's fixed time and its hash.
fn identity(text: &[u8]) -> Baseline {
    Baseline {
        size: text.len() as u64,
        modified: Some(1_700_000_000),
        sha256: sha256_hex(text),
    }
}

fn staged_left(state: &Mutex<FakeFsState>) -> bool {
    state
        .lock()
        .unwrap()
        .entries
        .keys()
        .any(|k| k.contains(".tauminus-save-"))
}

#[tokio::test]
async fn a_save_checks_the_baseline_and_a_same_size_same_time_edit_is_caught_by_its_hash() {
    let (pf, state) = saving_project(b"original");
    let expected = Expected::Baseline(identity(b"original"));
    let saved = pf
        .save(
            &scope(),
            "app.rs",
            "updated",
            WriteOptions::default(),
            &expected,
            None,
        )
        .await
        .unwrap();
    assert_eq!(saved.sha256, sha256_hex(b"updated"));
    assert_eq!(
        state.lock().unwrap().entries["/srv/project/app.rs"].1,
        b"updated"
    );

    // Another tool writes the same number of bytes within the same second.
    state
        .lock()
        .unwrap()
        .entries
        .get_mut("/srv/project/app.rs")
        .unwrap()
        .1 = b"UPDATED".to_vec();
    state.lock().unwrap().ops.clear();
    let next = Expected::Baseline(Baseline {
        size: saved.bytes_written,
        modified: saved.entry.modified,
        sha256: saved.sha256,
    });
    let err = pf
        .save(
            &scope(),
            "app.rs",
            "mine",
            WriteOptions::default(),
            &next,
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(
        err,
        ProjectFilesError::Conflict {
            observed: identity(b"UPDATED")
        }
    );
    {
        let s = state.lock().unwrap();
        assert_eq!(s.entries["/srv/project/app.rs"].1, b"UPDATED");
        assert!(
            !s.ops.iter().any(|op| op.starts_with("write_staged:")),
            "a conflict found before staging writes nothing: {:?}",
            s.ops
        );
    }

    // Overwrite approves what the conflict observed, and the save goes through.
    let approved = Expected::Baseline(identity(b"UPDATED"));
    pf.save(
        &scope(),
        "app.rs",
        "mine",
        WriteOptions::default(),
        &approved,
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        state.lock().unwrap().entries["/srv/project/app.rs"].1,
        b"mine"
    );
}

#[tokio::test]
async fn a_change_while_the_save_stages_is_a_conflict_and_the_staged_file_goes() {
    let (pf, state) = saving_project(b"original");
    state.lock().unwrap().contents_on_stage =
        Some(("/srv/project/app.rs".into(), b"ORIGINAL".to_vec()));
    let err = pf
        .save(
            &scope(),
            "app.rs",
            "updated",
            WriteOptions::default(),
            &Expected::Baseline(identity(b"original")),
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(
        err,
        ProjectFilesError::Conflict {
            observed: identity(b"ORIGINAL")
        }
    );
    assert_eq!(
        state.lock().unwrap().entries["/srv/project/app.rs"].1,
        b"ORIGINAL"
    );
    assert!(!staged_left(&state), "the staged file is removed");
}

#[tokio::test]
async fn a_gone_file_is_recreated_only_when_asked() {
    let (pf, state) = saving_project(b"original");
    state.lock().unwrap().entries.remove("/srv/project/app.rs");
    let err = pf
        .save(
            &scope(),
            "app.rs",
            "kept",
            WriteOptions::default(),
            &Expected::Baseline(identity(b"original")),
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(err, ProjectFilesError::Gone);
    assert!(
        !state
            .lock()
            .unwrap()
            .entries
            .contains_key("/srv/project/app.rs")
    );
    assert!(!staged_left(&state));

    // Recreate expects nothing there.
    pf.save(
        &scope(),
        "app.rs",
        "kept",
        WriteOptions::default(),
        &Expected::Missing,
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        state.lock().unwrap().entries["/srv/project/app.rs"].1,
        b"kept"
    );

    // A file that came back meanwhile is a conflict, not replaced.
    let err = pf
        .save(
            &scope(),
            "app.rs",
            "again",
            WriteOptions::default(),
            &Expected::Missing,
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(
        err,
        ProjectFilesError::Conflict {
            observed: identity(b"kept")
        }
    );
    assert_eq!(
        state.lock().unwrap().entries["/srv/project/app.rs"].1,
        b"kept"
    );
}

/// Answers each check in turn and counts the calls.
struct ScriptedGate {
    answers: Mutex<Vec<Result<(), String>>>,
    calls: Mutex<usize>,
    /// The last word, and how many times it was asked.
    last_word: Result<(), String>,
    admissions: Arc<Mutex<usize>>,
}

impl ScriptedGate {
    fn new(answers: Vec<Result<(), String>>) -> Self {
        Self {
            answers: Mutex::new(answers.into_iter().rev().collect()),
            calls: Mutex::new(0),
            last_word: Ok(()),
            admissions: Arc::new(Mutex::new(0)),
        }
    }

    fn refusing_the_last_word(mut self, reason: &str) -> Self {
        self.last_word = Err(reason.into());
        self
    }
}

impl SaveGate for ScriptedGate {
    fn check(&self) -> BoxFuture<'_, Result<(), String>> {
        *self.calls.lock().unwrap() += 1;
        let answer = self.answers.lock().unwrap().pop().unwrap_or(Ok(()));
        Box::pin(async move { answer })
    }

    fn admission(&self) -> Admission {
        let (word, asked) = (self.last_word.clone(), Arc::clone(&self.admissions));
        Box::new(move || {
            *asked.lock().unwrap() += 1;
            word
        })
    }
}

/// A host turned guarded while the save reads `app.rs` again, once the file
/// is staged: from that read on, the last word refuses. Its `check` always
/// passes, as a slow policy read does before the last read.
struct GuardedOnReread(Arc<Mutex<FakeFsState>>);

impl SaveGate for GuardedOnReread {
    fn check(&self) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }

    fn admission(&self) -> Admission {
        let state = Arc::clone(&self.0);
        Box::new(move || {
            let reread = state
                .lock()
                .unwrap()
                .ops
                .iter()
                .skip_while(|op| !op.starts_with("write_staged:"))
                .any(|op| op.as_str() == "open_read:/srv/project/app.rs");
            if reread {
                Err("guarded".into())
            } else {
                Ok(())
            }
        })
    }
}

/// Records where the gate is asked among the host's operations.
struct RecordingGate(Arc<Mutex<FakeFsState>>);

impl SaveGate for RecordingGate {
    fn check(&self) -> BoxFuture<'_, Result<(), String>> {
        self.0.lock().unwrap().ops.push("gate:check".into());
        Box::pin(async { Ok(()) })
    }

    fn admission(&self) -> Admission {
        let state = Arc::clone(&self.0);
        Box::new(move || {
            state.lock().unwrap().ops.push("gate:admit".into());
            Ok(())
        })
    }
}

#[tokio::test]
async fn an_automatic_save_awaits_the_gate_before_its_last_read_and_asks_for_the_last_word_at_the_rename()
 {
    let (pf, state) = saving_project(b"original");
    let gate = RecordingGate(Arc::clone(&state));
    pf.save(
        &scope(),
        "app.rs",
        "auto",
        WriteOptions::default(),
        &Expected::Baseline(identity(b"original")),
        Some(&gate),
    )
    .await
    .unwrap();
    let ops = state.lock().unwrap().ops.clone();
    let position = |what: &dyn Fn(&String) -> bool| ops.iter().position(what).unwrap();
    let last_check = ops.iter().rposition(|op| op == "gate:check").unwrap();
    let last_read = ops
        .iter()
        .rposition(|op| op == "open_read:/srv/project/app.rs")
        .unwrap();
    let admit = position(&|op| op == "gate:admit");
    let rename = position(&|op| op.starts_with("publish_replace:"));
    assert!(
        last_check < last_read,
        "the policy is read before the file is, so no wait follows the last hash: {ops:?}"
    );
    assert_eq!(
        admit + 1,
        rename,
        "nothing stands between the last word and the rename: {ops:?}"
    );
}

#[tokio::test]
async fn an_automatic_save_asks_for_its_last_word_after_its_last_read_so_a_guard_turned_on_then_stops_it()
 {
    let (pf, state) = saving_project(b"original");
    let gate = GuardedOnReread(Arc::clone(&state));
    let err = pf
        .save(
            &scope(),
            "app.rs",
            "auto",
            WriteOptions::default(),
            &Expected::Baseline(identity(b"original")),
            Some(&gate),
        )
        .await
        .unwrap_err();
    assert_eq!(err, ProjectFilesError::NotEligible("guarded".into()));
    {
        let s = state.lock().unwrap();
        assert_eq!(s.entries["/srv/project/app.rs"].1, b"original");
        assert!(!s.ops.iter().any(|op| op.starts_with("publish_replace:")));
    }
    assert!(!staged_left(&state));
}

#[tokio::test]
async fn an_automatic_save_stops_when_the_gate_refuses_before_it_starts_or_before_the_rename() {
    let (pf, state) = saving_project(b"original");
    let expected = Expected::Baseline(identity(b"original"));

    // Refused before it starts: nothing on the host is touched.
    let gate = ScriptedGate::new(vec![Err("guarded".into())]);
    let err = pf
        .save(
            &scope(),
            "app.rs",
            "auto",
            WriteOptions::default(),
            &expected,
            Some(&gate),
        )
        .await
        .unwrap_err();
    assert_eq!(err, ProjectFilesError::NotEligible("guarded".into()));
    assert!(state.lock().unwrap().ops.is_empty(), "no I/O on the host");

    // The host turns guarded while the file is staged: the rename never runs.
    let gate = ScriptedGate::new(vec![Ok(()), Err("policy changed".into())]);
    let err = pf
        .save(
            &scope(),
            "app.rs",
            "auto",
            WriteOptions::default(),
            &expected,
            Some(&gate),
        )
        .await
        .unwrap_err();
    assert_eq!(err, ProjectFilesError::NotEligible("policy changed".into()));
    assert_eq!(*gate.calls.lock().unwrap(), 2);
    assert_eq!(*gate.admissions.lock().unwrap(), 0);
    {
        let s = state.lock().unwrap();
        assert_eq!(s.entries["/srv/project/app.rs"].1, b"original");
        assert!(!s.ops.iter().any(|op| op.starts_with("publish_replace:")));
    }
    assert!(!staged_left(&state));

    // Both checks pass, and the host turns guarded right before the rename:
    // the stage's own last word stops it, and removes its file.
    let gate = ScriptedGate::new(vec![]).refusing_the_last_word("guarded at the rename");
    let err = pf
        .save(
            &scope(),
            "app.rs",
            "auto",
            WriteOptions::default(),
            &expected,
            Some(&gate),
        )
        .await
        .unwrap_err();
    assert_eq!(
        err,
        ProjectFilesError::NotEligible("guarded at the rename".into())
    );
    assert_eq!(*gate.admissions.lock().unwrap(), 1);
    {
        let s = state.lock().unwrap();
        assert_eq!(s.entries["/srv/project/app.rs"].1, b"original");
        assert!(!s.ops.iter().any(|op| op.starts_with("publish_replace:")));
    }
    assert!(!staged_left(&state));

    // Both checks and the last word pass: saved.
    let gate = ScriptedGate::new(vec![]);
    pf.save(
        &scope(),
        "app.rs",
        "auto",
        WriteOptions::default(),
        &expected,
        Some(&gate),
    )
    .await
    .unwrap();
    assert_eq!(*gate.calls.lock().unwrap(), 2);
    assert_eq!(*gate.admissions.lock().unwrap(), 1);
    assert_eq!(
        state.lock().unwrap().entries["/srv/project/app.rs"].1,
        b"auto"
    );
}

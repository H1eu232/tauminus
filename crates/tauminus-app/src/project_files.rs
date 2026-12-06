// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Project file operations over a unified host filesystem port (ADR 0041,
//! ADR 0010, spec 11).
//!
//! One use case serves both This computer (`LocalProjectFs`) and saved SSH
//! hosts (`SftpProjectFs`). Every path is confined inside the project's
//! canonical root before any I/O; file tree operations include create, rename,
//! move and copy, and deliberately expose no delete operation (`11-R4`).

use std::collections::hash_map::RandomState;
use std::hash::BuildHasher as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use sha2::{Digest, Sha256};
use tauminus_domain::project_files::{
    BINARY_WINDOW, EntryNameError, FileEncoding, LineEnding, MAX_EDIT_BYTES, MAX_READ_ONLY_BYTES,
    RANGE_BYTES, SizeClass, classify_size, compare_entries, detect_and_normalize_line_endings,
    is_binary_prefix, is_binary_whole, is_private_key, preserve_mode, resolve_lexical,
    restore_line_endings, sanitize_display_name, staged_file_name, validate_entry_name,
};
use tauminus_domain::{HostPath, HostRef, OsFamily, PathError};
use thiserror::Error;
use zeroize::Zeroize as _;

use crate::ports::{
    Admission, BoxFuture, EntryKind, FileCodec, FsError, FsStat, HostFs, ProjectFs,
    ProjectReadHandle, ProjectStage, PublishTarget, RemoteEntry,
};

/// Identifies the project root and host that confines a file operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectScope {
    pub host: HostRef,
    pub root: HostPath,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ProjectFilesError {
    #[error("path escapes the project root")]
    EscapesRoot,
    #[error("invalid path: {0}")]
    InvalidPath(#[from] PathError),
    #[error("invalid name: {0}")]
    InvalidName(#[from] EntryNameError),
    #[error("encoding error: {0}")]
    Encoding(String),
    #[error("file exceeds the 10 MiB editing limit")]
    TooLargeToEdit,
    #[error("file exceeds the 100 MiB reading limit")]
    TooLargeToRead,
    #[error("cannot open a private key in the editor")]
    PrivateKey,
    #[error("cannot read binary file as text")]
    BinaryFile,
    #[error("cannot replace a directory or merge into an existing directory")]
    IsADirectory,
    /// The file differs from the baseline the save expected: it changed on
    /// the host since it was opened or last saved (ADR 0041, Conflicts).
    #[error("the file changed on the host since it was opened or last saved")]
    Conflict { observed: Baseline },
    /// The save expected the file, and nothing is at its path: Recreate or
    /// Save as, never a silent recreation (ADR 0041, Recreate).
    #[error("the file is gone from the host")]
    Gone,
    /// The host does not allow this automatic save, or its policy could not
    /// be read (ADR 0041, steps 2 and 5).
    #[error("{0}")]
    NotEligible(String),
    #[error(transparent)]
    Fs(FsError),
    #[error("{primary}; staged file may remain at {staged_path}: {cleanup}")]
    CleanupFailed {
        #[source]
        primary: Box<Self>,
        staged_path: String,
        cleanup: FsError,
    },
}

impl From<FsError> for ProjectFilesError {
    fn from(error: FsError) -> Self {
        match error {
            FsError::EscapesRoot => Self::EscapesRoot,
            error => Self::Fs(error),
        }
    }
}

/// One directory entry prepared for the view.
///
/// `display_name` is sanitized of control and bidi characters; `raw_name` is
/// the exact host component used only to address entries on that host (never
/// as a local path component without `tauminus_domain::local_name`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsEntry {
    pub raw_name: String,
    pub display_name: String,
    pub kind: EntryKind,
    pub size: u64,
    pub modified: Option<u64>,
    pub mode: Option<u32>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub owner: Option<String>,
    pub group: Option<String>,
    pub size_class: Option<SizeClass>,
}

impl FsEntry {
    fn from_remote(entry: RemoteEntry) -> Self {
        let display_name = sanitize_display_name(&entry.name);
        let size_class = (entry.kind == EntryKind::File).then(|| classify_size(entry.size));
        Self {
            raw_name: entry.name,
            display_name,
            kind: entry.kind,
            size: entry.size,
            modified: entry.modified,
            mode: entry.mode,
            uid: entry.uid,
            gid: entry.gid,
            owner: entry.owner,
            group: entry.group,
            size_class,
        }
    }
}

/// Directory listing confined to a project root, sorted folders-first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectListing {
    pub path: String,
    pub entries: Vec<FsEntry>,
}

/// Why a file returned metadata only instead of text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetadataReason {
    TooLarge,
    Binary,
    PrivateKey,
    NotRegularFile,
}

/// Result of [`ProjectFiles::read`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadOutcome {
    /// A bounded raster image, identified from its signature after the private-key check.
    Image {
        entry: FsEntry,
        mime: &'static str,
        bytes: Vec<u8>,
    },
    /// Editable text up to 10 MiB, normalized to LF for the editor.
    Text {
        entry: FsEntry,
        /// UTF-8 bytes of the LF-normalized text, sent over a raw IPC Channel.
        bytes: Vec<u8>,
        encoding: FileEncoding,
        bom: bool,
        line_ending: LineEnding,
        mixed_line_endings: bool,
        /// SHA-256 hex digest of the raw bytes as stored on the host.
        sha256: String,
    },
    /// Over 10 MiB and up to 100 MiB: open read-only by 1 MiB ranges.
    ReadOnlyRange {
        entry: FsEntry,
        range_size: u64,
        encoding: FileEncoding,
        encoding_provisional: bool,
        bom: RangeBom,
    },
    /// Over 100 MiB, binary, private key, or non-regular file: metadata only.
    MetadataOnly {
        entry: FsEntry,
        reason: MetadataReason,
    },
}

/// Result of [`ProjectFiles::read_range`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RangeOutcome {
    pub bom: RangeBom,
    pub entry: FsEntry,
    pub offset: u64,
    pub bytes: Vec<u8>,
    pub eof: bool,
}

/// Options for [`ProjectFiles::write`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteOptions {
    pub encoding: FileEncoding,
    pub bom: bool,
    pub line_ending: LineEnding,
    /// `true` replaces an existing target atomically (or returns
    /// `FsError::CannotReplace`); `false` refuses to overwrite (Save as).
    pub replace: bool,
}

impl Default for WriteOptions {
    fn default() -> Self {
        Self {
            encoding: FileEncoding::Utf8,
            bom: false,
            line_ending: LineEnding::Lf,
            replace: true,
        }
    }
}

/// Result of [`ProjectFiles::write`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteOutcome {
    pub entry: FsEntry,
    pub sha256: String,
    pub bytes_written: u64,
}

/// What a save compares the file with before replacing it (ADR 0041,
/// Conflicts): its size, modification time and SHA-256 as of the open, the
/// last confirmed save, or what Overwrite approved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Baseline {
    pub size: u64,
    /// Seconds since the epoch; unknown when the host did not say.
    pub modified: Option<u64>,
    pub sha256: String,
}

impl Baseline {
    /// Same size and hash, and the same time where both sides know it.
    fn matches(&self, other: &Self) -> bool {
        self.size == other.size
            && self.sha256 == other.sha256
            && (self.modified.is_none()
                || other.modified.is_none()
                || self.modified == other.modified)
    }
}

/// What a save expects to find at its path.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Expected {
    /// No check: the file tree's writes and `fs_write`.
    #[default]
    Anything,
    /// A file whose contents still match the baseline. A missing file is
    /// [`ProjectFilesError::Gone`]; a different one is a conflict.
    Baseline(Baseline),
    /// Nothing, for Recreate. A file found there is a conflict.
    Missing,
}

/// Decides whether an automatic save may go on, in two parts.
///
/// [`check`](Self::check) reads the host's policy, which may take a while:
/// it is called before any I/O on the host (step 2) and again before the
/// file is read for its last baseline (step 5), and the second call also
/// refuses when the policy changed since the first.
///
/// [`admission`](Self::admission) is the last word, asked by the stage right
/// before it sends the rename with nothing awaited between: it refuses when
/// the policy has changed since the last `check` began. Nothing slow stands
/// between the last baseline and the rename but the stage's own checks.
pub trait SaveGate: Send + Sync {
    fn check(&self) -> BoxFuture<'_, Result<(), String>>;
    /// The last word for the save that the latest `check` let on.
    fn admission(&self) -> Admission;
}

/// Kind of entry to create in [`ProjectFiles::create`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreateKind {
    File,
    Dir,
}

/// Unified project file use case for local and remote hosts.
pub struct ProjectFiles {
    hosts: Arc<dyn HostFs>,
    codec: Arc<dyn FileCodec>,
    nonce: AtomicU64,
}

impl std::fmt::Debug for ProjectFiles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProjectFiles").finish_non_exhaustive()
    }
}

/// A separate capability for passive readers; writes are not exposed by its IPC consumer.
struct LiveFiles(Arc<dyn HostFs>);
impl HostFs for LiveFiles {
    fn open<'a>(&'a self, host: &'a HostRef) -> BoxFuture<'a, Result<Arc<dyn ProjectFs>, FsError>> {
        self.0.open_live(host)
    }
}

impl ProjectFiles {
    #[must_use]
    pub fn new(hosts: Arc<dyn HostFs>, codec: Arc<dyn FileCodec>) -> Self {
        Self {
            hosts,
            codec,
            nonce: AtomicU64::new(0),
        }
    }

    /// Passive Inspector reads cannot authenticate or create a saved-host connection.
    #[must_use]
    pub fn live_only(&self) -> Self {
        Self::new(
            Arc::new(LiveFiles(Arc::clone(&self.hosts))),
            Arc::clone(&self.codec),
        )
    }

    /// A local Reveal selects the entry itself (including a symlink), after
    /// verifying its parent through the anchored project capability. Never follows
    /// the final component and never returns a remote path for the OS opener.
    pub async fn reveal_path(
        &self,
        scope: &ProjectScope,
        path: &str,
    ) -> Result<HostPath, ProjectFilesError> {
        if scope.host != HostRef::Local {
            return Err(FsError::Unsupported("Reveal works on This computer only".into()).into());
        }
        let fs = self.open_root(scope).await?;
        let (root, lexical) = prepare_root_and_lexical(fs.as_ref(), &scope.root, path).await?;
        if lexical == root {
            fs.lstat(root.as_str()).await?;
            return Ok(root);
        }
        let (parent, name) = split_parent_and_name(&lexical)?;
        let parent = parse_host_path(fs.family(), &fs.canonicalize(&parent).await?)?;
        if !parent.within(&root) {
            return Err(ProjectFilesError::EscapesRoot);
        }
        let path = parse_host_path(fs.family(), &join_child(&parent, name))?;
        fs.lstat(path.as_str()).await?;
        Ok(path)
    }

    /// Explicit link activation resolves only a target inside the anchored project.
    /// Returning its canonical relative path lets the tree reveal the real directory
    /// rather than recursively expanding aliases (and therefore symlink loops).
    pub async fn link_target(
        &self,
        scope: &ProjectScope,
        path: &str,
    ) -> Result<(String, bool), ProjectFilesError> {
        let fs = self.open_root(scope).await?;
        let (root, lexical) = prepare_root_and_lexical(fs.as_ref(), &scope.root, path).await?;
        let resolved = parse_host_path(fs.family(), &fs.canonicalize(lexical.as_str()).await?)?;
        if !resolved.within(&root) {
            return Err(ProjectFilesError::EscapesRoot);
        }
        let entry = fs.stat(resolved.as_str()).await?;
        let relative = resolved
            .as_str()
            .get(root.as_str().trim_end_matches('/').len()..)
            .ok_or(ProjectFilesError::EscapesRoot)?
            .trim_start_matches('/')
            .to_owned();
        Ok((relative, entry.entry.kind == EntryKind::Dir))
    }

    fn next_nonce(&self) -> u64 {
        RandomState::new().hash_one(self.nonce.fetch_add(1, Ordering::Relaxed))
    }

    async fn open_root(
        &self,
        scope: &ProjectScope,
    ) -> Result<Arc<dyn ProjectFs>, ProjectFilesError> {
        let fs = self.hosts.open(&scope.host).await?;
        Ok(fs.bind_root(scope.root.as_str()).await?)
    }

    /// Lists a folder inside the project root, sorted folders-first.
    pub async fn list(
        &self,
        scope: &ProjectScope,
        path: &str,
    ) -> Result<ProjectListing, ProjectFilesError> {
        let fs = self.open_root(scope).await?;
        let (_, resolved) = confine_existing(fs.as_ref(), &scope.root, path).await?;
        let mut entries: Vec<FsEntry> = fs
            .list(resolved.as_str())
            .await?
            .into_iter()
            .map(FsEntry::from_remote)
            .collect();
        entries.sort_by(|a, b| {
            compare_entries(
                a.kind == EntryKind::Dir,
                &a.display_name,
                b.kind == EntryKind::Dir,
                &b.display_name,
            )
        });
        Ok(ProjectListing {
            path: resolved.as_str().to_owned(),
            entries,
        })
    }

    /// Stats one path inside the project root (follows links; broken links
    /// inside the root return their own `lstat`).
    pub async fn stat(
        &self,
        scope: &ProjectScope,
        path: &str,
    ) -> Result<FsEntry, ProjectFilesError> {
        let fs = self.open_root(scope).await?;
        let (canonical_root, lexical) =
            prepare_root_and_lexical(fs.as_ref(), &scope.root, path).await?;
        match fs.canonicalize(lexical.as_str()).await {
            Ok(raw) => {
                let resolved = parse_host_path(fs.family(), &raw)?;
                if !resolved.within(&canonical_root) {
                    return Err(ProjectFilesError::EscapesRoot);
                }
                let stat = fs.stat(resolved.as_str()).await?;
                Ok(FsEntry::from_remote(stat.entry))
            }
            Err(FsError::NotFound(_)) => {
                // Broken symlink inside the project root: verify parent is inside root.
                let (parent, name) = split_parent_and_name(&lexical)?;
                let parent_canon = parse_host_path(fs.family(), &fs.canonicalize(&parent).await?)?;
                if !parent_canon.within(&canonical_root) {
                    return Err(ProjectFilesError::EscapesRoot);
                }
                let joined = join_child(&parent_canon, name);
                let lstat = fs.lstat(&joined).await?;
                Ok(FsEntry::from_remote(lstat.entry))
            }
            Err(err) => Err(err.into()),
        }
    }

    /// Backend-only exact bytes for a bounded comparison. One anchored handle
    /// prevents path replacements from redirecting reads; previews must classify
    /// the returned bytes before crossing IPC.
    /// The owner executable bit is unknown if absent or changed during the read.
    pub(crate) async fn comparison_snapshot(
        &self,
        scope: &ProjectScope,
        path: &str,
        max: usize,
        budget: &mut usize,
    ) -> Result<(Vec<u8>, Option<bool>), ProjectFilesError> {
        let fs = self.open_root(scope).await?;
        let (original, resolved) = confine_existing(fs.as_ref(), &scope.root, path).await?;
        if fs.lstat(original.as_str()).await?.entry.kind != EntryKind::File {
            return Err(FsError::NotAFile(path.into()).into());
        }
        let handle = fs.open_read(resolved.as_str()).await?;
        let result = async {
            let stat = handle.stat().await?;
            if stat.entry.kind != EntryKind::File {
                return Err(ProjectFilesError::Fs(FsError::NotAFile(path.into())));
            }
            let size = stat
                .known_size
                .ok_or_else(|| FsError::Io("Comparison size is unknown".into()))?;
            if size > u64::try_from(max).unwrap_or(u64::MAX) {
                return Err(ProjectFilesError::TooLargeToEdit);
            }
            let requested = usize::try_from(size).map_err(|_| ProjectFilesError::TooLargeToEdit)?;
            *budget = budget
                .checked_sub(requested)
                .ok_or(ProjectFilesError::TooLargeToEdit)?;
            let bytes = handle.read_at(0, size).await?;
            let after = handle.stat().await?;
            if after.known_size != Some(size) {
                return Err(ProjectFilesError::Fs(FsError::Io(
                    "File changed during comparison".into(),
                )));
            }
            if bytes.len() > max || u64::try_from(bytes.len()).unwrap_or(u64::MAX) != size {
                return Err(ProjectFilesError::Fs(FsError::Io(
                    "File changed during comparison".into(),
                )));
            }
            let executable = stat.entry.mode.map(|mode| mode & 0o100 != 0);
            let after_executable = after.entry.mode.map(|mode| mode & 0o100 != 0);
            Ok((bytes, executable.filter(|_| executable == after_executable)))
        }
        .await;
        let closed = handle.close().await;
        let bytes = result?;
        closed?;
        Ok(bytes)
    }

    /// Reads a file inside the project root according to ADR 0041's size,
    /// binary, private-key and encoding rules.
    pub async fn read(
        &self,
        scope: &ProjectScope,
        path: &str,
        forced_encoding: Option<FileEncoding>,
    ) -> Result<ReadOutcome, ProjectFilesError> {
        let fs = self.open_root(scope).await?;
        let (original, resolved) = confine_existing(fs.as_ref(), &scope.root, path).await?;
        let stat = fs.stat(resolved.as_str()).await?;
        if stat.entry.kind != EntryKind::File {
            return Ok(ReadOutcome::MetadataOnly {
                entry: FsEntry::from_remote(stat.entry),
                reason: MetadataReason::NotRegularFile,
            });
        }
        let handle = fs.open_read(resolved.as_str()).await?;
        let result = self
            .read_open(
                handle.as_ref(),
                original.file_name(),
                resolved.file_name(),
                forced_encoding,
            )
            .await;
        let closed = handle.close().await;
        result.and_then(|outcome| closed.map(|()| outcome).map_err(Into::into))
    }

    async fn read_open(
        &self,
        handle: &dyn ProjectReadHandle,
        original: Option<&str>,
        resolved: Option<&str>,
        forced_encoding: Option<FileEncoding>,
    ) -> Result<ReadOutcome, ProjectFilesError> {
        let (entry, content) = classify_open_file(handle, original, resolved).await?;
        let bytes = match content {
            OpenContent::Metadata(reason) => {
                return Ok(ReadOutcome::MetadataOnly { entry, reason });
            }
            OpenContent::Range(prefix) => {
                let (encoding, encoding_provisional) =
                    range_encoding(&prefix, prefix.len() as u64 == entry.size);
                return Ok(ReadOutcome::ReadOnlyRange {
                    bom: RangeBom::detect(&prefix),
                    encoding,
                    encoding_provisional,
                    entry,
                    range_size: RANGE_BYTES,
                });
            }
            OpenContent::Image(mime, bytes) => {
                return Ok(ReadOutcome::Image { entry, mime, bytes });
            }
            OpenContent::Editable(bytes) => bytes,
        };
        let sha256 = sha256_hex(&bytes);
        let decoded = self
            .codec
            .decode(&bytes, forced_encoding)
            .map_err(ProjectFilesError::Encoding)?;
        let (normalized, endings) = detect_and_normalize_line_endings(&decoded.text);
        Ok(ReadOutcome::Text {
            entry,
            bytes: normalized.into_bytes(),
            encoding: decoded.encoding,
            bom: decoded.bom,
            line_ending: endings.ending,
            mixed_line_endings: endings.mixed,
            sha256,
        })
    }

    /// Reads one bounded range (at most 1 MiB) of a file up to 100 MiB
    /// inside the project root.
    pub async fn read_range(
        &self,
        scope: &ProjectScope,
        path: &str,
        offset: u64,
        len: u64,
    ) -> Result<RangeOutcome, ProjectFilesError> {
        let fs = self.open_root(scope).await?;
        let (original, resolved) = confine_existing(fs.as_ref(), &scope.root, path).await?;
        let pre_stat = fs.stat(resolved.as_str()).await?;
        if pre_stat.entry.kind == EntryKind::Dir {
            return Err(ProjectFilesError::IsADirectory);
        }
        if pre_stat.entry.kind != EntryKind::File {
            return Err(ProjectFilesError::Fs(FsError::NotAFile(
                resolved.as_str().to_owned(),
            )));
        }
        let handle = fs.open_read(resolved.as_str()).await?;
        let result = range_open(
            handle.as_ref(),
            original.file_name(),
            resolved.file_name(),
            offset,
            len,
        )
        .await;
        let closed = handle.close().await;
        result.and_then(|outcome| closed.map(|()| outcome).map_err(Into::into))
    }

    /// Match byte positions within one page. The overlap belongs to the earlier page.
    pub async fn search_range(
        &self,
        scope: &ProjectScope,
        path: &str,
        offset: u32,
        query: &str,
        encoding: Option<FileEncoding>,
        expected: (u64, Option<u64>, RangeBom),
    ) -> Result<SearchPage, ProjectFilesError> {
        if query.is_empty() || query.len() > 1024 {
            return Err(
                FsError::Unsupported("Use a search term of 1 to 1024 bytes.".into()).into(),
            );
        }
        let range = self
            .read_range(scope, path, u64::from(offset), RANGE_BYTES)
            .await?;
        if (range.entry.size, range.entry.modified, range.bom) != expected {
            return Err(
                FsError::Io("The file changed. Reopen it to continue searching.".into()).into(),
            );
        }
        let legacy = if encoding.is_none() || encoding == Some(FileEncoding::Windows1252) {
            self.codec
                .encode(query, FileEncoding::Windows1252, false)
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let (needle, alignment) = match encoding {
            None | Some(FileEncoding::Utf8) => (query.as_bytes().to_vec(), 1),
            Some(FileEncoding::Windows1252) => (legacy.clone(), 1),
            Some(FileEncoding::Utf16Le) => {
                (query.encode_utf16().flat_map(u16::to_le_bytes).collect(), 2)
            }
            Some(FileEncoding::Utf16Be) => {
                (query.encode_utf16().flat_map(u16::to_be_bytes).collect(), 2)
            }
            _ => return Err(FsError::Unsupported("Unsupported range encoding".into()).into()),
        };
        let length = range.bytes.len();
        let mut bytes = range.bytes;
        let overlap = needle
            .len()
            .max(legacy.len())
            .saturating_sub(1)
            .max(if encoding.is_none() { 3 } else { 0 });
        if !range.eof && overlap > 0 {
            let tail = self
                .read_range(
                    scope,
                    path,
                    u64::from(offset) + length as u64,
                    overlap as u64,
                )
                .await?;
            if tail.entry != range.entry || tail.bom != range.bom {
                return Err(FsError::Io(
                    "The file changed. Reopen it to continue searching.".into(),
                )
                .into());
            }
            bytes.extend(tail.bytes);
        }
        let matches = page_hits(&bytes, length, offset, &needle, alignment, range.bom);
        let (windows1252_matches, invalid_utf8) = if encoding.is_none() {
            let hits = page_hits(&bytes, length, offset, &legacy, 1, range.bom);
            let mut start = 0;
            // A page may begin within a scalar. Verify its leading fragment
            // using at most three preceding bytes from the same file version.
            if offset > 0 && bytes.first().is_some_and(|b| b & 0xc0 == 0x80) {
                let left = offset.min(3);
                let head = self
                    .read_range(scope, path, u64::from(offset - left), u64::from(left))
                    .await?;
                if head.entry != range.entry || head.bom != range.bom {
                    return Err(FsError::Io(
                        "The file changed. Reopen it to continue searching.".into(),
                    )
                    .into());
                }
                if let Some(lead) = head.bytes.iter().rposition(|b| b & 0xc0 != 0x80) {
                    let mut scalar = head.bytes[lead..].to_vec();
                    let trailing = bytes
                        .iter()
                        .take(3)
                        .take_while(|b| **b & 0xc0 == 0x80)
                        .count();
                    scalar.extend_from_slice(&bytes[..trailing]);
                    if std::str::from_utf8(&scalar).is_ok() {
                        start = trailing;
                    }
                }
            }
            let invalid = std::str::from_utf8(&bytes[start..])
                .is_err_and(|e| start + e.valid_up_to() < length);
            (hits, invalid)
        } else {
            (Vec::new(), false)
        };
        Ok(SearchPage {
            matches,
            windows1252_matches,
            invalid_utf8,
        })
    }

    /// Downloads one confined regular file into a new local destination. Inspect
    /// the prefix of the bytes being copied, including oversized files whose
    /// metadata view need not sniff their contents.
    pub(crate) async fn download_to(
        &self,
        scope: &ProjectScope,
        path: &str,
        destination: &std::path::Path,
        progress: &tokio::sync::watch::Sender<crate::ports::TransferProgress>,
        cancel: &mut tokio::sync::watch::Receiver<()>,
    ) -> Result<(), String> {
        use tokio::io::AsyncWriteExt;
        let fs = self.open_root(scope).await.map_err(|e| e.to_string())?;
        let (original, resolved) = confine_existing(fs.as_ref(), &scope.root, path)
            .await
            .map_err(|e| e.to_string())?;
        if [original.file_name(), resolved.file_name()]
            .into_iter()
            .flatten()
            .any(|name| is_private_key(name, &[]))
        {
            return Err(ProjectFilesError::PrivateKey.to_string());
        }
        let handle = fs
            .open_read(resolved.as_str())
            .await
            .map_err(|e| e.to_string())?;
        let result = async {
            let stat = handle.stat().await.map_err(|e| e.to_string())?;
            if stat.entry.kind != EntryKind::File {
                return Err("Not a regular file".to_owned());
            }
            if is_private_key(&stat.entry.name, &[]) {
                return Err(ProjectFilesError::PrivateKey.to_string());
            }
            let total = stat.known_size.ok_or("Unknown file size")?;
            let stage = create_download_stage(destination).await?;
            let (file, stage) = stage.into_parts();
            let mut output = tokio::fs::File::from_std(file);
            let header_len = usize::try_from(total.min(512)).expect("bounded header length");
            let mut header = Vec::with_capacity(header_len);
            let report = |done| {
                progress.send_replace(crate::ports::TransferProgress {
                    done,
                    total,
                    resumed_from: 0,
                })
            };
            let mut done = 0;
            report(done);
            while done < total {
                let count = (total - done).min(RANGE_BYTES);
                let bytes = tokio::select! {
                    biased;
                    _=cancel.changed()=> return Err("Transfer stopped".to_owned()),
                    block=handle.read_at(done,count)=>block.map_err(|e|e.to_string())?,
                };
                if bytes.is_empty() || bytes.len() as u64 > count {
                    return Err("Source size changed".to_owned());
                }
                done += bytes.len() as u64;
                let mut remaining = bytes.as_slice();
                if header.len() < header_len {
                    let needed = (header_len - header.len()).min(bytes.len());
                    header.extend_from_slice(&bytes[..needed]);
                    if header.len() < header_len {
                        continue;
                    }
                    if is_private_key(resolved.file_name().unwrap_or(""), &header) {
                        return Err(ProjectFilesError::PrivateKey.to_string());
                    }
                    output.write_all(&header).await.map_err(|e| e.to_string())?;
                    remaining = &bytes[needed..];
                }
                output
                    .write_all(remaining)
                    .await
                    .map_err(|e| e.to_string())?;
                report(done);
            }
            let after = handle.stat().await.map_err(|e| e.to_string())?;
            if after.known_size != Some(total) || after.entry.modified != stat.entry.modified {
                return Err("Source changed during download".to_owned());
            }
            output.flush().await.map_err(|e| e.to_string())?;
            drop(output);
            if cancel.has_changed().unwrap_or(true) {
                return Err("Transfer stopped".to_owned());
            }
            Ok(stage)
        }
        .await;
        let closed = handle.close().await;
        let stage = result?;
        closed.map_err(|e| e.to_string())?;
        if cancel.has_changed().unwrap_or(true) {
            return Err("Transfer stopped".to_owned());
        }
        let destination = destination.to_owned();
        tokio::task::spawn_blocking(move || stage.persist_noclobber(destination))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Writes text to a file inside the project root via a staged file beside
    /// the target and atomic rename-over (ADR 0041).
    pub async fn write(
        &self,
        scope: &ProjectScope,
        path: &str,
        lf_text: &str,
        options: WriteOptions,
    ) -> Result<WriteOutcome, ProjectFilesError> {
        self.save(scope, path, lf_text, options, &Expected::Anything, None)
            .await
    }

    /// [`Self::write`] with the editor's checks (ADR 0041, the save table).
    /// `gate`, for an automatic save, runs before any I/O on the host and
    /// again once the staged file is complete. `expected` is compared with
    /// the file before staging and again just before the rename, each time
    /// by reading the whole file (at most 10 MiB) and hashing it: O(size),
    /// two reads per save. A failed check removes the staged file and leaves
    /// the target as it was.
    pub async fn save(
        &self,
        scope: &ProjectScope,
        path: &str,
        lf_text: &str,
        options: WriteOptions,
        expected: &Expected,
        gate: Option<&dyn SaveGate>,
    ) -> Result<WriteOutcome, ProjectFilesError> {
        let restored = restore_line_endings(lf_text, options.line_ending);
        let encoded = self
            .codec
            .encode(&restored, options.encoding, options.bom)
            .map_err(ProjectFilesError::Encoding)?;
        if encoded.len() as u64 > MAX_EDIT_BYTES {
            return Err(ProjectFilesError::TooLargeToEdit);
        }
        if let Some(gate) = gate {
            gate.check().await.map_err(ProjectFilesError::NotEligible)?;
        }

        let fs = self.open_root(scope).await?;
        let (target, original, existing) =
            save_target(fs.as_ref(), scope, path, options, expected).await?;

        let mode = match (fs.family(), &scope.host, &existing) {
            (OsFamily::Windows, _, _) | (_, HostRef::Local, None) => None,
            (_, host, target) => {
                let default = if matches!(host, HostRef::Local) {
                    0o644
                } else {
                    0o600
                };
                Some(preserve_mode(
                    target.as_ref().and_then(|s| s.entry.mode),
                    None,
                    default,
                ))
            }
        };

        let staged_name = staged_file_name(&target.file_name, self.next_nonce());
        let staged_path = join_child(&target.parent, &staged_name);

        let stage = fs.write_staged(&staged_path, &encoded, mode).await?;
        let staged = Staged {
            stage,
            path: staged_path,
        };
        publish_save(
            fs.as_ref(),
            staged,
            &target,
            &original,
            existing.as_ref(),
            expected,
            gate,
        )
        .await?;

        let sha256 = sha256_hex(&encoded);
        let bytes_written = encoded.len() as u64;
        // ADR 0041 step 7: the rename already succeeded, so a failed post-stat
        // must not report the save as failed.
        let entry = match fs.stat(&target.full_path).await {
            Ok(final_stat) => FsEntry::from_remote(final_stat.entry),
            Err(_) => FsEntry::from_remote(RemoteEntry {
                name: target.file_name,
                kind: EntryKind::File,
                size: bytes_written,
                modified: None,
                mode: mode.map(|mode| mode & 0o777),
                uid: None,
                gid: None,
                owner: None,
                group: None,
            }),
        };
        Ok(WriteOutcome {
            entry,
            sha256,
            bytes_written,
        })
    }

    /// Creates a new empty file or directory inside the project root. Never
    /// overwrites an existing entry.
    pub async fn create(
        &self,
        scope: &ProjectScope,
        path: &str,
        kind: CreateKind,
    ) -> Result<FsEntry, ProjectFilesError> {
        let fs = self.open_root(scope).await?;
        let target = confine_target(fs.as_ref(), &scope.root, path).await?;
        let kind = match kind {
            CreateKind::File => {
                fs.create_empty_file(&target.full_path).await?;
                EntryKind::File
            }
            CreateKind::Dir => {
                fs.mkdir(&target.full_path).await?;
                EntryKind::Dir
            }
        };
        let entry = match fs.stat(&target.full_path).await {
            Ok(stat) => stat.entry,
            Err(_) => RemoteEntry {
                name: target.file_name,
                kind,
                size: 0,
                modified: None,
                mode: None,
                uid: None,
                gid: None,
                owner: None,
                group: None,
            },
        };
        Ok(FsEntry::from_remote(entry))
    }

    /// Renames or moves an entry inside the project root.
    ///
    /// Never replaces an existing file unless `replace` is true, and never
    /// replaces or merges into a directory (ADR 0041).
    pub async fn rename(
        &self,
        scope: &ProjectScope,
        from: &str,
        to: &str,
        replace: bool,
    ) -> Result<FsEntry, ProjectFilesError> {
        let fs = self.open_root(scope).await?;
        // Confine `from`'s parent without dereferencing `from` itself so an
        // in-root symlink is renamed as a link rather than moving its target.
        let from_entry = confine_target(fs.as_ref(), &scope.root, from).await?;
        let target = confine_target(fs.as_ref(), &scope.root, to).await?;
        let source_stat = fs.lstat(&from_entry.full_path).await?;

        let existing_target = match fs.lstat(&target.full_path).await {
            Ok(stat) => Some(stat),
            Err(FsError::NotFound(_)) => None,
            Err(err) => return Err(err.into()),
        };

        if let Some(ref dst) = existing_target {
            if dst.entry.kind == EntryKind::Dir || source_stat.entry.kind == EntryKind::Dir {
                return Err(ProjectFilesError::IsADirectory);
            }
            if !replace {
                return Err(ProjectFilesError::Fs(FsError::AlreadyExists(
                    target.full_path.clone(),
                )));
            }
        }

        let outcome = if existing_target.is_some() {
            fs.rename_replace(&from_entry.full_path, &target.full_path)
                .await
        } else {
            fs.rename_no_replace(&from_entry.full_path, &target.full_path)
                .await
        };

        match outcome {
            Ok(()) => {}
            // Cross-filesystem move cannot atomically tie source removal to the
            // copied file, so refuse before publishing to avoid overwriting the
            // destination or deleting a concurrent save.
            Err(err) => return Err(err.into()),
        }

        let entry = match fs.lstat(&target.full_path).await {
            Ok(stat) => stat.entry,
            Err(_) => RemoteEntry {
                name: target.file_name,
                ..source_stat.entry
            },
        };
        Ok(FsEntry::from_remote(entry))
    }

    /// Copies a file or a directory without merging existing directories. The
    /// count includes only regular files successfully published. Refuse links
    /// during traversal so directory links cannot introduce cycles.
    pub async fn copy_tree(
        &self,
        scope: &ProjectScope,
        from: &str,
        to: &str,
        replace: bool,
    ) -> Result<u32, ProjectFilesError> {
        let fs = self.open_root(scope).await?;
        let source = confine_target(fs.as_ref(), &scope.root, from).await?;
        let target = confine_target(fs.as_ref(), &scope.root, to).await?;
        let source_path = parse_host_path(fs.family(), &source.full_path)?;
        let target_path = parse_host_path(fs.family(), &target.full_path)?;
        if target_path.within(&source_path) {
            return Err(FsError::Unsupported("cannot copy into the source".into()).into());
        }
        let kind = fs.lstat(&source.full_path).await?.entry.kind;
        if kind == EntryKind::File {
            self.copy(scope, from, to, replace).await?;
            return Ok(1);
        }
        if kind != EntryKind::Dir {
            return Err(
                FsError::Unsupported(format!("cannot copy link or special entry: {from}")).into(),
            );
        }
        if replace && fs.lstat(&target.full_path).await.is_ok() {
            return Err(ProjectFilesError::IsADirectory);
        }
        self.create(scope, to, CreateKind::Dir).await?;
        let mut pending = vec![(from.to_owned(), to.to_owned())];
        let mut copied = 0_u32;
        // Once the destination exists, report partial progress. In particular a
        // collision inside it must not be interpreted as a top-level conflict.
        let walk: Result<(), ProjectFilesError> = async {
            while let Some((src, dst)) = pending.pop() {
                for child in self.list(scope, &src).await?.entries {
                    validate_entry_name(&child.raw_name)?;
                    let child_src = format!("{src}/{}", child.raw_name);
                    let child_dst = format!("{dst}/{}", child.raw_name);
                    let leaf = confine_target(fs.as_ref(), &scope.root, &child_src).await?;
                    match fs.lstat(&leaf.full_path).await?.entry.kind {
                        EntryKind::Dir => {
                            self.create(scope, &child_dst, CreateKind::Dir).await?;
                            pending.push((child_src, child_dst));
                        }
                        EntryKind::File => {
                            self.copy(scope, &child_src, &child_dst, false).await?;
                            copied = copied
                                .checked_add(1)
                                .ok_or_else(|| FsError::Io("file count overflow".into()))?;
                        }
                        _ => {
                            return Err(FsError::Unsupported(format!(
                                "cannot copy link or special entry: {child_src}"
                            ))
                            .into());
                        }
                    }
                }
            }
            Ok(())
        }
        .await;
        if let Err(error) = walk {
            return Err(FsError::Io(format!(
                "copied {copied} files to {to} before stopping: {error}"
            ))
            .into());
        }
        Ok(copied)
    }

    /// Copies a regular file inside the project root by staging a 256 KiB
    /// chunked copy beside the destination and renaming into place (ADR 0041).
    pub async fn copy(
        &self,
        scope: &ProjectScope,
        from: &str,
        to: &str,
        replace: bool,
    ) -> Result<FsEntry, ProjectFilesError> {
        let fs = self.open_root(scope).await?;
        let (_, from_resolved) = confine_existing(fs.as_ref(), &scope.root, from).await?;
        let target = confine_target(fs.as_ref(), &scope.root, to).await?;

        let source_stat = fs.stat(from_resolved.as_str()).await?;
        if source_stat.entry.kind != EntryKind::File {
            return Err(ProjectFilesError::Fs(FsError::NotAFile(
                from_resolved.as_str().to_owned(),
            )));
        }

        let existing_target = match fs.lstat(&target.full_path).await {
            Ok(stat) => Some(stat),
            Err(FsError::NotFound(_)) => None,
            Err(err) => return Err(err.into()),
        };

        if let Some(ref dst) = existing_target {
            if dst.entry.kind == EntryKind::Dir {
                return Err(ProjectFilesError::IsADirectory);
            }
            if !replace {
                return Err(ProjectFilesError::Fs(FsError::AlreadyExists(
                    target.full_path.clone(),
                )));
            }
        }

        let default_mode = match scope.host {
            HostRef::Local => 0o644,
            HostRef::Saved(_) => 0o600,
        };
        let target_mode = existing_target
            .as_ref()
            .filter(|stat| stat.entry.kind == EntryKind::File)
            .and_then(|stat| stat.entry.mode);
        let mode = (fs.family() != OsFamily::Windows)
            .then(|| preserve_mode(target_mode, source_stat.entry.mode, default_mode));
        let staged_name = staged_file_name(&target.file_name, self.next_nonce());
        let staged_path = join_child(&target.parent, &staged_name);

        let stage = fs
            .copy_to_staged(from_resolved.as_str(), &staged_path, mode)
            .await?;

        let staged_entry = stage.stat().entry.clone();
        if let Some(stat) = &existing_target {
            stage
                .publish_replace(&target.full_path, publish_target(stat))
                .await?;
        } else {
            stage.publish_no_replace(&target.full_path).await?;
        }

        let entry = match fs.stat(&target.full_path).await {
            Ok(stat) => stat.entry,
            Err(_) => RemoteEntry {
                name: target.file_name,
                mode: mode.map(|mode| mode & 0o777),
                ..staged_entry
            },
        };
        Ok(FsEntry::from_remote(entry))
    }
}

fn publish_target(stat: &FsStat) -> PublishTarget {
    PublishTarget {
        kind: stat.entry.kind,
        mode: stat
            .entry
            .mode
            .filter(|_| stat.entry.kind == EntryKind::File)
            .map(|mode| mode & 0o777),
    }
}

async fn create_download_stage(
    destination: &std::path::Path,
) -> Result<tempfile::NamedTempFile, String> {
    let parent = destination
        .parent()
        .ok_or("Missing destination directory")?
        .to_owned();
    tokio::task::spawn_blocking(move || tempfile::NamedTempFile::new_in(parent))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

enum OpenContent {
    Image(&'static str, Vec<u8>),
    Metadata(MetadataReason),
    Range(Vec<u8>),
    Editable(Vec<u8>),
}

/// The save's target after its links are followed: where it is, the name
/// the user gave, and its `lstat` if it exists. Checks the expectation, that
/// it is an editable regular file the user may write, and (step 3) that it
/// still matches the baseline.
async fn save_target(
    fs: &dyn ProjectFs,
    scope: &ProjectScope,
    path: &str,
    options: WriteOptions,
    expected: &Expected,
) -> Result<(ConfinedTarget, String, Option<FsStat>), ProjectFilesError> {
    let mut target = confine_target(fs, &scope.root, path).await?;
    let original = target.file_name.clone();

    let mut existing = match fs.lstat(&target.full_path).await {
        Ok(stat) => Some(stat),
        Err(FsError::NotFound(_)) => None,
        Err(err) => return Err(err.into()),
    };
    match (expected, &existing) {
        (Expected::Baseline(_), None) => return Err(ProjectFilesError::Gone),
        (Expected::Missing, Some(_)) => {
            let observed = observe(fs, &target.full_path).await?;
            return Err(ProjectFilesError::Conflict { observed });
        }
        _ => {}
    }

    if let Some(stat) = &existing {
        if stat.entry.kind == EntryKind::Dir {
            return Err(ProjectFilesError::IsADirectory);
        }
        if !options.replace {
            return Err(FsError::AlreadyExists(target.full_path).into());
        }
        if stat.entry.kind == EntryKind::Link {
            let (_, resolved) = confine_existing(fs, &scope.root, path).await?;
            let (parent, name) = split_parent_and_name(&resolved)?;
            target = ConfinedTarget {
                parent: parse_host_path(fs.family(), &parent)?,
                file_name: name.to_owned(),
                full_path: resolved.as_str().to_owned(),
            };
            existing = Some(fs.lstat(&target.full_path).await?);
        }
    }

    if let Some(ref stat) = existing {
        if stat.entry.kind == EntryKind::Dir {
            return Err(ProjectFilesError::IsADirectory);
        }
        if stat.entry.kind != EntryKind::File {
            return Err(ProjectFilesError::Fs(FsError::NotAFile(
                target.full_path.clone(),
            )));
        }
        ensure_editable_target(fs, &target, &original).await?;
        fs.probe_writable(&target.full_path).await?;
        if let Expected::Baseline(baseline) = expected {
            check_baseline(fs, &target.full_path, baseline).await?;
        }
    }
    Ok((target, original, existing))
}

/// A complete staged file and its path, for the error that names it.
struct Staged {
    stage: Box<dyn ProjectStage>,
    path: String,
}

/// Steps 5 and 6: the gate again, the baseline again, the editability check,
/// then the rename, which the stage sends only after the gate's last word
/// (`admission`) with nothing awaited between: a host guarded while the file
/// was read or the stage checked it stops the save there. A failed check
/// removes the staged file.
async fn publish_save(
    fs: &dyn ProjectFs,
    staged: Staged,
    target: &ConfinedTarget,
    original: &str,
    existing: Option<&FsStat>,
    expected: &Expected,
    gate: Option<&dyn SaveGate>,
) -> Result<(), ProjectFilesError> {
    let Staged { stage, path } = staged;
    // The slow part first, before the file is read for the last time: the
    // policy read leaves no gap after the baseline.
    if let Some(gate) = gate
        && let Err(reason) = gate.check().await
    {
        let primary = ProjectFilesError::NotEligible(reason);
        return Err(discard_after_error(stage, path, primary).await);
    }
    if let Some(stat) = existing {
        if let Expected::Baseline(baseline) = expected
            && let Err(primary) = check_baseline(fs, &target.full_path, baseline).await
        {
            return Err(discard_after_error(stage, path, primary).await);
        }
        if let Err(primary) = ensure_editable_target(fs, target, original).await {
            return Err(discard_after_error(stage, path, primary).await);
        }
        stage
            .publish_replace_if(
                &target.full_path,
                publish_target(stat),
                gate.map(SaveGate::admission),
            )
            .await
            .map_err(|error| match error {
                // The stage has removed its file.
                FsError::NotAdmitted(reason) => ProjectFilesError::NotEligible(reason),
                other => other.into(),
            })?;
    } else {
        match stage.publish_no_replace(&target.full_path).await {
            // Something was created there since the check: Recreate shows it as a conflict.
            Err(FsError::AlreadyExists(_)) if *expected == Expected::Missing => {
                let observed = observe(fs, &target.full_path).await?;
                return Err(ProjectFilesError::Conflict { observed });
            }
            published => published?,
        }
    }
    Ok(())
}

/// The identity of the file at `path` now: one handle, its `stat`, a read of
/// the whole file and its SHA-256, then `stat` again. O(size), at most 10 MiB.
async fn observe(fs: &dyn ProjectFs, path: &str) -> Result<Baseline, ProjectFilesError> {
    let handle = match fs.open_read(path).await {
        Err(FsError::NotFound(_)) => return Err(ProjectFilesError::Gone),
        opened => opened?,
    };
    let result = async {
        let before = handle.stat().await?;
        let size = before.known_size.unwrap_or(before.entry.size);
        if size > MAX_EDIT_BYTES {
            return Err(ProjectFilesError::TooLargeToEdit);
        }
        let bytes = handle.read_at(0, size).await?;
        let after = handle.stat().await?;
        if u64::try_from(bytes.len()).ok() != Some(size)
            || after.known_size.unwrap_or(after.entry.size) != size
            || after.entry.modified != before.entry.modified
        {
            return Err(ProjectFilesError::Fs(FsError::Io(
                "The file changed while it was read. Try again.".into(),
            )));
        }
        Ok(Baseline {
            size,
            modified: before.entry.modified,
            sha256: sha256_hex(&bytes),
        })
    }
    .await;
    let closed = handle.close().await;
    let observed = result?;
    closed?;
    Ok(observed)
}

/// A conflict unless the file still matches `baseline`. The file is read
/// whatever its size and time say, so the conflict carries what it holds.
async fn check_baseline(
    fs: &dyn ProjectFs,
    path: &str,
    baseline: &Baseline,
) -> Result<(), ProjectFilesError> {
    let observed = observe(fs, path).await?;
    if baseline.matches(&observed) {
        Ok(())
    } else {
        Err(ProjectFilesError::Conflict { observed })
    }
}

async fn discard_after_error(
    stage: Box<dyn ProjectStage>,
    staged_path: String,
    primary: ProjectFilesError,
) -> ProjectFilesError {
    match stage.discard().await {
        Ok(()) => primary,
        Err(cleanup) => ProjectFilesError::CleanupFailed {
            primary: Box::new(primary),
            staged_path,
            cleanup,
        },
    }
}

async fn ensure_editable_target(
    fs: &dyn ProjectFs,
    target: &ConfinedTarget,
    original: &str,
) -> Result<(), ProjectFilesError> {
    if is_private_key(original, &[]) || is_private_key(&target.file_name, &[]) {
        return Err(ProjectFilesError::PrivateKey);
    }
    let handle = fs.open_read(&target.full_path).await?;
    let classified =
        classify_open_file(handle.as_ref(), Some(original), Some(&target.file_name)).await;
    let closed = handle.close().await;
    match classified?.1 {
        OpenContent::Metadata(MetadataReason::PrivateKey) => Err(ProjectFilesError::PrivateKey),
        OpenContent::Image(..) | OpenContent::Metadata(MetadataReason::Binary) => {
            Err(ProjectFilesError::BinaryFile)
        }
        OpenContent::Metadata(MetadataReason::TooLarge) | OpenContent::Range(_) => {
            Err(ProjectFilesError::TooLargeToEdit)
        }
        OpenContent::Metadata(MetadataReason::NotRegularFile) => {
            Err(FsError::NotAFile(target.full_path.clone()).into())
        }
        OpenContent::Editable(_) => Ok(closed?),
    }
}

async fn classify_open_file(
    handle: &dyn ProjectReadHandle,
    original: Option<&str>,
    resolved: Option<&str>,
) -> Result<(FsEntry, OpenContent), FsError> {
    let stat = handle.stat().await?;
    let mut entry = FsEntry::from_remote(stat.entry);
    if entry.kind != EntryKind::File {
        return Ok((entry, OpenContent::Metadata(MetadataReason::NotRegularFile)));
    }
    let size = stat
        .known_size
        .ok_or_else(|| FsError::Io("file size is unknown".into()))?;
    entry.size = size;
    entry.size_class = Some(classify_size(size));
    if [original, resolved, Some(entry.raw_name.as_str())]
        .into_iter()
        .flatten()
        .any(|name| is_private_key(name, &[]))
    {
        return Ok((entry, OpenContent::Metadata(MetadataReason::PrivateKey)));
    }
    if size > MAX_READ_ONLY_BYTES {
        // Only the private-key header can affect this metadata-only result.
        let mut prefix = handle.read_at(0, 512).await?;
        let reason = if is_private_key(&entry.raw_name, &prefix) {
            MetadataReason::PrivateKey
        } else {
            MetadataReason::TooLarge
        };
        prefix.zeroize();
        return Ok((entry, OpenContent::Metadata(reason)));
    }

    // One read covers the complete sniff window and, for editable files, the
    // whole payload plus one byte to detect growth beyond the editing limit.
    let editable = size <= MAX_EDIT_BYTES;
    let limit = if editable {
        MAX_EDIT_BYTES + 1
    } else {
        BINARY_WINDOW as u64
    };
    let mut bytes = handle.read_at(0, limit).await?;
    if is_private_key(&entry.raw_name, &bytes) {
        bytes.zeroize();
        return Ok((entry, OpenContent::Metadata(MetadataReason::PrivateKey)));
    }
    let bytes_read = bytes.len() as u64;
    let whole = editable && bytes_read <= MAX_EDIT_BYTES;
    if whole && bytes_read != size {
        return Err(FsError::Io("file size changed during read".into()));
    }
    let mime = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF89a") || bytes.starts_with(b"GIF87a") {
        Some("image/gif")
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else {
        None
    };
    if let Some(mime) = mime {
        if !whole {
            let mut offset = bytes.len() as u64;
            while offset < size {
                let next = handle
                    .read_at(offset, (size - offset).min(RANGE_BYTES))
                    .await?;
                if next.is_empty() || next.len() as u64 > size - offset {
                    return Err(FsError::Io("Image changed during read".into()));
                }
                offset += next.len() as u64;
                bytes.extend(next);
            }
            let after = handle.stat().await?;
            if after.known_size != Some(size) || after.entry.modified != entry.modified {
                return Err(FsError::Io("Image changed during read".into()));
            }
        }
        return Ok((entry, OpenContent::Image(mime, bytes)));
    }
    if if whole {
        is_binary_whole(&bytes)
    } else {
        is_binary_prefix(&bytes)
    } {
        return Ok((entry, OpenContent::Metadata(MetadataReason::Binary)));
    }
    if whole {
        return Ok((entry, OpenContent::Editable(bytes)));
    }
    if editable {
        let refreshed = handle.stat().await?;
        let refreshed_size = refreshed
            .known_size
            .ok_or_else(|| FsError::Io("file size is unknown".into()))?;
        entry.size = refreshed_size.max(bytes_read);
        entry.modified = refreshed.entry.modified;
        entry.size_class = Some(classify_size(entry.size));
        if entry.size > MAX_READ_ONLY_BYTES {
            return Ok((entry, OpenContent::Metadata(MetadataReason::TooLarge)));
        }
    }
    Ok((entry, OpenContent::Range(bytes)))
}

// A late invalid UTF-8 byte determines the encoding of earlier ASCII pages too.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RangeBom {
    None,
    Utf8,
    Utf16Le,
    Utf16Be,
}

impl RangeBom {
    fn detect(bytes: &[u8]) -> Self {
        match bytes {
            [0xef, 0xbb, 0xbf, ..] => Self::Utf8,
            [0xff, 0xfe, ..] => Self::Utf16Le,
            [0xfe, 0xff, ..] => Self::Utf16Be,
            _ => Self::None,
        }
    }
}

fn range_encoding(bytes: &[u8], eof: bool) -> (FileEncoding, bool) {
    if bytes.starts_with(&[0xff, 0xfe]) {
        return (FileEncoding::Utf16Le, false);
    }
    if bytes.starts_with(&[0xfe, 0xff]) {
        return (FileEncoding::Utf16Be, false);
    }
    if bytes.starts_with(&[0xef, 0xbb, 0xbf]) {
        return (FileEncoding::Utf8, false);
    }
    if std::str::from_utf8(bytes).is_err_and(|e| eof || e.error_len().is_some()) {
        return (FileEncoding::Windows1252, false);
    }
    (FileEncoding::Utf8, !eof)
}

/// Byte offsets whose first byte belongs to this page.
#[derive(Debug)]
pub struct SearchPage {
    pub matches: Vec<u32>,
    pub windows1252_matches: Vec<u32>,
    pub invalid_utf8: bool,
}

fn page_hits(
    bytes: &[u8],
    length: usize,
    offset: u32,
    needle: &[u8],
    alignment: usize,
    bom: RangeBom,
) -> Vec<u32> {
    if needle.is_empty() {
        return Vec::new();
    }
    let skip = usize::try_from(offset % 2).unwrap_or(0) % alignment;
    // Only the opening signature is absent from the editor's decoded text.
    let signature_len: u32 = match bom {
        RangeBom::Utf8 => 3,
        RangeBom::Utf16Le | RangeBom::Utf16Be => 2,
        RangeBom::None => 0,
    };
    let content_start = usize::try_from(signature_len.saturating_sub(offset)).unwrap_or(0);
    bytes
        .windows(needle.len())
        .take(length)
        .enumerate()
        .skip(skip)
        .step_by(alignment)
        .filter(|(pos, window)| *window == needle && *pos >= content_start)
        .filter_map(|(pos, _)| offset.checked_add(u32::try_from(pos).ok()?))
        .take(1000)
        .collect()
}

async fn range_open(
    handle: &dyn ProjectReadHandle,
    original: Option<&str>,
    resolved: Option<&str>,
    offset: u64,
    len: u64,
) -> Result<RangeOutcome, ProjectFilesError> {
    let (entry, content) = classify_open_file(handle, original, resolved).await?;
    let count = len.min(RANGE_BYTES).min(entry.size.saturating_sub(offset));
    let bom = match &content {
        OpenContent::Editable(data) | OpenContent::Range(data) => RangeBom::detect(data),
        _ => RangeBom::None,
    };
    let bytes = match content {
        OpenContent::Image(..) => return Err(ProjectFilesError::BinaryFile),
        OpenContent::Metadata(reason) => {
            return Err(match reason {
                MetadataReason::TooLarge => ProjectFilesError::TooLargeToRead,
                MetadataReason::PrivateKey => ProjectFilesError::PrivateKey,
                MetadataReason::Binary => ProjectFilesError::BinaryFile,
                MetadataReason::NotRegularFile => FsError::NotAFile(entry.raw_name).into(),
            });
        }
        OpenContent::Editable(data) => {
            let start = usize::try_from(offset.min(entry.size)).unwrap_or(data.len());
            let count = usize::try_from(count).unwrap_or(0);
            data[start..start + count].to_vec()
        }
        OpenContent::Range(_) if count == 0 => Vec::new(),
        OpenContent::Range(prefix) => {
            if prefix.len() < 512 {
                return Err(FsError::Io("incomplete range read".into()).into());
            }
            let start = usize::try_from(offset)
                .unwrap_or(usize::MAX)
                .min(prefix.len());
            let available =
                (prefix.len() - start).min(usize::try_from(count).unwrap_or(usize::MAX));
            let mut bytes = prefix[start..start + available].to_vec();
            let remaining = count - available as u64;
            if remaining > 0 {
                bytes.extend(handle.read_at(offset + available as u64, remaining).await?);
            }
            let after = handle.stat().await?;
            if after.known_size != Some(entry.size) || after.entry.modified != entry.modified {
                return Err(FsError::Io("file changed during range read".into()).into());
            }
            let received = bytes.len() as u64;
            if received > count {
                return Err(FsError::Io("oversized range read".into()).into());
            }
            if received < count
                && after
                    .known_size
                    .is_some_and(|size| offset.saturating_add(received) < size)
            {
                return Err(FsError::Io("incomplete range read".into()).into());
            }
            bytes
        }
    };
    let eof =
        offset.saturating_add(bytes.len() as u64) >= entry.size || (bytes.len() as u64) < count;
    Ok(RangeOutcome {
        bom,
        entry,
        offset,
        bytes,
        eof,
    })
}

struct ConfinedTarget {
    parent: HostPath,
    file_name: String,
    full_path: String,
}

async fn prepare_root_and_lexical(
    fs: &dyn ProjectFs,
    root: &HostPath,
    input: &str,
) -> Result<(HostPath, HostPath), ProjectFilesError> {
    let lexical = resolve_lexical(root, input).map_err(|err| match err {
        PathError::Parent => ProjectFilesError::EscapesRoot,
        other => ProjectFilesError::InvalidPath(other),
    })?;
    let raw_root = fs.canonicalize(root.as_str()).await?;
    let canonical_root = parse_host_path(fs.family(), &raw_root)?;
    Ok((canonical_root, lexical))
}

async fn confine_existing(
    fs: &dyn ProjectFs,
    root: &HostPath,
    input: &str,
) -> Result<(HostPath, HostPath), ProjectFilesError> {
    let (canonical_root, lexical) = prepare_root_and_lexical(fs, root, input).await?;
    let raw = fs.canonicalize(lexical.as_str()).await?;
    let resolved = parse_host_path(fs.family(), &raw)?;
    if !resolved.within(&canonical_root) {
        return Err(ProjectFilesError::EscapesRoot);
    }
    Ok((lexical, resolved))
}

async fn confine_target(
    fs: &dyn ProjectFs,
    root: &HostPath,
    input: &str,
) -> Result<ConfinedTarget, ProjectFilesError> {
    let (canonical_root, lexical) = prepare_root_and_lexical(fs, root, input).await?;
    let (parent_lex, name) = split_parent_and_name(&lexical)?;
    validate_entry_name(name)?;
    let raw_parent = fs.canonicalize(&parent_lex).await?;
    let parent = parse_host_path(fs.family(), &raw_parent)?;
    if !parent.within(&canonical_root) {
        return Err(ProjectFilesError::EscapesRoot);
    }
    let full_path = join_child(&parent, name);
    // If the leaf itself already exists as a symlink, verify its target also
    // stays inside the project root so writes/renames cannot follow it out.
    if let Ok(stat) = fs.lstat(&full_path).await
        && stat.entry.kind == EntryKind::Link
    {
        match fs.canonicalize(&full_path).await {
            Ok(raw_leaf) if !parse_host_path(fs.family(), &raw_leaf)?.within(&canonical_root) => {
                return Err(ProjectFilesError::EscapesRoot);
            }
            Ok(_) | Err(FsError::NotFound(_)) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(ConfinedTarget {
        parent,
        file_name: name.to_owned(),
        full_path,
    })
}

fn parse_host_path(family: OsFamily, raw: &str) -> Result<HostPath, ProjectFilesError> {
    // Strip Windows extended-length prefix `\\?\` returned by `std::fs::canonicalize`.
    let cleaned = if family == OsFamily::Windows {
        raw.strip_prefix(r"\\?\UNC\")
            .map(|rest| format!(r"\\{rest}"))
            .or_else(|| raw.strip_prefix(r"\\?\").map(str::to_owned))
            .unwrap_or_else(|| raw.to_owned())
    } else {
        raw.to_owned()
    };
    HostPath::parse(family, &cleaned).map_err(ProjectFilesError::InvalidPath)
}

fn split_parent_and_name(path: &HostPath) -> Result<(String, &str), ProjectFilesError> {
    let name = path.file_name().ok_or(ProjectFilesError::EscapesRoot)?;
    let text = path.as_str();
    let sep = match path.family() {
        OsFamily::Posix => '/',
        OsFamily::Windows => '\\',
    };
    let parent = match text.rfind(sep) {
        Some(0) => "/".to_owned(),
        Some(idx) => {
            let prefix = &text[..idx];
            if path.family() == OsFamily::Windows && prefix.len() == 2 && prefix.ends_with(':') {
                format!("{prefix}\\")
            } else {
                prefix.to_owned()
            }
        }
        None => return Err(ProjectFilesError::EscapesRoot),
    };
    Ok((parent, name))
}

fn join_child(parent: &HostPath, child: &str) -> String {
    let sep = match parent.family() {
        OsFamily::Posix => '/',
        OsFamily::Windows => '\\',
    };
    let base = parent.as_str();
    if base.ends_with(sep) {
        format!("{base}{child}")
    } else {
        format!("{base}{sep}{child}")
    }
}

/// SHA-256 as lowercase hexadecimal for file content verification.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Shared contract test helpers callable against any [`ProjectFs`]
/// implementation (both `LocalProjectFs` and `SftpProjectFs`).
#[cfg(any(test, feature = "testing"))]
pub mod contract;

#[cfg(test)]
mod tests;

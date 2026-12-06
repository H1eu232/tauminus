// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Project file commands over IPC (issue #174, ADR 0041, ADR 0010).
//!
//! File bytes cross IPC as raw bytes — `Channel<OutputChunk>` (`ArrayBuffer`)
//! for reads and `tauri::ipc::Request` (`InvokeBody::Raw`) for writes — never
//! serialized as JSON.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use specta::Type;
use tauminus_app::ports::{DecodedFileText, FileCodec, FsError};
use tauminus_app::{
    CreateKind, FsEntry, MetadataReason, ProjectFiles, ProjectFilesError, ProjectScope,
    RangeOutcome, ReadOutcome, WriteOptions, WriteOutcome,
};
use tauminus_domain::ProjectId;
use tauminus_domain::project_files::{FileEncoding, LineEnding, MAX_EDIT_BYTES, SizeClass};
use tauri::State;
use tauri::ipc::{Channel, InvokeBody, Request};

use crate::files::EntryKindSpec;
use crate::ipc::{CommandError, ErrorCode, OutputChunk};
use crate::projects::ProjectsState;

/// Chunk size streamed over the raw `Channel` for `fs_read` and `fs_read_range`.
const CHANNEL_CHUNK: usize = 64 * 1024;

/// Header carrying UTF-8 JSON metadata for raw-binary `fs_write` requests.
pub(crate) const FS_WRITE_META_HEADER: &str = "x-tauminus-fs-write";
const MAX_WRITE_META_BYTES: usize = 16 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum RangeBom {
    None,
    Utf8,
    Utf16Le,
    Utf16Be,
}

impl From<tauminus_app::project_files::RangeBom> for RangeBom {
    fn from(value: tauminus_app::project_files::RangeBom) -> Self {
        use tauminus_app::project_files::RangeBom as Bom;
        match value {
            Bom::None => Self::None,
            Bom::Utf8 => Self::Utf8,
            Bom::Utf16Le => Self::Utf16Le,
            Bom::Utf16Be => Self::Utf16Be,
        }
    }
}

impl From<RangeBom> for tauminus_app::project_files::RangeBom {
    fn from(value: RangeBom) -> Self {
        match value {
            RangeBom::None => Self::None,
            RangeBom::Utf8 => Self::Utf8,
            RangeBom::Utf16Le => Self::Utf16Le,
            RangeBom::Utf16Be => Self::Utf16Be,
        }
    }
}

/// Strict file codec backed by `tauminus-charset`, keeping `encoding_rs`
/// confined to that adapter crate (`deny.toml`).
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct CharsetFileCodec;

impl FileCodec for CharsetFileCodec {
    fn decode(
        &self,
        bytes: &[u8],
        forced: Option<FileEncoding>,
    ) -> Result<DecodedFileText, String> {
        tauminus_charset::decode_editor_bytes(bytes, forced)
            .map(|d| DecodedFileText {
                text: d.text,
                encoding: d.encoding,
                bom: d.bom,
            })
            .map_err(|e| e.to_string())
    }

    fn encode(&self, text: &str, encoding: FileEncoding, bom: bool) -> Result<Vec<u8>, String> {
        tauminus_charset::encode_editor_text(text, encoding, bom).map_err(|e| e.to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum SizeClassSpec {
    Editable,
    ReadOnlyRange,
    MetadataOnly,
}

impl From<SizeClass> for SizeClassSpec {
    fn from(class: SizeClass) -> Self {
        match class {
            SizeClass::Editable => Self::Editable,
            SizeClass::ReadOnlyRange => Self::ReadOnlyRange,
            SizeClass::MetadataOnly => Self::MetadataOnly,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum LineEndingSpec {
    Lf,
    Crlf,
    Cr,
}

impl From<LineEnding> for LineEndingSpec {
    fn from(ending: LineEnding) -> Self {
        match ending {
            LineEnding::Lf => Self::Lf,
            LineEnding::Crlf => Self::Crlf,
            LineEnding::Cr => Self::Cr,
        }
    }
}

impl From<LineEndingSpec> for LineEnding {
    fn from(spec: LineEndingSpec) -> Self {
        match spec {
            LineEndingSpec::Lf => Self::Lf,
            LineEndingSpec::Crlf => Self::Crlf,
            LineEndingSpec::Cr => Self::Cr,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum CreateKindSpec {
    File,
    Dir,
}

impl From<CreateKindSpec> for CreateKind {
    fn from(spec: CreateKindSpec) -> Self {
        match spec {
            CreateKindSpec::File => Self::File,
            CreateKindSpec::Dir => Self::Dir,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum MetadataReasonSpec {
    TooLarge,
    Binary,
    PrivateKey,
    NotRegularFile,
}

impl From<MetadataReason> for MetadataReasonSpec {
    fn from(reason: MetadataReason) -> Self {
        match reason {
            MetadataReason::TooLarge => Self::TooLarge,
            MetadataReason::Binary => Self::Binary,
            MetadataReason::PrivateKey => Self::PrivateKey,
            MetadataReason::NotRegularFile => Self::NotRegularFile,
        }
    }
}

#[derive(Debug, Clone, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FsEntryView {
    /// Host component name; never join onto a local path without `local_name`.
    pub(crate) raw_name: String,
    /// Sanitized name safe for display (control & bidi characters removed).
    pub(crate) name: String,
    pub(crate) kind: EntryKindSpec,
    /// Bytes; exact in JS up to 8 PiB.
    pub(crate) size: f64,
    /// Seconds since the epoch.
    pub(crate) modified: Option<f64>,
    pub(crate) mode: Option<u32>,
    pub(crate) uid: Option<u32>,
    pub(crate) gid: Option<u32>,
    pub(crate) owner: Option<String>,
    pub(crate) group: Option<String>,
    pub(crate) size_class: Option<SizeClassSpec>,
}

impl From<FsEntry> for FsEntryView {
    fn from(entry: FsEntry) -> Self {
        Self {
            raw_name: entry.raw_name,
            name: entry.display_name,
            kind: entry.kind.into(),
            size: as_number(entry.size),
            modified: entry.modified.map(as_number),
            mode: entry.mode,
            uid: entry.uid,
            gid: entry.gid,
            owner: entry.owner,
            group: entry.group,
            size_class: entry.size_class.map(Into::into),
        }
    }
}

#[derive(Debug, Clone, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FsListingView {
    pub(crate) path: String,
    pub(crate) entries: Vec<FsEntryView>,
}

#[derive(Debug, Clone, Serialize, Type)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum FsReadView {
    Image {
        entry: FsEntryView,
        mime: String,
        byte_length: f64,
    },
    /// Editable text streamed over the raw `Channel<OutputChunk>` as UTF-8 LF bytes.
    Text {
        entry: FsEntryView,
        encoding: String,
        bom: bool,
        line_ending: LineEndingSpec,
        mixed_line_endings: bool,
        sha256: String,
        /// Exact byte length streamed over the `on_data` channel so the
        /// frontend can wait for all chunks without truncation.
        byte_length: f64,
    },
    /// Over 10 MiB and up to 100 MiB: fetch ranges via `fs_read_range`.
    ReadOnlyRange {
        entry: FsEntryView,
        range_size: f64,
        encoding: String,
        encoding_provisional: bool,
        bom: RangeBom,
    },
    /// Over 100 MiB, binary, private key, or non-regular file: metadata only.
    MetadataOnly {
        entry: FsEntryView,
        reason: MetadataReasonSpec,
    },
}

#[derive(Debug, Clone, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FsRangeView {
    pub(crate) bom: RangeBom,
    pub(crate) entry: FsEntryView,
    pub(crate) offset: f64,
    pub(crate) length: f64,
    pub(crate) eof: bool,
}

#[derive(Debug, Clone, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FsWriteMeta {
    pub(crate) project_id: String,
    pub(crate) path: String,
    #[serde(default)]
    pub(crate) encoding: Option<String>,
    #[serde(default)]
    pub(crate) bom: bool,
    #[serde(default)]
    pub(crate) line_ending: Option<LineEndingSpec>,
    #[serde(default = "default_replace")]
    pub(crate) replace: bool,
}

const fn default_replace() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FsWriteView {
    pub(crate) entry: FsEntryView,
    pub(crate) sha256: String,
    pub(crate) bytes_written: f64,
}

impl From<WriteOutcome> for FsWriteView {
    fn from(outcome: WriteOutcome) -> Self {
        Self {
            entry: outcome.entry.into(),
            sha256: outcome.sha256,
            bytes_written: as_number(outcome.bytes_written),
        }
    }
}

/// Lists one directory inside a project root, sorted folders-first.
#[tauri::command]
#[specta::specta]
pub(crate) async fn fs_list(
    projects: State<'_, ProjectsState>,
    files: State<'_, Arc<ProjectFiles>>,
    project_id: String,
    path: String,
    live_only: Option<bool>,
) -> Result<FsListingView, CommandError> {
    let passive = live_only.unwrap_or(false).then(|| files.live_only());
    let files = passive.as_ref().unwrap_or(files.as_ref());
    let scope = resolve_scope(&projects, &project_id)?;
    let listing = files.list(&scope, &path).await.map_err(fs_error)?;
    Ok(FsListingView {
        path: listing.path,
        entries: listing.entries.into_iter().map(FsEntryView::from).collect(),
    })
}

/// Stats one path inside a project root.
#[tauri::command]
#[specta::specta]
pub(crate) async fn fs_stat(
    projects: State<'_, ProjectsState>,
    files: State<'_, Arc<ProjectFiles>>,
    project_id: String,
    path: String,
    live_only: Option<bool>,
) -> Result<FsEntryView, CommandError> {
    let passive = live_only.unwrap_or(false).then(|| files.live_only());
    let files = passive.as_ref().unwrap_or(files.as_ref());
    let scope = resolve_scope(&projects, &project_id)?;
    let entry = files.stat(&scope, &path).await.map_err(fs_error)?;
    Ok(entry.into())
}

/// Reads a file inside a project root. Editable text bytes stream over
/// `on_data` as raw `ArrayBuffer` chunks, never as JSON.
#[tauri::command]
#[specta::specta]
pub(crate) async fn fs_read(
    projects: State<'_, ProjectsState>,
    files: State<'_, Arc<ProjectFiles>>,
    project_id: String,
    path: String,
    encoding: Option<String>,
    on_data: Channel<OutputChunk>,
    live_only: Option<bool>,
) -> Result<FsReadView, CommandError> {
    let passive = live_only.unwrap_or(false).then(|| files.live_only());
    let files = passive.as_ref().unwrap_or(files.as_ref());
    let scope = resolve_scope(&projects, &project_id)?;
    read_in_scope(files, &scope, &path, encoding.as_deref(), &on_data).await
}

pub(crate) async fn read_in_scope(
    files: &ProjectFiles,
    scope: &ProjectScope,
    path: &str,
    encoding: Option<&str>,
    on_data: &Channel<OutputChunk>,
) -> Result<FsReadView, CommandError> {
    let forced = parse_encoding(encoding)?;
    match files.read(scope, path, forced).await.map_err(fs_error)? {
        ReadOutcome::Image { entry, mime, bytes } => {
            stream_bytes(on_data, &bytes)?;
            Ok(FsReadView::Image {
                entry: entry.into(),
                mime: mime.to_owned(),
                byte_length: as_number(bytes.len() as u64),
            })
        }
        ReadOutcome::Text {
            entry,
            bytes,
            encoding,
            bom,
            line_ending,
            mixed_line_endings,
            sha256,
        } => {
            let byte_length = as_number(bytes.len() as u64);
            stream_bytes(on_data, &bytes)?;
            Ok(FsReadView::Text {
                entry: entry.into(),
                encoding: encoding.label().to_owned(),
                bom,
                line_ending: line_ending.into(),
                mixed_line_endings,
                sha256,
                byte_length,
            })
        }
        ReadOutcome::ReadOnlyRange {
            entry,
            range_size,
            encoding,
            encoding_provisional,
            bom,
        } => Ok(FsReadView::ReadOnlyRange {
            bom: bom.into(),
            encoding_provisional,
            encoding: encoding.label().to_owned(),
            entry: entry.into(),
            range_size: as_number(range_size),
        }),
        ReadOutcome::MetadataOnly { entry, reason } => Ok(FsReadView::MetadataOnly {
            entry: entry.into(),
            reason: reason.into(),
        }),
    }
}

/// Reads a bounded byte range of a read-only file up to 100 MiB and streams
/// the raw bytes over `on_data` (`ArrayBuffer`).
#[tauri::command]
#[specta::specta]
#[expect(
    clippy::too_many_arguments,
    reason = "typed IPC arguments include the raw output channel and live-only read policy"
)]
pub(crate) async fn fs_read_range(
    projects: State<'_, ProjectsState>,
    files: State<'_, Arc<ProjectFiles>>,
    project_id: String,
    path: String,
    offset: f64,
    length: f64,
    on_data: Channel<OutputChunk>,
    live_only: Option<bool>,
) -> Result<FsRangeView, CommandError> {
    let passive = live_only.unwrap_or(false).then(|| files.live_only());
    let files = passive.as_ref().unwrap_or(files.as_ref());
    let scope = resolve_scope(&projects, &project_id)?;
    range_in_scope(files, &scope, &path, offset, length, &on_data).await
}

pub(crate) async fn range_in_scope(
    files: &ProjectFiles,
    scope: &ProjectScope,
    path: &str,
    offset: f64,
    length: f64,
    on_data: &Channel<OutputChunk>,
) -> Result<FsRangeView, CommandError> {
    let offset_u64 = parse_u64(offset, "offset")?;
    let len_u64 = parse_u64(length, "length")?;
    let RangeOutcome {
        bom,
        entry,
        offset,
        bytes,
        eof,
    } = files
        .read_range(scope, path, offset_u64, len_u64)
        .await
        .map_err(fs_error)?;
    let length = bytes.len() as u64;
    stream_bytes(on_data, &bytes)?;
    Ok(FsRangeView {
        bom: bom.into(),
        entry: entry.into(),
        offset: as_number(offset),
        length: as_number(length),
        eof,
    })
}

/// Writes UTF-8 LF text bytes received as a raw binary IPC request body
/// (`ArrayBuffer` / `Uint8Array`, metadata in `x-tauminus-fs-write` header)
/// via staged atomic replace.
#[tauri::command]
#[specta::specta]
pub(crate) async fn fs_write(
    projects: State<'_, ProjectsState>,
    files: State<'_, Arc<ProjectFiles>>,
    request: Request<'_>,
) -> Result<FsWriteView, CommandError> {
    let (meta, text) = write_request::<FsWriteMeta>(&request)?;
    let scope = resolve_scope(&projects, &meta.project_id)?;
    let options = write_options(
        meta.encoding.as_deref(),
        meta.bom,
        meta.line_ending,
        meta.replace,
    )?;
    let outcome = files
        .write(&scope, &meta.path, text, options)
        .await
        .map_err(fs_error)?;
    Ok(outcome.into())
}

/// Reads a raw write request: its JSON metadata from the
/// `x-tauminus-fs-write` header and its UTF-8 text from the raw body.
pub(crate) fn write_request<'a, M: serde::de::DeserializeOwned>(
    request: &'a Request<'_>,
) -> Result<(M, &'a str), CommandError> {
    let raw_meta = request
        .headers()
        .get(FS_WRITE_META_HEADER)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| {
            CommandError::new(
                ErrorCode::InvalidArgument,
                format!("missing {FS_WRITE_META_HEADER} header"),
            )
        })?;
    if raw_meta.len() > MAX_WRITE_META_BYTES {
        return Err(CommandError::new(
            ErrorCode::InvalidArgument,
            format!("{FS_WRITE_META_HEADER} header exceeds {MAX_WRITE_META_BYTES} bytes"),
        ));
    }
    let meta: M = serde_json::from_str(raw_meta).map_err(|e| {
        CommandError::new(
            ErrorCode::InvalidArgument,
            format!("invalid {FS_WRITE_META_HEADER} header: {e}"),
        )
    })?;
    let bytes = match request.body() {
        InvokeBody::Raw(bytes) => bytes.as_slice(),
        InvokeBody::Json(_) => {
            return Err(CommandError::new(
                ErrorCode::InvalidArgument,
                "fs_write requires a raw binary body, never JSON",
            ));
        }
    };
    if bytes.len() as u64 > MAX_EDIT_BYTES * 3 {
        return Err(CommandError::new(
            ErrorCode::LimitReached,
            "fs_write body exceeds the raw byte limit",
        ));
    }
    let text = std::str::from_utf8(bytes).map_err(|_| {
        CommandError::new(
            ErrorCode::InvalidArgument,
            "fs_write body must be valid UTF-8 text",
        )
    })?;
    Ok((meta, text))
}

/// The write options a request names. Without an encoding the text is
/// written as UTF-8, and without a line ending as LF.
pub(crate) fn write_options(
    encoding: Option<&str>,
    bom: bool,
    line_ending: Option<LineEndingSpec>,
    replace: bool,
) -> Result<WriteOptions, CommandError> {
    Ok(WriteOptions {
        encoding: parse_encoding(encoding)?.unwrap_or(FileEncoding::Utf8),
        bom,
        line_ending: line_ending.map_or(LineEnding::Lf, Into::into),
        replace,
    })
}

/// Creates a new empty file or directory inside a project root.
#[tauri::command]
#[specta::specta]
pub(crate) async fn fs_create(
    projects: State<'_, ProjectsState>,
    files: State<'_, Arc<ProjectFiles>>,
    project_id: String,
    path: String,
    kind: CreateKindSpec,
) -> Result<FsEntryView, CommandError> {
    let scope = resolve_scope(&projects, &project_id)?;
    let entry = files
        .create(&scope, &path, kind.into())
        .await
        .map_err(fs_error)?;
    Ok(entry.into())
}

/// Renames or moves an entry inside a project root.
#[tauri::command]
#[specta::specta]
pub(crate) async fn fs_rename(
    projects: State<'_, ProjectsState>,
    files: State<'_, Arc<ProjectFiles>>,
    project_id: String,
    from: String,
    to: String,
    replace: bool,
) -> Result<FsEntryView, CommandError> {
    let scope = resolve_scope(&projects, &project_id)?;
    let entry = files
        .rename(&scope, &from, &to, replace)
        .await
        .map_err(fs_error)?;
    Ok(entry.into())
}

/// Copies a regular file inside a project root via staged atomic rename.
#[tauri::command]
#[specta::specta]
pub(crate) async fn fs_copy(
    projects: State<'_, ProjectsState>,
    files: State<'_, Arc<ProjectFiles>>,
    project_id: String,
    from: String,
    to: String,
    replace: bool,
) -> Result<FsEntryView, CommandError> {
    let scope = resolve_scope(&projects, &project_id)?;
    let entry = files
        .copy(&scope, &from, &to, replace)
        .await
        .map_err(fs_error)?;
    Ok(entry.into())
}

pub(crate) fn resolve_scope(
    projects: &ProjectsState,
    project_id: &str,
) -> Result<ProjectScope, CommandError> {
    let id = ProjectId::parse(project_id)
        .map_err(|e| CommandError::new(ErrorCode::InvalidArgument, e.to_string()))?;
    let project = projects
        .projects()?
        .find(&id)
        .map_err(|e| CommandError::new(ErrorCode::NotFound, e.to_string()))?;
    Ok(ProjectScope {
        host: project.host,
        root: project.path,
    })
}

fn parse_encoding(label: Option<&str>) -> Result<Option<FileEncoding>, CommandError> {
    match label {
        None => Ok(None),
        Some(raw) => FileEncoding::parse(raw).map(Some).ok_or_else(|| {
            CommandError::new(
                ErrorCode::InvalidArgument,
                format!("unknown encoding {raw:?}"),
            )
        }),
    }
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "range-checked non-negative finite integer before cast"
)]
pub(crate) fn parse_u64(value: f64, field: &str) -> Result<u64, CommandError> {
    if !value.is_finite() || value < 0.0 || value.fract() != 0.0 || value > 9_007_199_254_740_991.0
    {
        return Err(CommandError::new(
            ErrorCode::InvalidArgument,
            format!("{field} must be a non-negative integer"),
        ));
    }
    Ok(value as u64)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "file sizes and timestamps fit JS safe integers up to 8 PiB"
)]
pub(crate) fn as_number(n: u64) -> f64 {
    n as f64
}

pub(crate) fn stream_bytes(
    channel: &Channel<OutputChunk>,
    bytes: &[u8],
) -> Result<(), CommandError> {
    for chunk in bytes.chunks(CHANNEL_CHUNK) {
        channel
            .send(OutputChunk(chunk.to_vec()))
            .map_err(|e| CommandError::new(ErrorCode::Internal, format!("channel closed: {e}")))?;
    }
    Ok(())
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "used directly as a `Result::map_err` callback"
)]
pub(crate) fn fs_error(error: ProjectFilesError) -> CommandError {
    CommandError::new(fs_error_code(&error), error.to_string())
}

fn fs_error_code(error: &ProjectFilesError) -> ErrorCode {
    match error {
        ProjectFilesError::EscapesRoot
        | ProjectFilesError::InvalidPath(_)
        | ProjectFilesError::InvalidName(_)
        | ProjectFilesError::Encoding(_)
        | ProjectFilesError::IsADirectory => ErrorCode::InvalidArgument,
        ProjectFilesError::TooLargeToEdit | ProjectFilesError::TooLargeToRead => {
            ErrorCode::LimitReached
        }
        ProjectFilesError::PrivateKey
        | ProjectFilesError::BinaryFile
        | ProjectFilesError::NotEligible(_) => ErrorCode::NotAllowed,
        ProjectFilesError::Conflict { .. } => ErrorCode::Stale,
        ProjectFilesError::Gone => ErrorCode::NotFound,
        ProjectFilesError::CleanupFailed { primary, .. } => fs_error_code(primary),
        ProjectFilesError::Fs(fs) => filesystem_error_code(fs),
    }
}

fn filesystem_error_code(error: &FsError) -> ErrorCode {
    match error {
        FsError::NotFound(_) => ErrorCode::NotFound,
        FsError::PermissionDenied(_) | FsError::NotAdmitted(_) => ErrorCode::NotAllowed,
        FsError::AlreadyExists(_) => ErrorCode::AlreadyExists,
        FsError::EscapesRoot | FsError::NotADirectory(_) | FsError::NotAFile(_) => {
            ErrorCode::InvalidArgument
        }
        FsError::CannotReplace { .. } => ErrorCode::CannotReplace,
        FsError::TooManyEntries(_) => ErrorCode::LimitReached,
        FsError::Disconnected(_) => ErrorCode::ConnectFailed,
        FsError::Unsupported(_) => ErrorCode::Unsupported,
        FsError::CrossDevice | FsError::Io(_) => ErrorCode::Internal,
        FsError::WithContext { primary, .. } => filesystem_error_code(primary),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleanup_context_preserves_the_primary_filesystem_error_code() {
        let error = FsError::WithContext {
            primary: Box::new(FsError::EscapesRoot),
            detail: "; could not clean up stage".into(),
        };
        assert_eq!(fs_error_code(&error.into()), ErrorCode::InvalidArgument);
    }

    #[test]
    fn unsupported_project_filesystem_uses_unsupported_error_code() {
        let error = ProjectFilesError::Fs(FsError::Unsupported("unsupported transport".into()));
        assert_eq!(fs_error_code(&error), ErrorCode::Unsupported);
    }
}

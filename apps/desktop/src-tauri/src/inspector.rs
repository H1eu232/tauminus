// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Read-only project Inspector and device-local tree state.

use crate::{
    fs,
    ipc::{CommandError, ErrorCode, OutputChunk},
    projects::ProjectsState,
    settings::StateDb,
};
use serde::{Deserialize, Serialize};
use specta::Type;
use std::sync::Arc;
use tauminus_app::{ProjectFiles, project_git::ProjectGit};
use tauri::{Manager, State, ipc::Channel};

pub(crate) mod pager;

pub(crate) struct GitState(pub Option<Arc<ProjectGit>>);

/// Resolves only effective connection metadata; never reads credentials or opens a link.
#[tauri::command]
#[specta::specta]
pub(crate) async fn inspector_context(
    project_id: String,
    projects: State<'_, ProjectsState>,
    hosts: State<'_, crate::hosts::Hosts>,
    vault: State<'_, Arc<tauminus_app::vault::Vault>>,
    connections: State<'_, Arc<tauminus_app::Connections>>,
    gate: State<'_, crate::sync::Gate>,
) -> Result<String, CommandError> {
    let scope = fs::resolve_scope(&projects, &project_id)?;
    Ok(
        preview_context(&project_id, &scope, &hosts, &vault, &connections, &gate)
            .await?
            .context,
    )
}

struct PreviewLease {
    key: tauminus_app::LiveKey,
    epoch: u64,
    connection: Arc<dyn tauminus_app::ports::SshConnection>,
}

struct PreviewContext {
    context: String,
    lease: Option<PreviewLease>,
}

async fn preview_context(
    project_id: &str,
    scope: &tauminus_app::ProjectScope,
    hosts: &crate::hosts::Hosts,
    vault: &tauminus_app::vault::Vault,
    connections: &tauminus_app::Connections,
    gate: &crate::sync::Gate,
) -> Result<PreviewContext, CommandError> {
    let mut lease = None;
    let context = match &scope.host {
        tauminus_domain::HostRef::Local => String::new(),
        tauminus_domain::HostRef::Saved(id) => {
            let user = tauminus_domain::UserName::parse(&crate::ssh::local_user()?)
                .map_err(unavailable)?;
            let mut key = tauminus_app::LiveKey::resolve(hosts.book()?, id, &user)
                .await
                .map_err(unavailable)?;
            let revisions = gate.sign_in_changes(id, key.identity.as_ref());
            key = key.with_sign_in_sources(revisions);
            gate.check_with(hosts.book()?, id, key.identity.as_ref())
                .await
                .map_err(|error| unavailable(error.message))?;
            let epoch = connections.host_epoch(id);
            let live = connections
                .authorized_live_target_by(&key, epoch)
                .map_err(unavailable)?;
            let mut verified = true;
            if let Some(live) = live {
                lease = Some(PreviewLease {
                    key: key.clone(),
                    epoch,
                    connection: live.connection,
                });
                key.target = live.target;
            } else if let Some(identity) = &key.identity {
                match vault.peek(identity.as_str()).await {
                    Ok(Some(metadata)) => {
                        if let Some(user) = metadata.user {
                            key.target.destination = tauminus_domain::Endpoint::new(
                                tauminus_domain::UserName::parse(&user).map_err(unavailable)?,
                                key.target.destination.host.clone(),
                                key.target.destination.port,
                            )
                            .map_err(unavailable)?;
                        }
                    }
                    _ => verified = false,
                }
            }
            format!(
                "{verified}:{:?}:{:?}:{:?}:{:?}:{:?}",
                key.target.destination,
                key.target.jumps,
                key.target.route,
                key.target.auth,
                key.identity
            )
        }
    };
    let context = tauminus_app::project_git::tree_state_key(project_id, scope, &context);
    Ok(PreviewContext { context, lease })
}

#[derive(Clone, Deserialize, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InspectorReadScope {
    host: Option<String>,
    root: String,
    context: String,
}

impl InspectorReadScope {
    fn check(&self, scope: &tauminus_app::ProjectScope, context: &str) -> Result<(), CommandError> {
        let host = match &scope.host {
            tauminus_domain::HostRef::Local => None,
            tauminus_domain::HostRef::Saved(id) => Some(id.as_str()),
        };
        if self.host.as_deref() != host
            || self.root != scope.root.as_str()
            || self.context != context
        {
            return Err(unavailable("The preview scope changed. Reopen the file."));
        }
        Ok(())
    }

    async fn read(
        &self,
        current: &tauminus_app::ProjectScope,
        context: &str,
        files: &ProjectFiles,
        path: &str,
        channel: &Channel<OutputChunk>,
    ) -> Result<fs::FsReadView, CommandError> {
        self.check(current, context)?;
        fs::read_in_scope(files, current, path, None, channel).await
    }
    async fn range(
        &self,
        current: &tauminus_app::ProjectScope,
        context: &str,
        files: &ProjectFiles,
        path: &str,
        range: &InspectorRange,
        channel: &Channel<OutputChunk>,
    ) -> Result<fs::FsRangeView, CommandError> {
        self.check(current, context)?;
        fs::range_in_scope(files, current, path, range.offset, range.length, channel).await
    }
}

struct ResolvedPreview {
    connection: Option<Arc<dyn tauminus_app::ports::SshConnection>>,
    scope: tauminus_app::ProjectScope,
    context: String,
    files: Arc<ProjectFiles>,
}

const RECONNECT_TO_PREVIEW: &str = "Reconnect before opening the preview.";

async fn resolve_preview<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    project_id: &str,
    reconnect: &'static str,
) -> Result<ResolvedPreview, CommandError> {
    let projects = app.state::<ProjectsState>();
    let scope = fs::resolve_scope(&projects, project_id)?;
    let connections = app.state::<Arc<tauminus_app::Connections>>();
    let snapshot = preview_context(
        project_id,
        &scope,
        &app.state::<crate::hosts::Hosts>(),
        &app.state::<Arc<tauminus_app::vault::Vault>>(),
        &connections,
        &app.state::<crate::sync::Gate>(),
    )
    .await?;
    // Metadata lookup can yield. Reject a root/host swap during that lookup as well.
    let current = fs::resolve_scope(&projects, project_id)?;
    if scope.root != current.root || scope.host != current.host {
        return Err(unavailable("The preview scope changed. Reopen the file."));
    }
    let connection = snapshot
        .lease
        .as_ref()
        .map(|lease| Arc::clone(&lease.connection));
    let files = match &scope.host {
        tauminus_domain::HostRef::Local => Arc::clone(&app.state::<Arc<ProjectFiles>>()),
        tauminus_domain::HostRef::Saved(_) => {
            let lease = snapshot
                .lease
                .ok_or_else(|| CommandError::new(ErrorCode::ConnectFailed, reconnect))?;
            let shared = app.state::<Arc<tauminus_ssh::SshHostFs>>();
            Arc::new(ProjectFiles::new(
                shared.captured(lease.key, lease.epoch, lease.connection),
                Arc::new(fs::CharsetFileCodec),
            ))
        }
    };
    Ok(ResolvedPreview {
        connection,
        scope,
        files,
        context: snapshot.context,
    })
}

#[derive(Deserialize, Type)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub(crate) enum InspectorAction {
    Create {
        path: String,
        entry: fs::CreateKindSpec,
    },
    Rename {
        from: String,
        to: String,
        replace: bool,
    },
    Copy {
        from: String,
        to: String,
        replace: bool,
    },
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn inspector_mutate<R: tauri::Runtime>(
    project_id: String,
    scope: InspectorReadScope,
    action: InspectorAction,
    app: tauri::AppHandle<R>,
) -> Result<u32, CommandError> {
    let current = resolve_preview(&app, &project_id, RECONNECT_TO_PREVIEW).await?;
    scope.check(&current.scope, &current.context)?;
    let files = current.files;
    let scope = current.scope;
    if let InspectorAction::Rename {
        to, replace: false, ..
    }
    | InspectorAction::Copy {
        to, replace: false, ..
    } = &action
        && files.stat(&scope, to).await.is_ok()
    {
        return Err(CommandError::new(
            ErrorCode::AlreadyExists,
            format!("destination already exists: {to}"),
        ));
    }
    match action {
        InspectorAction::Create { path, entry } => {
            files.create(&scope, &path, entry.into()).await.map(|_| 0)
        }
        InspectorAction::Rename { from, to, replace } => {
            files.rename(&scope, &from, &to, replace).await.map(|_| 0)
        }
        InspectorAction::Copy { from, to, replace } => {
            files.copy_tree(&scope, &from, &to, replace).await
        }
    }
    .map_err(fs::fs_error)
}

/// What a save from the editor names: the file, the scope it was read in,
/// how to encode the text, and what it expects to find (ADR 0041).
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InspectorWriteMeta {
    project_id: String,
    scope: InspectorReadScope,
    path: String,
    #[serde(default)]
    encoding: Option<String>,
    #[serde(default)]
    bom: bool,
    #[serde(default)]
    line_ending: Option<fs::LineEndingSpec>,
    /// An automatic save, which the host's policy may refuse.
    #[serde(default)]
    auto: bool,
    /// Absent for Save as, which never replaces a file.
    #[serde(default)]
    expected: Option<ExpectedSpec>,
}

/// A file's identity as a save compares it: size, modification time (seconds
/// since the epoch) and the SHA-256 of its bytes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BaselineView {
    size: f64,
    modified: Option<f64>,
    sha256: String,
}

impl From<tauminus_app::Baseline> for BaselineView {
    fn from(baseline: tauminus_app::Baseline) -> Self {
        Self {
            size: fs::as_number(baseline.size),
            modified: baseline.modified.map(fs::as_number),
            sha256: baseline.sha256,
        }
    }
}

impl BaselineView {
    fn parse(self) -> Result<tauminus_app::Baseline, CommandError> {
        Ok(tauminus_app::Baseline {
            size: fs::parse_u64(self.size, "size")?,
            modified: self
                .modified
                .map(|modified| fs::parse_u64(modified, "modified"))
                .transpose()?,
            sha256: self.sha256,
        })
    }
}

/// What the file must still be for the save to replace it.
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
enum ExpectedSpec {
    /// The baseline in force: the open, the last confirmed save, or the
    /// identity Overwrite approved.
    Baseline(BaselineView),
    /// Nothing at the path: Recreate.
    Missing,
}

/// How a save from the editor ended. A conflict and a missing file are
/// answers the editor offers choices for, not failures of the command.
#[derive(Debug, Clone, Serialize, Type)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum InspectorSaveView {
    /// The host confirmed the write: the new baseline is the entry's size and
    /// time with this hash.
    Saved {
        entry: fs::FsEntryView,
        sha256: String,
        bytes_written: f64,
    },
    /// The file changed since the baseline: what it holds now, which
    /// Overwrite may approve.
    Conflict { observed: BaselineView },
    /// The file is gone: Recreate or Save as.
    Gone,
}

/// Why an automatic save on a saved host does not run (ADR 0041, prod
/// guard). Each ends in a sentence the editor shows before "Your edits are kept".
const AUTO_PRODUCTION: &str = "Auto save is off on a production host. Save by hand";
const AUTO_GUARDED: &str = "Auto save is off on a guarded host. Save by hand";
const AUTO_HELD: &str =
    "Auto save is off until you review this host's changes from another device. Save by hand";
const AUTO_UNREADABLE: &str =
    "The host's policy could not be read, so auto save did not run. Save by hand";
const AUTO_CHANGED: &str =
    "The host's policy changed during the save, so it did not finish. Save by hand";

/// How long an automatic save waits for the host's policy; past it, the
/// answer is no.
const POLICY_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// Decides an automatic save (ADR 0041, steps 2 and 5). This computer has no
/// policy. A saved host allows one only when its guard is off, it is not
/// tagged production, no change from another device waits for review, and
/// its policy could be read in time. The second check also needs the policy
/// revision the first one saw, and the admission, the last word right before
/// the rename, needs it again, read without awaiting.
pub(crate) struct AutoSaveGate<R: tauri::Runtime> {
    app: tauri::AppHandle<R>,
    host: tauminus_domain::HostRef,
    first: std::sync::Mutex<Option<Arc<SaveEligibility>>>,
}

struct SaveEligibility {
    policy: tauminus_domain::PolicyRevision,
    review: crate::sync::SaveReview,
}

impl<R: tauri::Runtime> AutoSaveGate<R> {
    pub(crate) const fn new(app: tauri::AppHandle<R>, host: tauminus_domain::HostRef) -> Self {
        Self {
            app,
            host,
            first: std::sync::Mutex::new(None),
        }
    }

    async fn decide(&self, id: &tauminus_domain::HostId) -> Result<(), &'static str> {
        let hosts = self.app.state::<crate::hosts::Hosts>();
        let book = hosts.book().map_err(|_| AUTO_UNREADABLE)?;
        let policy = book.guard_policy(id).await.map_err(|_| AUTO_UNREADABLE)?;
        if policy.prod {
            return Err(AUTO_PRODUCTION);
        }
        if policy.active {
            return Err(AUTO_GUARDED);
        }
        let review = self
            .app
            .state::<crate::sync::Gate>()
            .save_review(book, id)
            .await
            .map_err(|_| AUTO_HELD)?;
        if !review.current(book, id) {
            return Err(AUTO_CHANGED);
        }
        let mut first = self
            .first
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if first
            .as_ref()
            .is_some_and(|seen| seen.policy != policy.revision)
        {
            return Err(AUTO_CHANGED);
        }
        *first = Some(Arc::new(SaveEligibility {
            policy: policy.revision,
            review,
        }));
        Ok(())
    }
}

impl<R: tauri::Runtime> tauminus_app::SaveGate for AutoSaveGate<R> {
    fn admission(&self) -> tauminus_app::ports::Admission {
        let tauminus_domain::HostRef::Saved(id) = &self.host else {
            return Box::new(|| Ok(()));
        };
        let seen = self
            .first
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let app = self.app.clone();
        let id = id.clone();
        Box::new(move || {
            let hosts = app.state::<crate::hosts::Hosts>();
            let book = hosts.book().map_err(|_| AUTO_UNREADABLE.to_owned())?;
            let seen = seen.ok_or_else(|| AUTO_UNREADABLE.to_owned())?;
            if book.policy_marks().revision(&id) == Some(seen.policy)
                && seen.review.current(book, &id)
            {
                Ok(())
            } else {
                Err(AUTO_CHANGED.to_owned())
            }
        })
    }

    fn check(&self) -> tauminus_app::ports::BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            match &self.host {
                tauminus_domain::HostRef::Local => Ok(()),
                tauminus_domain::HostRef::Saved(id) => {
                    tokio::time::timeout(POLICY_WAIT, self.decide(id))
                        .await
                        .unwrap_or(Err(AUTO_UNREADABLE))
                        .map_err(str::to_owned)
                }
            }
        })
    }
}

/// Saves editor text over the connection and root the file was read from,
/// with the staged replace of `fs_write`. A scope that changed since the read
/// is refused before any I/O, as for a read or a mutation. The text and its
/// metadata arrive as `fs_write`'s do: a raw body and the
/// `x-tauminus-fs-write` header.
///
/// With `expected`, the file is compared with it before staging and again
/// before the rename (ADR 0041). Without it the save never replaces a file:
/// Save as. An automatic save also passes the host's policy twice.
#[tauri::command]
#[specta::specta]
pub(crate) async fn inspector_write<R: tauri::Runtime>(
    request: tauri::ipc::Request<'_>,
    app: tauri::AppHandle<R>,
) -> Result<InspectorSaveView, CommandError> {
    let (meta, text) = fs::write_request::<InspectorWriteMeta>(&request)?;
    let current = resolve_preview(&app, &meta.project_id, "Reconnect before saving.").await?;
    meta.scope.check(&current.scope, &current.context)?;
    let (expected, replace) = match meta.expected {
        None => (tauminus_app::Expected::Anything, false),
        Some(ExpectedSpec::Missing) => (tauminus_app::Expected::Missing, false),
        Some(ExpectedSpec::Baseline(baseline)) => {
            (tauminus_app::Expected::Baseline(baseline.parse()?), true)
        }
    };
    let options = fs::write_options(
        meta.encoding.as_deref(),
        meta.bom,
        meta.line_ending,
        replace,
    )?;
    let gate = meta
        .auto
        .then(|| AutoSaveGate::new(app.clone(), current.scope.host.clone()));
    let saved = current
        .files
        .save(
            &current.scope,
            &meta.path,
            text,
            options,
            &expected,
            gate.as_ref()
                .map(|gate| gate as &dyn tauminus_app::SaveGate),
        )
        .await;
    match saved {
        Ok(outcome) => Ok(InspectorSaveView::Saved {
            entry: outcome.entry.into(),
            sha256: outcome.sha256,
            bytes_written: fs::as_number(outcome.bytes_written),
        }),
        Err(tauminus_app::ProjectFilesError::Conflict { observed }) => {
            Ok(InspectorSaveView::Conflict {
                observed: observed.into(),
            })
        }
        Err(tauminus_app::ProjectFilesError::Gone) => Ok(InspectorSaveView::Gone),
        Err(tauminus_app::ProjectFilesError::NotEligible(reason)) => {
            Err(CommandError::new(ErrorCode::AutoSaveRefused, reason))
        }
        Err(error) => Err(fs::fs_error(error)),
    }
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn inspector_read<R: tauri::Runtime>(
    project_id: String,
    scope: InspectorReadScope,
    path: String,
    on_data: Channel<OutputChunk>,
    app: tauri::AppHandle<R>,
) -> Result<fs::FsReadView, CommandError> {
    let current = resolve_preview(&app, &project_id, RECONNECT_TO_PREVIEW).await?;
    scope
        .read(
            &current.scope,
            &current.context,
            &current.files,
            &path,
            &on_data,
        )
        .await
}

#[derive(Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InspectorRange {
    offset: f64,
    length: f64,
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn inspector_read_range<R: tauri::Runtime>(
    project_id: String,
    scope: InspectorReadScope,
    path: String,
    range: InspectorRange,
    on_data: Channel<OutputChunk>,
    app: tauri::AppHandle<R>,
) -> Result<fs::FsRangeView, CommandError> {
    let current = resolve_preview(&app, &project_id, RECONNECT_TO_PREVIEW).await?;
    scope
        .range(
            &current.scope,
            &current.context,
            &current.files,
            &path,
            &range,
            &on_data,
        )
        .await
}

#[derive(Deserialize, Type)]
pub(crate) struct SearchVersion {
    bom: fs::RangeBom,
    encoding: String,
    size: u32,
    modified: Option<f64>,
}

#[derive(Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SearchPageView {
    matches: Vec<u32>,
    windows1252_matches: Vec<u32>,
    invalid_utf8: bool,
}

/// Scan one bounded range on the backend. The caller can stop between ranges.
/// A short overlap counts matches starting in this range but ending in the next.
#[tauri::command]
#[specta::specta]
pub(crate) async fn inspector_search_range<R: tauri::Runtime>(
    project_id: String,
    scope: InspectorReadScope,
    path: String,
    offset: u32,
    query: String,
    version: SearchVersion,
    app: tauri::AppHandle<R>,
) -> Result<SearchPageView, CommandError> {
    let current = resolve_preview(&app, &project_id, RECONNECT_TO_PREVIEW).await?;
    scope.check(&current.scope, &current.context)?;
    current
        .files
        .search_range(
            &current.scope,
            &path,
            offset,
            &query,
            if version.encoding == "auto" {
                None
            } else {
                Some(
                    tauminus_domain::project_files::FileEncoding::parse(&version.encoding)
                        .ok_or_else(|| unavailable("Invalid range encoding"))?,
                )
            },
            (
                u64::from(version.size),
                version
                    .modified
                    .map(|value| fs::parse_u64(value, "modified"))
                    .transpose()?,
                version.bom.into(),
            ),
        )
        .await
        .map(|page| SearchPageView {
            matches: page.matches,
            windows1252_matches: page.windows1252_matches,
            invalid_utf8: page.invalid_utf8,
        })
        .map_err(fs::fs_error)
}

/// Queue a scoped project file into the selected local folder. The target
/// is never overwritten, including when two jobs select the same name.
#[tauri::command]
#[specta::specta]
pub(crate) async fn inspector_download<R: tauri::Runtime>(
    project_id: String,
    scope: InspectorReadScope,
    path: String,
    app: tauri::AppHandle<R>,
) -> Result<Option<u32>, CommandError> {
    let picker = app.clone();
    let into = tauri::async_runtime::spawn_blocking(move || {
        use tauri_plugin_dialog::DialogExt;
        picker
            .dialog()
            .file()
            .set_title("Download into folder")
            .blocking_pick_folder()
    })
    .await
    .map_err(|e| unavailable(e.to_string()))?;
    let Some(into) = into else { return Ok(None) };
    let into = into.into_path().map_err(|e| unavailable(e.to_string()))?;
    let current = resolve_preview(&app, &project_id, RECONNECT_TO_PREVIEW).await?;
    scope.check(&current.scope, &current.context)?;
    let queue = app.state::<Arc<tauminus_app::Files>>();
    let id = queue.download_project(current.files, current.scope, &path, &into)?;
    u32::try_from(id)
        .map(Some)
        .map_err(|_| unavailable("Too many transfers"))
}

#[derive(Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ChangeView {
    path: String,
    status: String,
}

#[derive(Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InspectorGitView {
    skipped: u32,
    changes: Vec<ChangeView>,
    branch: Option<String>,
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn inspector_git_status(
    project_id: String,
    projects: State<'_, ProjectsState>,
    git: State<'_, GitState>,
) -> Result<InspectorGitView, CommandError> {
    let scope = fs::resolve_scope(&projects, &project_id)?;
    let git = git
        .0
        .as_ref()
        .ok_or_else(|| unavailable("Git is unavailable."))?;
    git.status(&scope)
        .await
        .map(|rows| InspectorGitView {
            skipped: u32::try_from(rows.skipped).unwrap_or(u32::MAX),
            changes: rows
                .changes
                .into_iter()
                .map(|r| ChangeView {
                    path: r.path,
                    status: r.status,
                })
                .collect(),
            branch: rows.branch,
        })
        .map_err(unavailable)
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn inspector_git_diff(
    project_id: String,
    path: String,
    staged: bool,
    on_data: Channel<OutputChunk>,
    projects: State<'_, ProjectsState>,
    git: State<'_, GitState>,
) -> Result<u32, CommandError> {
    let scope = fs::resolve_scope(&projects, &project_id)?;
    let bytes = git
        .0
        .as_ref()
        .ok_or_else(|| unavailable("Git is unavailable."))?
        .diff(&scope, &path, staged)
        .await
        .map_err(unavailable)?;
    fs::stream_bytes(&on_data, &bytes)?;
    u32::try_from(bytes.len()).map_err(|_| unavailable("Diff exceeded its limit."))
}

#[derive(Serialize, Deserialize)]
struct Branches {
    scope: String,
    paths: Vec<String>,
}

const MAX_BRANCH_COUNT: u32 = 512;
const MAX_BRANCH_PATH_BYTES: u32 = 4096;

#[derive(Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BranchSnapshot {
    paths: Vec<String>,
    max_count: u32,
    max_path_bytes: u32,
    max_paths_bytes: u32,
}

fn branch_scope(scope: &tauminus_app::ProjectScope, context: &str) -> String {
    format!("{:?}:{}:{context}", scope.host, scope.root.as_str())
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn inspector_branches_get(
    project_id: String,
    scope_path: String,
    scope_context: String,
    projects: State<'_, ProjectsState>,
    db: State<'_, StateDb>,
) -> Result<BranchSnapshot, CommandError> {
    let scope = fs::resolve_scope(&projects, &project_id)?;
    branches_get(&project_id, &scope_path, &scope_context, &scope, &db).await
}

async fn branches_get(
    project_id: &str,
    scope_path: &str,
    scope_context: &str,
    scope: &tauminus_app::ProjectScope,
    db: &StateDb,
) -> Result<BranchSnapshot, CommandError> {
    if scope_context.len() > 64 * 1024 {
        return Err(unavailable("Host context exceeded its limit."));
    }
    if scope.root.as_str() != scope_path {
        return Err(unavailable("The project folder changed. Reopen its tree."));
    }
    let store = db.store.as_ref().map_err(unavailable)?;
    let saved = store
        .setting(tauminus_app::project_git::tree_state_key(
            project_id,
            scope,
            scope_context,
        ))
        .await
        .map_err(|_| unavailable("The saved tree could not be read."))?;
    let mut record = Branches {
        scope: branch_scope(scope, scope_context),
        paths: Vec::new(),
    };
    // The empty array contributes two bytes. Everything else is fixed for this scope.
    let envelope = serde_json::to_vec(&record).map_err(unavailable)?.len() - 2;
    let max_paths_bytes =
        u32::try_from(tauminus_app::state::MAX_SETTING_BYTES.saturating_sub(envelope))
            .map_err(unavailable)?;
    if let Some(text) = saved {
        let saved: Branches =
            serde_json::from_str(&text).map_err(|_| unavailable("The saved tree is invalid."))?;
        if saved.scope == record.scope {
            record.paths = saved.paths;
        }
    }
    Ok(BranchSnapshot {
        paths: record.paths,
        max_count: MAX_BRANCH_COUNT,
        max_path_bytes: MAX_BRANCH_PATH_BYTES,
        max_paths_bytes,
    })
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn inspector_branches_set(
    project_id: String,
    paths: Vec<String>,
    scope_path: String,
    scope_context: String,
    projects: State<'_, ProjectsState>,
    db: State<'_, StateDb>,
) -> Result<(), CommandError> {
    let scope = fs::resolve_scope(&projects, &project_id)?;
    branches_set(&project_id, paths, &scope_path, &scope_context, &scope, &db).await
}

async fn branches_set(
    project_id: &str,
    paths: Vec<String>,
    scope_path: &str,
    scope_context: &str,
    scope: &tauminus_app::ProjectScope,
    db: &StateDb,
) -> Result<(), CommandError> {
    if scope_context.len() > 64 * 1024 {
        return Err(unavailable("Host context exceeded its limit."));
    }
    if scope.root.as_str() != scope_path {
        return Err(unavailable("The project folder changed. Reopen its tree."));
    }
    if paths.len() > MAX_BRANCH_COUNT as usize
        || paths.iter().any(|p| {
            p.len() > MAX_BRANCH_PATH_BYTES as usize
                || p.starts_with('/')
                || p.split('/').any(|s| s == "..")
        })
    {
        return Err(CommandError::new(
            ErrorCode::InvalidArgument,
            "Too many or invalid open folders.",
        ));
    }
    let text = serde_json::to_string(&Branches {
        scope: branch_scope(scope, scope_context),
        paths,
    })
    .map_err(unavailable)?;
    if text.len() > tauminus_app::state::MAX_SETTING_BYTES {
        return Err(unavailable("The saved tree exceeded its limit."));
    }
    db.store
        .as_ref()
        .map_err(unavailable)?
        .put_setting(
            tauminus_app::project_git::tree_state_key(project_id, scope, scope_context),
            text,
        )
        .await
        .map_err(|_| unavailable("The tree could not be saved."))
}

#[derive(Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LinkTargetView {
    path: String,
    directory: bool,
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn inspector_link_target(
    project_id: String,
    path: String,
    projects: State<'_, ProjectsState>,
    files: State<'_, Arc<ProjectFiles>>,
) -> Result<LinkTargetView, CommandError> {
    let scope = fs::resolve_scope(&projects, &project_id)?;
    let (path, directory) = files
        .live_only()
        .link_target(&scope, &path)
        .await
        .map_err(|e| unavailable(e.to_string()))?;
    Ok(LinkTargetView { path, directory })
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn inspector_reveal(
    project_id: String,
    path: String,
    projects: State<'_, ProjectsState>,
    files: State<'_, Arc<ProjectFiles>>,
) -> Result<(), CommandError> {
    let scope = fs::resolve_scope(&projects, &project_id)?;
    let path = files
        .live_only()
        .reveal_path(&scope, &path)
        .await
        .map_err(|e| unavailable(e.to_string()))?;
    let result = reveal_command(&path)?.spawn();
    let mut child = result.map_err(|_| unavailable("The file manager could not be opened."))?;
    tauri::async_runtime::spawn(async move {
        let _ = child.wait().await;
    });
    Ok(())
}

fn reveal_command(
    path: &tauminus_domain::HostPath,
) -> Result<tokio::process::Command, CommandError> {
    let native_family = if cfg!(windows) {
        tauminus_domain::OsFamily::Windows
    } else {
        tauminus_domain::OsFamily::Posix
    };
    if path.family() != native_family {
        return Err(unavailable(
            "The file path does not match the desktop operating system.",
        ));
    }
    // Fixed executable + arguments: frontend text is never an OS command or shell program.
    #[cfg(windows)]
    let mut command = tokio::process::Command::new(
        std::path::PathBuf::from(
            std::env::var_os("SystemRoot")
                .ok_or_else(|| unavailable("The Windows system folder is unavailable."))?,
        )
        .join("explorer.exe"),
    );
    #[cfg(windows)]
    command.arg(format!("/select,{}", path.as_str().replace('/', "\\")));
    #[cfg(target_os = "macos")]
    let mut command = tokio::process::Command::new("/usr/bin/open");
    #[cfg(target_os = "macos")]
    command.arg("-R").arg(path.as_str());
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut command = tokio::process::Command::new("xdg-open");
    #[cfg(all(unix, not(target_os = "macos")))]
    command.arg(
        std::path::Path::new(path.as_str())
            .parent()
            .unwrap_or_else(|| std::path::Path::new(path.as_str())),
    );
    Ok(command)
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "conversion callback accepts owned errors and borrowed diagnostics"
)]
fn unavailable(reason: impl ToString) -> CommandError {
    CommandError::new(ErrorCode::Unavailable, reason.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };
    use tauminus_domain::{HostPath, HostRef, OsFamily};
    use tauminus_pty::{LocalHost, LocalProjectFs};

    static NEXT: AtomicU64 = AtomicU64::new(0);
    struct Repo(PathBuf);
    impl Repo {
        async fn new() -> Self {
            let dir = std::env::temp_dir().join(format!(
                "tauminus-inspector-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::SeqCst)
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let repo = Self(dir);
            repo.git(&["init", "--quiet"]).await;
            repo.git(&["config", "user.email", "test@example.invalid"])
                .await;
            repo.git(&["config", "user.name", "Inspector test"]).await;
            repo
        }
        async fn git(&self, args: &[&str]) {
            let output = tokio::process::Command::new("git")
                .arg("-C")
                .arg(&self.0)
                .args(args)
                .output()
                .await
                .unwrap();
            assert!(output.status.success(), "git fixture failed");
        }
        fn scope(&self, sub: &str) -> tauminus_app::ProjectScope {
            tauminus_app::ProjectScope {
                host: HostRef::Local,
                root: HostPath::parse(
                    if cfg!(windows) {
                        OsFamily::Windows
                    } else {
                        OsFamily::Posix
                    },
                    self.0.join(sub).to_str().unwrap(),
                )
                .unwrap(),
            }
        }
        fn files() -> Arc<ProjectFiles> {
            Arc::new(ProjectFiles::new(
                Arc::new(crate::LocalOnlyHostFs(Arc::new(LocalProjectFs::new()))),
                Arc::new(fs::CharsetFileCodec),
            ))
        }
        fn reader() -> ProjectGit {
            ProjectGit::new(Arc::new(LocalHost::new()), Self::files())
        }
    }
    impl Drop for Repo {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    mod saved_preview;

    struct CountingPreviewFiles(Arc<std::sync::atomic::AtomicUsize>);
    impl tauminus_app::ports::HostFs for CountingPreviewFiles {
        fn open<'a>(
            &'a self,
            _host: &'a HostRef,
        ) -> tauminus_app::ports::BoxFuture<
            'a,
            Result<Arc<dyn tauminus_app::ports::ProjectFs>, tauminus_app::ports::FsError>,
        > {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {
                Ok(Arc::new(LocalProjectFs::new()) as Arc<dyn tauminus_app::ports::ProjectFs>)
            })
        }
    }

    fn preview_bytes() -> (Channel<OutputChunk>, Arc<std::sync::Mutex<Vec<u8>>>) {
        let bytes = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&bytes);
        (
            Channel::new(move |body| {
                if let tauri::ipc::InvokeResponseBody::Raw(chunk) = body {
                    sink.lock().unwrap().extend(chunk);
                }
                Ok(())
            }),
            bytes,
        )
    }

    #[tokio::test]
    async fn preview_initial_and_range_reject_stale_root_host_and_context_before_io() {
        let first = Repo::new().await;
        let second = Repo::new().await;
        std::fs::write(first.0.join("same.txt"), "first root").unwrap();
        std::fs::write(second.0.join("same.txt"), "replacement root").unwrap();
        let expected = InspectorReadScope {
            host: None,
            root: first.scope("").root.as_str().into(),
            context: "captured".into(),
        };
        let opens = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let files = ProjectFiles::new(
            Arc::new(CountingPreviewFiles(Arc::clone(&opens))),
            Arc::new(fs::CharsetFileCodec),
        );
        for mode in ["initial", "range"] {
            for mismatch in ["root", "host", "context"] {
                let mut scope = if mismatch == "root" {
                    second.scope("")
                } else {
                    first.scope("")
                };
                if mismatch == "host" {
                    scope.host =
                        HostRef::Saved(tauminus_domain::HostId::parse("other-host").unwrap());
                }
                let context = if mismatch == "context" {
                    "replacement"
                } else {
                    "captured"
                };
                let (channel, bytes) = preview_bytes();
                let failed = if mode == "initial" {
                    expected
                        .read(&scope, context, &files, "same.txt", &channel)
                        .await
                        .is_err()
                } else {
                    expected
                        .range(
                            &scope,
                            context,
                            &files,
                            "same.txt",
                            &InspectorRange {
                                offset: 0.0,
                                length: 4.0,
                            },
                            &channel,
                        )
                        .await
                        .is_err()
                };
                assert!(failed, "{mode}: {mismatch}");
                assert_eq!(opens.load(Ordering::SeqCst), 0);
                assert_eq!(bytes.lock().unwrap().len(), 0);
            }
        }
        let (channel, bytes) = preview_bytes();
        assert!(matches!(
            expected
                .read(&first.scope(""), "captured", &files, "same.txt", &channel)
                .await
                .unwrap(),
            fs::FsReadView::Text { .. }
        ));
        assert_eq!(*bytes.lock().unwrap(), b"first root");
        assert!(opens.load(Ordering::SeqCst) > 0);
    }

    #[tokio::test]
    async fn preview_range_uses_captured_root_after_initial_range_metadata() {
        let first = Repo::new().await;
        let second = Repo::new().await;
        std::fs::write(first.0.join("same.txt"), vec![b'a'; 11 * 1024 * 1024]).unwrap();
        std::fs::write(second.0.join("same.txt"), vec![b'b'; 11 * 1024 * 1024]).unwrap();
        let scope = first.scope("");
        let expected = InspectorReadScope {
            host: None,
            root: scope.root.as_str().into(),
            context: "captured".into(),
        };
        let opens = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let files = ProjectFiles::new(
            Arc::new(CountingPreviewFiles(Arc::clone(&opens))),
            Arc::new(fs::CharsetFileCodec),
        );
        let (channel, bytes) = preview_bytes();
        assert!(matches!(
            expected
                .read(&scope, "captured", &files, "same.txt", &channel)
                .await
                .unwrap(),
            fs::FsReadView::ReadOnlyRange { .. }
        ));
        let initial_opens = opens.load(Ordering::SeqCst);
        let range = InspectorRange {
            offset: 0.0,
            length: 4.0,
        };
        assert!(
            expected
                .range(
                    &second.scope(""),
                    "captured",
                    &files,
                    "same.txt",
                    &range,
                    &channel
                )
                .await
                .is_err()
        );
        assert_eq!(opens.load(Ordering::SeqCst), initial_opens);
        assert_eq!(bytes.lock().unwrap().len(), 0);
        assert!(
            expected
                .range(&scope, "captured", &files, "same.txt", &range, &channel)
                .await
                .is_ok()
        );
        assert_eq!(*bytes.lock().unwrap(), b"aaaa");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn mode_only_working_changes_honor_effective_file_mode() {
        use std::os::unix::fs::PermissionsExt as _;
        let repo = Repo::new().await;
        let path = repo.0.join("script");
        std::fs::write(&path, "hi\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        repo.git(&["config", "core.fileMode", "true"]).await;
        repo.git(&["add", "script"]).await;
        repo.git(&["commit", "--quiet", "-m", "mode fixture"]).await;
        for config in [Some("true"), None, Some("false")] {
            if let Some(value) = config {
                repo.git(&["config", "core.fileMode", value]).await;
            } else {
                repo.git(&["config", "--unset", "core.fileMode"]).await;
            }
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            let status = Repo::reader().status(&repo.scope("")).await.unwrap();
            assert_eq!(status.skipped, 0);
            if config == Some("false") {
                assert_eq!(status.changes.len(), 0);
            } else {
                assert_eq!(status.changes.len(), 1);
                assert_eq!(status.changes[0].status, " M");
            }
        }
        repo.git(&["config", "core.fileMode", "true"]).await;
        repo.git(&["add", "script"]).await;
        repo.git(&["commit", "--quiet", "-m", "executable fixture"])
            .await;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let status = Repo::reader().status(&repo.scope("")).await.unwrap();
        assert_eq!(status.changes.len(), 1);
        assert_eq!(status.changes[0].status, " M");
        assert_eq!(status.skipped, 0);
    }

    struct ConfigRace {
        root: PathBuf,
        changed: std::sync::atomic::AtomicBool,
    }
    impl tauminus_app::ports::HostExec for ConfigRace {
        fn run<'a>(
            &'a self,
            host: &'a HostRef,
            request: tauminus_app::ports::ExecRequest,
        ) -> tauminus_app::ports::BoxFuture<
            'a,
            Result<tauminus_app::ports::ExecOutput, tauminus_app::ports::ExecError>,
        > {
            Box::pin(async move {
                if request
                    .argv
                    .iter()
                    .any(|arg| arg == "status" || arg == "ls-files")
                    && !self.changed.swap(true, Ordering::SeqCst)
                {
                    let result = tokio::process::Command::new("git")
                        .arg("-C")
                        .arg(&self.root)
                        .args([
                            "config",
                            "filter.late.clean",
                            "echo raced > marker-ran; cat",
                        ])
                        .output()
                        .await
                        .unwrap();
                    assert!(result.status.success());
                    std::fs::write(
                        self.root.join(".git/info/attributes"),
                        "*.txt filter=late\n",
                    )
                    .unwrap();
                }
                tauminus_app::ports::HostExec::run(&LocalHost::new(), host, request).await
            })
        }
    }

    #[tokio::test]
    async fn adding_a_filter_between_discovery_and_comparison_cannot_execute_it() {
        let repo = Repo::new().await;
        std::fs::write(repo.0.join("a.txt"), "before\n").unwrap();
        repo.git(&["add", "."]).await;
        repo.git(&["commit", "--quiet", "-m", "fixture"]).await;
        std::fs::write(repo.0.join("a.txt"), "after!\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(repo.0.join("a.txt"))
            .unwrap()
            .set_times(
                std::fs::FileTimes::new().set_modified(
                    std::time::SystemTime::now() - std::time::Duration::from_secs(30),
                ),
            )
            .unwrap();
        let race = Arc::new(ConfigRace {
            root: repo.0.clone(),
            changed: std::sync::atomic::AtomicBool::new(false),
        });
        let reader = ProjectGit::new(race.clone(), Repo::files());
        let status = reader.status(&repo.scope("")).await.unwrap();
        assert!(race.changed.load(Ordering::SeqCst));
        assert_eq!(status.changes.len(), 1);
        assert!(
            !repo.0.join("marker-ran").exists(),
            "a concurrent config change executed a helper"
        );
    }

    impl Repo {
        async fn git_may_fail(&self, args: &[&str]) {
            tokio::process::Command::new("git")
                .arg("-C")
                .arg(&self.0)
                .args(args)
                .output()
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn merge_conflicts_become_rows_without_discarding_other_changes() {
        let repo = Repo::new().await;
        std::fs::write(
            repo.0.join("conflict.txt"),
            "base
",
        )
        .unwrap();
        std::fs::write(
            repo.0.join("both-del.txt"),
            "keep
",
        )
        .unwrap();
        repo.git(&["add", "."]).await;
        repo.git(&["commit", "--quiet", "-m", "base"]).await;
        repo.git(&["checkout", "--quiet", "-b", "other"]).await;
        std::fs::write(
            repo.0.join("conflict.txt"),
            "theirs
",
        )
        .unwrap();
        repo.git(&["commit", "--quiet", "-am", "theirs"]).await;
        repo.git(&["checkout", "--quiet", "-"]).await;
        std::fs::write(
            repo.0.join("conflict.txt"),
            "ours
",
        )
        .unwrap();
        repo.git(&["commit", "--quiet", "-am", "ours"]).await;
        repo.git_may_fail(&["merge", "other"]).await;
        std::fs::write(
            repo.0.join("staged.txt"),
            "new
",
        )
        .unwrap();
        repo.git(&["add", "staged.txt"]).await;
        std::fs::write(
            repo.0.join("loose.txt"),
            "untracked
",
        )
        .unwrap();
        let status = Repo::reader().status(&repo.scope("")).await.unwrap();
        let of = |name: &str| {
            status
                .changes
                .iter()
                .find(|c| c.path == name)
                .map(|c| c.status.as_str())
        };
        assert_eq!(of("conflict.txt"), Some("UU"));
        assert_eq!(of("staged.txt"), Some("A "));
        assert_eq!(of("loose.txt"), Some("??"));
    }

    #[tokio::test]
    async fn staged_gitlink_pointer_is_reported_without_inspecting_the_submodule() {
        let repo = Repo::new().await;
        repo.git(&["commit", "--quiet", "--allow-empty", "-m", "first"])
            .await;
        let output = tokio::process::Command::new("git")
            .arg("-C")
            .arg(&repo.0)
            .args(["rev-parse", "HEAD"])
            .output()
            .await
            .unwrap();
        assert!(output.status.success());
        let first = String::from_utf8(output.stdout).unwrap();
        repo.git(&[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{},module", first.trim()),
        ])
        .await;
        repo.git(&["commit", "--quiet", "-m", "record submodule"])
            .await;
        let output = tokio::process::Command::new("git")
            .arg("-C")
            .arg(&repo.0)
            .args(["rev-parse", "HEAD"])
            .output()
            .await
            .unwrap();
        assert!(output.status.success());
        let second = String::from_utf8(output.stdout).unwrap();
        repo.git(&[
            "update-index",
            "--cacheinfo",
            &format!("160000,{},module", second.trim()),
        ])
        .await;
        // A directory that cannot be a file snapshot must never be traversed or hashed.
        std::fs::create_dir(repo.0.join("module")).unwrap();
        let status = Repo::reader().status(&repo.scope("")).await.unwrap();
        assert_eq!(status.changes.len(), 1);
        assert_eq!(status.changes[0].path, "module");
        assert_eq!(status.changes[0].status, "M ");
        assert_eq!(status.skipped, 1);
    }

    struct SlowFs(Arc<dyn tauminus_app::ports::ProjectFs>, std::time::Duration);
    impl tauminus_app::ports::HostFs for SlowFs {
        fn open<'a>(
            &'a self,
            _host: &'a HostRef,
        ) -> tauminus_app::ports::BoxFuture<
            'a,
            Result<Arc<dyn tauminus_app::ports::ProjectFs>, tauminus_app::ports::FsError>,
        > {
            Box::pin(async move {
                tokio::time::sleep(self.1).await;
                Ok(Arc::clone(&self.0))
            })
        }
    }

    #[tokio::test]
    async fn working_file_deadline_returns_partial_status_and_counts_skipped() {
        let repo = Repo::new().await;
        for i in 0..20 {
            std::fs::write(
                repo.0.join(format!("a{i:02}.txt")),
                "base
",
            )
            .unwrap();
        }
        repo.git(&["add", "."]).await;
        repo.git(&["commit", "--quiet", "-m", "base"]).await;
        std::fs::write(
            repo.0.join("a00.txt"),
            "changed content
",
        )
        .unwrap();
        std::fs::File::options()
            .write(true)
            .open(repo.0.join("a00.txt"))
            .unwrap()
            .set_times(
                std::fs::FileTimes::new().set_modified(
                    std::time::SystemTime::now() - std::time::Duration::from_secs(30),
                ),
            )
            .unwrap();
        std::fs::write(
            repo.0.join("staged.txt"),
            "new
",
        )
        .unwrap();
        repo.git(&["add", "staged.txt"]).await;
        std::fs::write(
            repo.0.join("loose.txt"),
            "untracked
",
        )
        .unwrap();
        let slow = ProjectFiles::new(
            Arc::new(SlowFs(
                Arc::new(LocalProjectFs::new()),
                std::time::Duration::from_millis(100),
            )),
            Arc::new(fs::CharsetFileCodec),
        );
        let reader = ProjectGit::new(Arc::new(LocalHost::new()), Arc::new(slow))
            .with_working_budget(std::time::Duration::from_millis(1000));
        let status = reader.status(&repo.scope("")).await.unwrap();
        let of = |name: &str| {
            status
                .changes
                .iter()
                .find(|c| c.path == name)
                .map(|c| c.status.as_str())
        };
        assert_eq!(of("staged.txt"), Some("A "));
        assert_eq!(of("loose.txt"), Some("??"));
        assert_eq!(of("a00.txt"), Some(" M"));
        assert!(status.skipped > 0, "skipped {}", status.skipped);
    }

    #[tokio::test]
    async fn raw_snapshot_diff_preserves_crlf_and_reports_line_ending_only_changes() {
        let repo = Repo::new().await;
        std::fs::write(repo.0.join(".gitattributes"), "a.txt -text\n").unwrap();
        std::fs::write(repo.0.join("a.txt"), b"same\r\nbefore\r\nend\r\n").unwrap();
        repo.git(&["add", "."]).await;
        repo.git(&["commit", "--quiet", "-m", "fixture"]).await;
        std::fs::write(repo.0.join("a.txt"), b"same\r\nafter\r\nend\r\n").unwrap();
        let diff = String::from_utf8(
            Repo::reader()
                .diff(&repo.scope(""), "a.txt", false)
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(diff.contains("-before\r\n+after\r\n"));
        assert!(!diff.contains("-same"));
        std::fs::write(repo.0.join("a.txt"), b"same\nbefore\nend\n").unwrap();
        let diff = String::from_utf8(
            Repo::reader()
                .diff(&repo.scope(""), "a.txt", false)
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(diff.contains("Line endings changed: CRLF -> LF"));
    }

    #[tokio::test]
    async fn raw_status_enforces_total_byte_budget_and_preserves_staged_deletion() {
        let repo = Repo::new().await;
        for i in 0..5 {
            std::fs::write(repo.0.join(format!("f{i}")), vec![b'x'; 2 * 1024 * 1024]).unwrap();
        }
        repo.git(&["add", "."]).await;
        repo.git(&["commit", "--quiet", "-m", "fixture"]).await;
        let status = Repo::reader().status(&repo.scope("")).await.unwrap();
        assert_eq!(status.skipped, 1);
        assert_eq!(status.changes, Vec::new());
        repo.git(&["rm", "--cached", "f0"]).await;
        let status = Repo::reader().status(&repo.scope("")).await.unwrap();
        assert_eq!(
            status
                .changes
                .iter()
                .find(|c| c.path == "f0")
                .unwrap()
                .status,
            "D "
        );
        repo.git(&["update-index", "--skip-worktree", "f1"]).await;
        std::fs::remove_file(repo.0.join("f1")).unwrap();
        let status = Repo::reader().status(&repo.scope("")).await.unwrap();
        assert!(!status.changes.iter().any(|c| c.path == "f1"));
        assert!(status.skipped > 0);
    }

    #[test]
    fn file_manager_argv_preserves_spaces_and_commas_without_shell_interpolation() {
        let family = if cfg!(windows) {
            OsFamily::Windows
        } else {
            OsFamily::Posix
        };
        let path = HostPath::parse(
            family,
            if cfg!(windows) {
                "C:/work/a comma, name.txt"
            } else {
                "/work/a comma, name.txt"
            },
        )
        .unwrap();
        let command = reveal_command(&path).unwrap();
        let mismatched = HostPath::parse(
            if cfg!(windows) {
                OsFamily::Posix
            } else {
                OsFamily::Windows
            },
            if cfg!(windows) {
                "/work/file"
            } else {
                "C:/work/file"
            },
        )
        .unwrap();
        assert!(reveal_command(&mismatched).is_err());
        let command = command.as_std();
        let args = command.get_args().collect::<Vec<_>>();
        #[cfg(windows)]
        {
            assert!(
                command
                    .get_program()
                    .to_string_lossy()
                    .ends_with("explorer.exe")
            );
            assert_eq!(
                args,
                vec![std::ffi::OsStr::new(r"/select,C:\work\a comma, name.txt")]
            );
        }
        #[cfg(target_os = "macos")]
        assert_eq!(
            args,
            vec![
                std::ffi::OsStr::new("-R"),
                std::ffi::OsStr::new(path.as_str())
            ]
        );
        #[cfg(all(unix, not(target_os = "macos")))]
        assert_eq!(args, vec![std::ffi::OsStr::new("/work")]);
    }

    #[tokio::test]
    async fn plain_folder_is_unverified_git_but_files_still_list() {
        let repo = Repo::new().await;
        std::fs::remove_dir_all(repo.0.join(".git")).unwrap();
        std::fs::write(repo.0.join("visible.txt"), "hello").unwrap();
        let scope = repo.scope("");
        assert!(Repo::reader().status(&scope).await.is_err());
        assert!(
            Repo::files()
                .live_only()
                .list(&scope, "")
                .await
                .unwrap()
                .entries
                .iter()
                .any(|e| e.raw_name == "visible.txt")
        );
    }

    #[tokio::test]
    async fn expansion_survives_real_state_db_restart_and_late_old_scope_cannot_overwrite_new() {
        let repo = Repo::new().await;
        let config = repo.0.join("device");
        let scope = repo.scope("");
        {
            let opened = tauminus_store::state::SqliteStateStore::open(&config).unwrap();
            let db = StateDb {
                store: Ok(Arc::new(opened.store)),
                notice: None,
            };
            branches_set(
                "p",
                vec!["src".into(), "src/deep".into()],
                scope.root.as_str(),
                "A",
                &scope,
                &db,
            )
            .await
            .unwrap();
            branches_set(
                "p",
                vec!["other".into()],
                scope.root.as_str(),
                "B",
                &scope,
                &db,
            )
            .await
            .unwrap();
            branches_set(
                "p",
                vec!["late-old".into()],
                scope.root.as_str(),
                "A",
                &scope,
                &db,
            )
            .await
            .unwrap();
            assert!(
                branches_set("p", vec!["bad".into()], "/old-root", "B", &scope, &db)
                    .await
                    .is_err()
            );
            db.store.as_ref().unwrap().make_durable().await.unwrap();
        }
        assert!(config.join("state.db").is_file());
        let opened = tauminus_store::state::SqliteStateStore::open(&config).unwrap();
        let db = StateDb {
            store: Ok(Arc::new(opened.store)),
            notice: None,
        };
        assert_eq!(
            branches_get("p", scope.root.as_str(), "B", &scope, &db)
                .await
                .unwrap()
                .paths,
            vec!["other"]
        );
        assert_eq!(
            branches_get("other-project", scope.root.as_str(), "B", &scope, &db)
                .await
                .unwrap()
                .paths,
            Vec::<String>::new()
        );
    }

    #[tokio::test]
    async fn branch_snapshot_limits_match_storage_at_the_count_and_byte_boundaries() {
        let repo = Repo::new().await;
        let config = repo.0.join("device");
        let scope = repo.scope("");
        let root = scope.root.as_str();
        let context = "quoted \"context\"";
        let opened = tauminus_store::state::SqliteStateStore::open(&config).unwrap();
        let db = StateDb {
            store: Ok(Arc::new(opened.store)),
            notice: None,
        };
        let snapshot = branches_get("count", root, context, &scope, &db)
            .await
            .unwrap();
        let count: Vec<_> = (0..snapshot.max_count)
            .map(|i| format!("dir-{i}"))
            .collect();
        branches_set("count", count.clone(), root, context, &scope, &db)
            .await
            .unwrap();
        let mut too_many = count.clone();
        too_many.push("overflow".into());
        assert!(
            branches_set("count", too_many, root, context, &scope, &db)
                .await
                .is_err()
        );

        let mut bytes = vec![
            "é\"quoted\"".into(),
            "a".repeat(4096),
            "b".repeat(4096),
            "c".repeat(4096),
        ];
        let remaining =
            snapshot.max_paths_bytes as usize - serde_json::to_vec(&bytes).unwrap().len();
        bytes.push("d".repeat(remaining - 3)); // Comma and two quotes.
        assert_eq!(
            serde_json::to_vec(&bytes).unwrap().len(),
            snapshot.max_paths_bytes as usize
        );
        branches_set("bytes", bytes.clone(), root, context, &scope, &db)
            .await
            .unwrap();
        let mut too_large = bytes.clone();
        too_large.last_mut().unwrap().push('d');
        assert!(
            branches_set("bytes", too_large, root, context, &scope, &db)
                .await
                .is_err()
        );
        db.store.as_ref().unwrap().make_durable().await.unwrap();
        drop(db);

        let reopened = tauminus_store::state::SqliteStateStore::open(&config).unwrap();
        let db = StateDb {
            store: Ok(Arc::new(reopened.store)),
            notice: None,
        };
        assert_eq!(
            branches_get("count", root, context, &scope, &db)
                .await
                .unwrap()
                .paths,
            count
        );
        assert_eq!(
            branches_get("bytes", root, context, &scope, &db)
                .await
                .unwrap()
                .paths,
            bytes
        );
    }

    #[tokio::test]
    async fn real_git_status_is_project_scoped_counts_untracked_files_and_never_runs_filters() {
        let repo = Repo::new().await;
        std::fs::create_dir_all(repo.0.join("sub/src")).unwrap();
        std::fs::write(repo.0.join("sub/.gitattributes"), "*.txt filter=marker\n").unwrap();
        std::fs::write(repo.0.join("sub/src/a.txt"), "before\n").unwrap();
        repo.git(&["add", "."]).await;
        repo.git(&["commit", "--quiet", "-m", "fixture"]).await;
        repo.git(&[
            "config",
            "filter.marker.clean",
            "echo side-effect > marker-ran; cat",
        ])
        .await;
        std::fs::write(repo.0.join("sub/src/a.txt"), "after!\n").unwrap();
        std::fs::write(repo.0.join("sub/src/b"), "new\n").unwrap();
        std::fs::write(repo.0.join("sub/src/c"), "new\n").unwrap();
        std::fs::write(repo.0.join("outside"), "outside\n").unwrap();
        let file = std::fs::File::options()
            .write(true)
            .open(repo.0.join("sub/src/a.txt"))
            .unwrap();
        file.set_times(
            std::fs::FileTimes::new()
                .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(2)),
        )
        .unwrap();
        let control = tokio::process::Command::new("git")
            .arg("-C")
            .arg(&repo.0)
            .args(["--no-optional-locks", "status", "--porcelain=v1"])
            .output()
            .await
            .unwrap();
        assert!(control.status.success());
        assert!(repo.0.join("marker-ran").exists());
        std::fs::remove_file(repo.0.join("marker-ran")).unwrap();
        repo.git(&[
            "config",
            "filter.marker.process",
            "echo side-effect > marker-ran",
        ])
        .await;
        let index = std::fs::read(repo.0.join(".git/index")).unwrap();
        let status = Repo::reader().status(&repo.scope("sub")).await.unwrap();
        assert!(status.branch.is_some());
        assert_eq!(status.changes.len(), 3);
        assert!(status.changes.iter().all(|r| r.path.starts_with("src/")));
        assert!(!repo.0.join("marker-ran").exists());
        assert!(!repo.0.join("sub/marker-ran").exists());
        assert_eq!(std::fs::read(repo.0.join(".git/index")).unwrap(), index);
    }

    #[tokio::test]
    async fn real_git_diff_classifies_complete_snapshots_and_rejects_hostile_or_sibling_paths() {
        let repo = Repo::new().await;
        std::fs::create_dir(repo.0.join("sub")).unwrap();
        std::fs::write(repo.0.join("sub/a.txt"), "same\nbefore\nend\n").unwrap();
        std::fs::write(repo.0.join("outside"), "outside secret\n").unwrap();
        std::fs::write(
            repo.0.join("sub/renamed.txt"),
            "-----BEGIN PRIVATE KEY-----\nsecret middle\n-----END PRIVATE KEY-----\n",
        )
        .unwrap();
        repo.git(&["add", "."]).await;
        repo.git(&["commit", "--quiet", "-m", "fixture"]).await;
        std::fs::write(repo.0.join("sub/a.txt"), "same\nafter\nend\n").unwrap();
        std::fs::write(
            repo.0.join("sub/renamed.txt"),
            "-----BEGIN PRIVATE KEY-----\nchanged middle\n-----END PRIVATE KEY-----\n",
        )
        .unwrap();
        let reader = Repo::reader();
        let scope = repo.scope("sub");
        let diff = String::from_utf8(reader.diff(&scope, "a.txt", false).await.unwrap()).unwrap();
        assert!(diff.contains("-before\n+after\n"));
        assert!(!diff.contains("-same"));
        assert!(reader.diff(&scope, "renamed.txt", false).await.is_err());
        assert!(reader.diff(&scope, "nested/id_rsa", false).await.is_err());
        for path in [
            "../outside",
            "/outside",
            "C:/outside",
            "a.txt:secret",
            ":(top)outside",
        ] {
            assert!(reader.diff(&scope, path, false).await.is_err());
        }
        let a = tauminus_app::project_git::tree_state_key("p", &scope, "endpoint A");
        let b = tauminus_app::project_git::tree_state_key("p", &scope, "endpoint B");
        assert_ne!(a, b);
    }

    #[tokio::test]
    async fn local_reveal_is_anchored_and_remote_reveal_is_rejected_before_access() {
        let repo = Repo::new().await;
        std::fs::write(repo.0.join("a comma, name.txt"), "text").unwrap();
        let files = Repo::files();
        let scope = repo.scope("");
        let selected = files
            .reveal_path(&scope, "a comma, name.txt")
            .await
            .unwrap();
        assert!(selected.as_str().ends_with("a comma, name.txt"));
        assert!(files.reveal_path(&scope, "../outside").await.is_err());
        let remote = tauminus_app::ProjectScope {
            host: HostRef::Saved(tauminus_domain::HostId::parse("remote").unwrap()),
            root: scope.root,
        };
        assert!(
            files
                .reveal_path(&remote, "a comma, name.txt")
                .await
                .unwrap_err()
                .to_string()
                .contains("This computer only")
        );
    }
}

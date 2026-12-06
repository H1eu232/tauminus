// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! `~/.ssh/config` in Add host (spec 4.4-R2): the config is read once and
//! shown with what an import would do to each alias; the user chooses some,
//! and the import takes those from the reading they saw, checked again
//! against the hosts as saved then. Reading runs `ssh -G`, which connects
//! nowhere, and an import only saves (spec 20-R5).

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use specta::Type;
use tauminus_app::ports::ImportDeadline;
use tauminus_app::ports::{ConfigHost, SshConfigSource};
use tauminus_app::{ConfigState, HostBook, HostBookError, config_states_in};
use tauminus_domain::MAX_HOSTS;
use tauri::{Manager as _, State};

use crate::hosts::{
    Hosts, ImportResult, SshConfig, import_result_listing, is_bidi_control, listed,
};
use crate::ipc::{CommandError, ErrorCode};

/// The longest alias, user or address shown, and the longest path or reason.
const MAX_NAME: usize = 255;
const MAX_TEXT: usize = 512;
/// A whole reading, from the first file read to the list shown (ADR 0005):
/// past it the reading fails and another may start. An import of the
/// chosen aliases has the same limit, up to the start of its save.
const READ_LIMIT: Duration = Duration::from_secs(30);
/// What is kept of it for marking the aliases against the saved hosts: the
/// files and `ssh -G` runs get the rest.
const MARK_TIME: Duration = Duration::from_secs(2);

/// The reading of `~/.ssh/config` the user last saw.
#[derive(Default)]
pub(crate) struct ConfigImport {
    next: AtomicU32,
    pending: Mutex<Option<Pending>>,
    /// One reading at a time: each runs `ssh -G` for every alias.
    reading: AtomicBool,
    saving: Arc<AtomicBool>,
}

/// The reading shown last, which an import must name by its token.
struct Pending {
    token: u32,
    /// The aliases listed.
    entries: Arc<Vec<ConfigHost>>,
    /// How many aliases the config names, listed or not.
    total: usize,
}

/// Clears [`ConfigImport::reading`] however the reading ends.
struct Reading<'a>(&'a AtomicBool);

impl Drop for Reading<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// One alias of the config, as the user chooses it.
#[derive(Debug, Clone, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SshConfigHost {
    pub(crate) alias: String,
    /// The user it resolves to: the local one when the config names none.
    pub(crate) user: Option<String>,
    /// `HostName`, or the alias when none is set.
    pub(crate) address: String,
    pub(crate) port: u16,
    /// The first `IdentityFile` it resolves to, OpenSSH's default keys when
    /// the config names none.
    pub(crate) identity_file: Option<String>,
    /// How many more it names.
    pub(crate) more_identity_files: u32,
    pub(crate) state: SshConfigState,
}

/// What importing an alias would do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub(crate) enum SshConfigState {
    /// No saved host repeats it.
    New,
    /// A saved host has its name or connects the same way: `label`.
    Added { label: String },
    /// It cannot be saved, and why.
    Problem { reason: String },
}

/// The config as read, for the user to choose from by `token`.
#[derive(Debug, Clone, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SshConfigPreview {
    pub(crate) token: u32,
    /// The first 10 000 aliases, in the config's order.
    pub(crate) hosts: Vec<SshConfigHost>,
    /// How many aliases the config names in all.
    pub(crate) total: u32,
}

/// What an import did, and the same reading shown again after it.
#[derive(Debug, Clone, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SshConfigImported {
    pub(crate) result: ImportResult,
    pub(crate) preview: SshConfigPreview,
    pub(crate) durability_warning: Option<String>,
}

/// Reads `~/.ssh/config` and shows what importing each alias would do.
/// Nothing is saved.
#[tauri::command]
#[specta::specta]
pub(crate) async fn ssh_config_preview(
    import: State<'_, ConfigImport>,
    hosts: State<'_, Hosts>,
    config: State<'_, SshConfig>,
) -> Result<SshConfigPreview, CommandError> {
    let config = config.0.as_ref().ok_or_else(|| {
        CommandError::new(
            ErrorCode::Unavailable,
            "no home directory to read ~/.ssh/config from",
        )
    })?;
    preview(&import, hosts.book()?, config).await
}

/// Imports the aliases at `chosen`, positions in the preview `token`
/// showed, into the "SSH config" group. An alias a saved host now repeats
/// is skipped and reported. If the deadline expires before rename, nothing
/// is saved. An admitted rename returns `None` at the deadline, and `on_settled`
/// carries the complete result once the host book reconciles the write.
#[tauri::command]
#[specta::specta]
pub(crate) async fn hosts_import_ssh_config_chosen<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    token: u32,
    chosen: Vec<u32>,
    on_settled: tauri::ipc::Channel<ImportSettlement>,
) -> Result<Option<SshConfigImported>, CommandError> {
    let saving = Arc::clone(&app.state::<ConfigImport>().saving);
    let deadline = ImportDeadline::from(tokio::time::Instant::now() + READ_LIMIT);
    let finalizing = Arc::clone(&deadline.finalizing);
    run_import(
        saving,
        finalizing,
        async move {
            let import = app.state::<ConfigImport>();
            let hosts = app.state::<Hosts>();
            import_chosen_by(&import, hosts.book()?, token, chosen, deadline).await
        },
        move |settled| {
            let _ = on_settled.send(settled);
        },
    )
    .await
}

#[derive(Serialize, Type)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub(crate) enum ImportSettlement {
    Complete { done: SshConfigImported },
    Failed { error: CommandError },
}

struct Saving(Arc<AtomicBool>);
impl Drop for Saving {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// The task owns the host-book guard through reconciliation, independently
/// of the IPC call or the dialog. Only the store's admitted-rename signal
/// can return a pending result. A second window cannot dispatch another save.
async fn run_import(
    saving: Arc<AtomicBool>,
    finalizing: Arc<tokio::sync::Notify>,
    work: impl Future<Output = Result<SshConfigImported, CommandError>> + Send + 'static,
    settled: impl FnOnce(ImportSettlement) + Send + 'static,
) -> Result<Option<SshConfigImported>, CommandError> {
    if saving.swap(true, Ordering::AcqRel) {
        return Err(CommandError::new(
            ErrorCode::Busy,
            "an SSH config import is already saving",
        ));
    }
    let guard = Saving(saving);
    let mut task = tokio::spawn(async move {
        let _guard = guard;
        work.await
    });
    let joined = |result: Result<_, tokio::task::JoinError>| {
        result.map_err(|error| CommandError::new(ErrorCode::Internal, error.to_string()))?
    };
    tokio::select! {
        biased;
        result = &mut task => joined(result).map(Some),
        () = finalizing.notified() => {
            tokio::spawn(async move {
                settled(match joined(task.await) {
                    Ok(done) => ImportSettlement::Complete { done },
                    Err(error) => ImportSettlement::Failed { error },
                });
            });
            Ok(None)
        }
    }
}

pub(crate) async fn preview(
    import: &ConfigImport,
    book: &HostBook,
    source: &dyn SshConfigSource,
) -> Result<SshConfigPreview, CommandError> {
    if import.reading.swap(true, Ordering::AcqRel) {
        return Err(CommandError::new(
            ErrorCode::Busy,
            "~/.ssh/config is being read already",
        ));
    }
    let _reading = Reading(&import.reading);
    let started = Instant::now();
    let reading = async {
        let listing = source
            .listing(started + READ_LIMIT.saturating_sub(MARK_TIME))
            .await
            .map_err(|error| HostBookError::Config {
                what: source.what().to_owned(),
                error,
            })?;
        let entries = Arc::new(listing.hosts);
        let token = import.next.fetch_add(1, Ordering::Relaxed);
        let listed = &entries[..entries.len().min(MAX_HOSTS)];
        // Against the list as saved now: another window may have added or
        // removed a host since this one loaded it.
        let states = book.config_states(listed).await?;
        let shown = shown(token, &entries, states, listing.total);
        *import
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Pending {
            token,
            entries,
            total: listing.total,
        });
        Ok::<_, CommandError>(shown)
    };
    // Whatever holds the reading, the busy mark goes with the limit.
    tokio::time::timeout(READ_LIMIT, reading)
        .await
        .map_err(|_| {
            CommandError::new(
                ErrorCode::TimedOut,
                format!(
                    "reading {} took longer than {} s",
                    source.what(),
                    READ_LIMIT.as_secs()
                ),
            )
        })?
}

#[cfg(test)]
pub(crate) async fn import_chosen(
    import: &ConfigImport,
    book: &HostBook,
    token: u32,
    chosen: Vec<u32>,
) -> Result<SshConfigImported, CommandError> {
    import_chosen_by(
        import,
        book,
        token,
        chosen,
        (tokio::time::Instant::now() + READ_LIMIT).into(),
    )
    .await
}

async fn import_chosen_by(
    import: &ConfigImport,
    book: &HostBook,
    token: u32,
    mut chosen: Vec<u32>,
    deadline: ImportDeadline,
) -> Result<SshConfigImported, CommandError> {
    if chosen.len() > MAX_HOSTS {
        return Err(CommandError::new(
            ErrorCode::InvalidArgument,
            format!("at most {MAX_HOSTS} hosts are imported at once"),
        ));
    }
    let (entries, total) = import
        .pending
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .filter(|pending| pending.token == token)
        .map(|pending| (Arc::clone(&pending.entries), pending.total))
        .ok_or_else(|| {
            CommandError::new(
                ErrorCode::NotFound,
                "that list is gone: read ~/.ssh/config again",
            )
        })?;
    let shown = entries.len().min(MAX_HOSTS);
    chosen.sort_unstable();
    chosen.dedup();
    let picked = chosen
        .iter()
        .map(|&at| {
            usize::try_from(at)
                .ok()
                .filter(|&at| at < shown)
                .and_then(|at| entries.get(at).cloned())
                .ok_or_else(|| {
                    CommandError::new(
                        ErrorCode::InvalidArgument,
                        format!("no alias {at} in the list shown"),
                    )
                })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let (mut report, inventory) = book
        .import_entries_by(tauminus_app::IMPORT_GROUP, picked, deadline)
        .await
        .map_err(|error| match error {
            HostBookError::TimedOut => CommandError::new(
                ErrorCode::TimedOut,
                format!(
                    "the import took longer than {} s: nothing was saved",
                    READ_LIMIT.as_secs()
                ),
            ),
            other => CommandError::from(other),
        })?;
    // Marked against the list the import left, with no wait for the lock:
    // the save has landed, and the import reports it.
    let states = config_states_in(&inventory, &entries[..shown]);
    Ok(SshConfigImported {
        durability_warning: report.durability_warning.take(),
        // Every skip, as at most 10 000 aliases are chosen.
        result: import_result_listing(report, listed(book), MAX_HOSTS),
        preview: self::shown(token, &entries, states, total),
    })
}

/// The first [`MAX_HOSTS`] of `entries`, each with `states`, what importing
/// it would do now, of `total` the config names.
fn shown(
    token: u32,
    entries: &[ConfigHost],
    states: Vec<ConfigState>,
    total: usize,
) -> SshConfigPreview {
    let listed = &entries[..entries.len().min(MAX_HOSTS)];
    let hosts = listed
        .iter()
        .zip(states)
        .map(|(entry, state)| {
            // As resolved, defaults included; a source that keeps no
            // resolved values shows what it would save.
            let user = entry.resolved.user.as_ref().or(entry.user.as_ref());
            let keys = if entry.resolved.identity_files.is_empty() {
                &entry.identity_files
            } else {
                &entry.resolved.identity_files
            };
            (entry, state, user, keys)
        })
        .map(|(entry, state, user, keys)| SshConfigHost {
            alias: printable(&entry.alias, MAX_NAME),
            user: user.map(|u| printable(u, MAX_NAME)),
            address: printable(&entry.hostname, MAX_NAME),
            port: entry.port.unwrap_or(22),
            identity_file: keys
                .first()
                .map(|path| printable(&path.to_string_lossy(), MAX_TEXT)),
            more_identity_files: u32::try_from(keys.len().saturating_sub(1)).unwrap_or(u32::MAX),
            state: match state {
                ConfigState::New => SshConfigState::New,
                ConfigState::Added(label) => SshConfigState::Added { label },
                ConfigState::Problem(reason) => SshConfigState::Problem {
                    reason: printable(&reason, MAX_TEXT),
                },
            },
        })
        .collect();
    SshConfigPreview {
        token,
        hosts,
        total: u32::try_from(total.max(entries.len())).unwrap_or(u32::MAX),
    }
}

/// `text` without control or reordering characters, cut to `max`
/// characters: a config may hold any text.
fn printable(text: &str, max: usize) -> String {
    let mut shown: String = text
        .chars()
        .filter(|c| !c.is_control() && !is_bidi_control(*c))
        .take(max)
        .collect();
    if text.chars().count() > max {
        shown.push('…');
    }
    shown
}

#[cfg(test)]
mod tests;

// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Composition root: builds the adapters, hands them to the use cases, and
//! exposes the use cases to the webview as IPC commands.

mod agents;
mod clipboard;
mod cloud;
mod commands;
mod config_import;
mod drops;
mod files;
mod fill;
mod forwards;
mod fs;
mod git;
mod history;
mod host_links;
mod host_opens;
mod hosts;
mod import;
mod inspector;
mod inventory;
mod ipc;
mod layout;
mod lifecycle;
mod links;
mod migration_notice;
mod mosh;
mod notices;
mod preflight;
mod preview;
mod projects;
mod recents;
mod recordings;
mod runtime_install;
mod runtime_sessions;
mod secrets;
mod serial;
mod settings;
mod snippets;
mod ssh;
mod sync;
mod telnet;
mod triggers;
mod update;
mod vault;
mod workspaces;
mod zmodem;

use std::sync::Arc;

use tauminus_app::vault::Vault;
use tauminus_app::{
    HostBook, LocalShells, SessionConfig, SessionManager, SnippetBook, SshSessions, TriggerBook,
};
use tauminus_domain::{HostPath, OsFamily};
use tauminus_pty::{LocalHost, LocalProjectFs, NativePtyLauncher, NativeShellFinder};
use tauminus_ssh::{AgentSource, HostKeyStore, OpenSshConfig, RusshConnector, SshHostFs};
use tauminus_store::vault::VaultFile;
use tauminus_store::{
    FileHistoryBackend, FileVaultBackend, JsonHostStore, JsonProjectStore, JsonSnippetStore,
    JsonTriggerStore, OsKeychain,
};
use tauri::Manager;
use tauri::webview::PageLoadEvent;
use tracing_subscriber::EnvFilter;

/// Typed command registry. The same builder serves IPC at runtime and
/// generates `apps/desktop/src/ipc/bindings.ts`.
#[expect(clippy::too_many_lines, reason = "one line per command")]
pub fn specta_builder<R: tauri::Runtime>() -> tauri_specta::Builder<R> {
    tauri_specta::Builder::<R>::new().commands(tauri_specta::collect_commands![
        commands::session_open,
        commands::local_shells,
        preflight::preflight_run,
        preflight::inventory_get,
        inventory::inventory_scan,
        inventory::inventory_herdr_spaces,
        inventory::inventory_sessions_get,
        inventory::inventory_set_mapping,
        preflight::host_default_shell_set,
        runtime_install::host_dependencies_get,
        runtime_install::host_dependencies_check,
        runtime_install::runtime_update_plan,
        runtime_install::runtime_install_plan,
        runtime_install::runtime_install,
        runtime_install::runtime_install_status,
        runtime_install::runtime_install_postpone,
        runtime_install::runtime_install_cancel,
        runtime_install::runtime_install_dismiss,
        runtime_install::runtime_install_recheck,
        commands::session_write,
        fill::session_fill_offer,
        fill::session_fill_password,
        migration_notice::migration_notice_get,
        migration_notice::migration_notice_dismiss,
        runtime_sessions::runtime_attach::<tauri::Wry>,
        runtime_sessions::runtime_create::<tauri::Wry>,
        runtime_sessions::runtime_pane_attach,
        runtime_sessions::runtime_window_new,
        runtime_sessions::runtime_windows,
        runtime_sessions::runtime_window_resolve,
        runtime_sessions::runtime_detach,
        runtime_sessions::runtime_rename::<tauri::Wry>,
        runtime_sessions::runtime_screen_check::<tauri::Wry>,
        runtime_sessions::runtime_herdr_screen::<tauri::Wry>,
        runtime_sessions::runtime_end::<tauri::Wry>,
        runtime_sessions::runtime_herdr_start::<tauri::Wry>,
        zmodem::zmodem_listen,
        zmodem::zmodem_receive,
        zmodem::zmodem_choose::<tauri::Wry>,
        zmodem::zmodem_cancel,
        zmodem::zmodem_reveal,
        commands::session_write_bytes,
        commands::session_resize,
        commands::session_acknowledge,
        commands::session_close,
        ssh::ssh_prompt_reply,
        host_opens::host_open_begin,
        host_opens::host_open_cancel,
        hosts::hosts_list,
        host_links::link_status,
        host_links::link_status_release,
        host_links::link_reconnect,
        host_links::link_cancel,
        host_links::link_disable,
        host_links::link_wake,
        hosts::host_save,
        hosts::host_edit_forward,
        hosts::host_set_favourite,
        hosts::host_test,
        hosts::host_login,
        hosts::host_duplicate,
        hosts::host_move,
        hosts::host_delete,
        hosts::group_save,
        hosts::group_delete,
        hosts::ssh_config_aliases,
        snippets::snippets_list,
        snippets::snippet_save,
        snippets::snippet_delete,
        snippets::snippet_command,
        snippets::host_startup,
        triggers::trigger_sets_list,
        triggers::trigger_set_save,
        triggers::trigger_set_delete,
        projects::projects_list,
        projects::project_add,
        projects::project_rename,
        projects::project_set_path,
        projects::project_remove,
        projects::project_move,
        projects::project_move_relative,
        projects::project_check,
        projects::project_forge,
        projects::forge_avatar,
        projects::project_browse,
        projects::project_check_path,
        projects::project_connect,
        agents::agent_capabilities,
        agents::agent_start,
        agents::plain::agent_open_plain,
        agents::agent_list,
        agents::agent_cancel,
        agents::agent_resume,
        agents::agent_gate_input,
        agents::agent_write_input,
        agents::agent_input_changed,
        agents::agent_seen,
        workspaces::workspace_load,
        workspaces::workspace_named_list,
        workspaces::workspace_named_save,
        workspaces::workspace_named_load,
        workspaces::workspace_named_delete,
        workspaces::workspace_save,
        workspaces::workspace_import_legacy,
        workspaces::workspace_on_close,
        workspaces::workspace_closed,
        layout::layout_open_branches,
        layout::layout_save_open_branches,
        layout::layout_sidebar,
        layout::layout_save_sidebar,
        layout::layout_inspector,
        layout::layout_pane_ratios,
        layout::layout_save_pane_ratios,
        layout::layout_save_inspector,
        recents::recent_projects,
        recents::recent_project_note,
        recents::recent_project_forget,
        triggers::trigger_defaults_save,
        triggers::trigger_pattern_check,
        triggers::trigger_prepare,
        triggers::trigger_scan,
        triggers::trigger_fire,
        notices::trigger_notify,
        telnet::telnet_connect,
        mosh::mosh_connect,
        recordings::recording_start,
        recordings::recording_stop,
        recordings::recordings_active,
        recordings::recordings_list,
        recordings::recording_read,
        recordings::recording_checkpoints,
        recordings::recording_save_checkpoints,
        recordings::recording_bookmarks,
        recordings::recording_save_bookmarks,
        recordings::recording_delete,
        serial::serial_ports,
        serial::serial_open,
        config_import::ssh_config_preview,
        config_import::hosts_import_ssh_config_chosen::<tauri::Wry>,
        import::hosts_import_from::<tauri::Wry>,
        cloud::cloud_preview,
        cloud::cloud_import,
        update::update_version::<tauri::Wry>,
        update::update_check::<tauri::Wry>,
        update::update_install,
        update::update_postpone,
        update::update_restart::<tauri::Wry>,
        ssh::host_connect::<tauri::Wry>,
        forwards::forward_start,
        forwards::forward_stop,
        forwards::forward_apply,
        forwards::forward_check,
        forwards::forward_duplicate,
        forwards::forwards_status::<tauri::Wry>,
        preview::preview_available,
        preview::preview_open,
        preview::preview_navigate,
        preview::preview_reload,
        preview::preview_place,
        preview::preview_close,
        files::sftp_open,
        files::sftp_close,
        files::sftp_list,
        files::sftp_change,
        files::local_list,
        files::local_home,
        files::transfer_download,
        files::transfer_upload,
        files::transfer_copy,
        files::transfers_status,
        files::transfer_cancel,
        files::transfer_cancel_group,
        files::transfer_pause,
        files::transfer_resume,
        files::transfer_retry,
        files::transfers_clear_history,
        files::transfers_ack,
        drops::file_drops,
        hosts::guard_check,
        links::open_link,
        clipboard::clipboard_read_text,
        clipboard::clipboard_write_text,
        clipboard::clipboard_osc52_write,
        clipboard::clipboard_osc52_read,
        clipboard::clipboard_allow_session,
        clipboard::clipboard_allow_host,
        vault::vault_status,
        vault::vault_create,
        vault::vault_unlock,
        vault::vault_unlock_keychain,
        vault::vault_lock,
        vault::vault_touch,
        vault::vault_set_idle,
        vault::vault_change_password,
        vault::vault_set_keychain,
        vault::vault_set_presence,
        vault::identities_list,
        vault::identity_save,
        vault::identity_delete,
        ssh::identity_install,
        history::history_record,
        history::history_recent_commands,
        history::history_search,
        history::history_output,
        history::history_clear,
        sync::sync_status,
        sync::sync_listen,
        sync::sync_create,
        sync::sync_join,
        sync::sync_now,
        sync::sync_leave,
        sync::sync_reviews,
        sync::sync_review_accept,
        sync::sync_choose_folder::<tauri::Wry>,
        settings::settings_list,
        settings::settings_overrides,
        settings::settings_set,
        settings::settings_set_if,
        settings::settings_reset,
        settings::settings_override,
        settings::settings_clear_override,
        settings::settings_reset_group,
        settings::settings_import_legacy,
        settings::settings_settled,
        inspector::inspector_context,
        inspector::inspector_mutate::<tauri::Wry>,
        inspector::inspector_write::<tauri::Wry>,
        inspector::inspector_read::<tauri::Wry>,
        inspector::inspector_read_range::<tauri::Wry>,
        inspector::inspector_search_range::<tauri::Wry>,
        inspector::inspector_download::<tauri::Wry>,
        inspector::pager::inspector_prepare_pager::<tauri::Wry>,
        inspector::inspector_git_status,
        inspector::inspector_git_diff,
        inspector::inspector_branches_get,
        inspector::inspector_branches_set,
        inspector::inspector_reveal,
        inspector::inspector_link_target,
        fs::fs_list,
        fs::fs_stat,
        fs::fs_read,
        fs::fs_read_range,
        fs::fs_write,
        fs::fs_create,
        fs::fs_rename,
        fs::fs_copy,
        git::git_status,
        git::git_diff,
        git::git_stage,
        git::git_unstage,
        git::git_commit,
        lifecycle::app_lifecycle_status::<tauri::Wry>,
        lifecycle::app_lifecycle_watch,
        lifecycle::app_window_minimize::<tauri::Wry>,
        lifecycle::app_window_toggle_maximize::<tauri::Wry>,
        lifecycle::app_window_close_request::<tauri::Wry>,
        lifecycle::app_window_restore::<tauri::Wry>,
        lifecycle::app_quit_request::<tauri::Wry>,
        lifecycle::app_quit_confirm::<tauri::Wry>,
    ])
}

/// Where the app keeps its files and finds the user's.
pub(crate) struct Paths {
    pub(crate) config_dir: std::path::PathBuf,
    /// Data that belongs to this machine and run, such as the preview
    /// webviews' engine files.
    pub(crate) local_data_dir: std::path::PathBuf,
    /// Files the app can fetch again, such as GitHub owner avatars.
    pub(crate) cache_dir: std::path::PathBuf,
    pub(crate) home: Option<std::path::PathBuf>,
    /// The user's downloads folder: files a host sends go to `Tauminus`
    /// in it.
    pub(crate) downloads: Option<std::path::PathBuf>,
}

/// The saved hosts, in `hosts.json`. A damaged file is kept as it is and
/// reported.
fn manage_hosts<R: tauri::Runtime>(app: &tauri::App<R>, config_dir: &std::path::Path) {
    let store = Arc::new(JsonHostStore::new(config_dir.join("hosts.json")));
    let book = tauri::async_runtime::block_on(HostBook::open(Arc::clone(&store) as Arc<_>));
    // What a file of version 16 or older held in the dropped tmux settings.
    let pending = migration_notice::Pending::new(Arc::clone(&store));
    pending.set(store.take_tmux_report());
    app.manage(pending);
    app.manage(match book {
        Ok(book) => hosts::Hosts::Ready(Arc::new(book)),
        Err(e) => {
            // Keep the file as it is; saving now would destroy it.
            tracing::error!(error = %e, "saved hosts unavailable");
            hosts::Hosts::Unavailable(e.to_string())
        }
    });
    // The ~/.ssh/config reading Add host shows, which an import saves from.
    app.manage(config_import::ConfigImport::default());
}

/// The snippet and highlight libraries, each kept as it is and reported
/// when its file cannot be read.
fn manage_libraries<R: tauri::Runtime>(app: &tauri::App<R>, config_dir: &std::path::Path) {
    let store = Arc::new(JsonSnippetStore::new(config_dir.join("snippets.json")));
    let library = tauri::async_runtime::block_on(SnippetBook::open(store));
    app.manage(match library {
        Ok(book) => snippets::Snippets::Ready(Arc::new(book)),
        Err(e) => {
            // Keep the file as it is; saving now would destroy it.
            tracing::error!(error = %e, "saved snippets unavailable");
            snippets::Snippets::Unavailable(e.to_string())
        }
    });
    let store = Arc::new(JsonTriggerStore::new(config_dir.join("triggers.json")));
    let library = tauri::async_runtime::block_on(TriggerBook::open(store));
    app.manage(match library {
        Ok(book) => triggers::Triggers::Ready(Arc::new(book)),
        Err(e) => {
            // Keep the file as it is; saving now would destroy it.
            tracing::error!(error = %e, "saved highlight sets unavailable");
            triggers::Triggers::Unavailable(e.to_string())
        }
    });
}

/// Opens `state.db` once and manages it, then builds the settings book over
/// it and `settings.json`. A file that cannot be read is kept as it is and
/// reported. The book still opens when only `state.db` fails: shared settings
/// work and device settings read their defaults (ADR 0042).
fn manage_settings<R: tauri::Runtime>(app: &tauri::App<R>, config_dir: &std::path::Path) {
    let (store, notice) = match tauminus_store::state::SqliteStateStore::open(config_dir) {
        Ok(opened) => (
            Ok(Arc::new(opened.store) as Arc<dyn tauminus_app::state::StateStore>),
            opened.notice,
        ),
        Err(error) => {
            tracing::error!(%error, "state.db unavailable");
            (Err(error.to_string()), None)
        }
    };
    let shared = Arc::new(tauminus_store::JsonSettingsStore::new(
        config_dir.join("settings.json"),
    ));
    let registry = tauminus_domain::settings::Registry::builtin();
    let device = store.clone();
    app.manage(settings::StateDb { store, notice });
    let opened = tauri::async_runtime::block_on(async {
        match device {
            Ok(state) => tauminus_app::settings::SettingsBook::open(registry, shared, state).await,
            Err(why) => {
                tauminus_app::settings::SettingsBook::open_without_device(registry, shared, why)
                    .await
            }
        }
    });
    app.manage(match opened {
        Ok(book) => {
            let book = Arc::new(book);
            if let hosts::Hosts::Ready(hosts) = &*app.state::<hosts::Hosts>() {
                // Overrides of hosts that no longer exist are dropped.
                let inventory = tauri::async_runtime::block_on(hosts.snapshot());
                if let Err(error) = tauri::async_runtime::block_on(
                    book.retain_hosts(move |h| inventory.host(h).is_some()),
                ) {
                    tracing::warn!(%error, "could not drop overrides of deleted hosts");
                }
                // The next connect of a host reads the Connections settings here.
                hosts.set_link_settings(Arc::clone(&book) as _);
            }
            settings::Settings::Ready(book)
        }
        Err(error) => {
            // Keep the file as it is; saving now could destroy it.
            tracing::error!(%error, "settings unavailable");
            settings::Settings::Unavailable(error.to_string())
        }
    });
}

/// Never fetches: the switch when the settings could not be read.
struct AvatarsOff;

impl tauminus_app::avatars::AvatarSwitch for AvatarsOff {
    fn enabled(&self) -> bool {
        false
    }
}

/// GitHub owner avatars for the project tree, cached in `avatars` under the
/// app cache directory. Show repository avatars turns the fetches on and
/// off; without the settings nothing is fetched.
fn manage_avatars<R: tauri::Runtime>(app: &tauri::App<R>, cache_dir: &std::path::Path) {
    use tauminus_app::avatars::{AvatarSwitch, Avatars};
    let switch: Arc<dyn AvatarSwitch> = match &*app.state::<settings::Settings>() {
        settings::Settings::Ready(book) => Arc::clone(book) as Arc<dyn AvatarSwitch>,
        settings::Settings::Unavailable(_) => Arc::new(AvatarsOff),
    };
    app.manage(Arc::new(Avatars::new(
        Arc::new(tauminus_forge::GithubAvatars::new()),
        Arc::new(tauminus_forge::DiskAvatarCache::new(
            cache_dir.join("avatars"),
        )),
        Arc::new(tauminus_app::ports::SystemClock),
        switch,
    )));
}

/// The current workspace in `state.db`. It reads the saved hosts to tell
/// a pane whose host is gone; without them no pane is marked so.
fn manage_workspaces<R: tauri::Runtime>(app: &tauri::App<R>) {
    let store = app.state::<settings::StateDb>().store.clone();
    let hosts = match &*app.state::<hosts::Hosts>() {
        hosts::Hosts::Ready(book) => Some(Arc::clone(book)),
        hosts::Hosts::Unavailable(_) => None,
    };
    app.manage(match store {
        Ok(state) => workspaces::WorkspacesState::Ready(tauminus_app::workspaces::Workspaces::new(
            state,
            Arc::new(tauminus_store::JsonPaneTrees),
            hosts,
        )),
        Err(why) => workspaces::WorkspacesState::Unavailable(why),
    });
    app.manage(workspaces::CloseGate::default());
}

/// The projects used last on this device, in `state.db`.
fn manage_recents<R: tauri::Runtime>(app: &tauri::App<R>) {
    let store = app.state::<settings::StateDb>().store.clone();
    app.manage(match store {
        Ok(state) => recents::RecentsState::Ready(tauminus_app::recents::Recents::new(state)),
        Err(why) => recents::RecentsState::Unavailable(why),
    });
}

/// The device layout in `state.db`: the open branches of the sidebar tree
/// and the sidebar's form and width.
fn manage_layouts<R: tauri::Runtime>(app: &tauri::App<R>) {
    let store = app.state::<settings::StateDb>().store.clone();
    app.manage(match store {
        Ok(state) => layout::LayoutsState::Ready(tauminus_app::layout::DeviceLayouts::new(
            state,
            Arc::new(tauminus_store::JsonLayouts),
        )),
        Err(why) => layout::LayoutsState::Unavailable(why),
    });
}

/// The projects, in `projects.json`. They need the saved hosts to tell a
/// project whose host is gone, so a damaged `hosts.json` leaves them
/// unavailable too. A damaged `projects.json` is kept as it is.
struct LocalOnlyHostFs(Arc<dyn tauminus_app::ports::ProjectFs>);

impl tauminus_app::ports::HostFs for LocalOnlyHostFs {
    fn open<'a>(
        &'a self,
        host: &'a tauminus_domain::HostRef,
    ) -> tauminus_app::ports::BoxFuture<
        'a,
        Result<Arc<dyn tauminus_app::ports::ProjectFs>, tauminus_app::ports::FsError>,
    > {
        let local = Arc::clone(&self.0);
        Box::pin(async move {
            match host {
                tauminus_domain::HostRef::Local => Ok(local),
                tauminus_domain::HostRef::Saved(id) => {
                    Err(tauminus_app::ports::FsError::Disconnected(id.to_string()))
                }
            }
        })
    }
}

fn manage_projects<R: tauri::Runtime>(
    app: &tauri::App<R>,
    config_dir: &std::path::Path,
    home: Option<&std::path::Path>,
    connections: Arc<tauminus_app::Connections>,
    vault: Arc<Vault>,
) -> Option<Arc<tauminus_app::SshHosts>> {
    let hosts = match &*app.state::<hosts::Hosts>() {
        hosts::Hosts::Ready(book) => Arc::clone(book),
        hosts::Hosts::Unavailable(reason) => {
            app.manage(inspector::GitState(None));
            app.manage(projects::ProjectLogins(None));
            app.manage(preflight::PreflightState(None, None));
            app.manage(runtime_install::InstallState(None));
            app.manage(inventory::InventoryState {
                inventory: None,
                assignments: None,
                access: None,
            });
            app.manage(projects::ProjectsState::Unavailable(format!(
                "the saved hosts could not be read: {reason}"
            )));
            app.manage(Arc::new(tauminus_app::ProjectFiles::new(
                Arc::new(LocalOnlyHostFs(Arc::new(LocalProjectFs::new()))),
                Arc::new(fs::CharsetFileCodec),
            )));
            app.manage(Arc::new(tauminus_app::GitChanges::new(Arc::new(
                LocalHost::new(),
            ))));
            return None;
        }
    };
    let family = if cfg!(windows) {
        OsFamily::Windows
    } else {
        OsFamily::Posix
    };
    let home = home
        .and_then(std::path::Path::to_str)
        .and_then(|text| HostPath::parse(family, text).ok());
    // This computer through the local adapter, a saved host through the
    // shared SSH connection (SFTP for the folder, an exec channel for git).
    let store = Arc::new(JsonProjectStore::new(config_dir.join("projects.json")));
    // The review list guards every saved host used.
    let logins = Arc::new(projects::GatedLogins {
        logins: tauminus_app::BookLogins {
            book: Arc::clone(&hosts),
            vault,
            local_user: ssh::local_user()
                .ok()
                .and_then(|name| tauminus_domain::UserName::parse(&name).ok()),
            // Asked before the identity's credentials are read.
            gate: Some(Arc::new(app.state::<sync::Gate>().inner().clone())),
        },
        gate: app.state::<sync::Gate>().inner().clone(),
    });
    let host_fs = Arc::new(SshHostFs::new(
        Arc::new(LocalProjectFs::new()),
        Arc::clone(&logins) as Arc<dyn tauminus_app::LoginSource>,
        Arc::clone(&connections),
    ));
    app.manage(Arc::clone(&host_fs));
    app.manage(Arc::new(tauminus_app::ProjectFiles::new(
        host_fs,
        Arc::new(fs::CharsetFileCodec),
    )));
    let saved = Arc::new(tauminus_app::SshHosts::new(logins, connections));
    app.manage(Arc::clone(&saved));
    app.manage(projects::ProjectLogins(Some(Arc::clone(&saved))));
    let access = Arc::new(tauminus_app::Routed {
        local: Arc::new(LocalHost::new()),
        saved: Arc::clone(&saved),
    });
    let git = Arc::new(tauminus_app::GitChanges::new(
        Arc::clone(&access) as Arc<dyn tauminus_app::ports::HostExec>
    ));
    app.manage(inspector::GitState(Some(Arc::new(
        tauminus_app::project_git::ProjectGit::new(
            Arc::clone(&access) as Arc<dyn tauminus_app::ports::HostExec>,
            Arc::clone(app.state::<Arc<tauminus_app::ProjectFiles>>().inner()),
        ),
    ))));
    manage_host_discovery(app, &access, &saved, &store, &hosts);
    let opened = tauri::async_runtime::block_on(tauminus_app::Projects::open(
        store,
        Arc::clone(&access) as Arc<dyn tauminus_app::ports::HostFolders>,
        access as Arc<dyn tauminus_app::ports::HostExec>,
        hosts,
        home,
    ));
    app.manage(match opened {
        Ok(projects) => {
            let projects = Arc::new(projects);
            projects
                .attach_scope_fence(Arc::clone(&git) as Arc<dyn tauminus_app::ProjectScopeFence>);
            let current = Arc::downgrade(&projects);
            git.attach_scope_lookup(Arc::new(move |id| {
                let project = current.upgrade()?.find(id).ok()?;
                Some(tauminus_app::ProjectScope {
                    host: project.host,
                    root: project.path,
                })
            }));
            projects::ProjectsState::Ready(projects)
        }
        Err(e) => {
            // Keep the file as it is; saving now would destroy it.
            tracing::error!(error = %e, "saved projects unavailable");
            projects::ProjectsState::Unavailable(e.to_string())
        }
    });
    app.manage(git);
    Some(saved)
}

fn manage_host_discovery<R: tauri::Runtime>(
    app: &tauri::App<R>,
    access: &Arc<tauminus_app::Routed<LocalHost, tauminus_app::SshHosts>>,
    saved: &Arc<tauminus_app::SshHosts>,
    store: &Arc<JsonProjectStore>,
    hosts: &Arc<HostBook>,
) {
    let state_db = app.state::<settings::StateDb>();
    let state_store = state_db.store.as_ref().ok();
    let preflight = state_store.map(|state| {
        (
            Arc::new(tauminus_app::preflight::Preflight::new(
                Arc::clone(access) as Arc<dyn tauminus_app::ports::HostExec>,
                Arc::new(tauminus_store::preflight::StateInventory::new(Arc::clone(
                    state,
                ))),
                Arc::clone(saved) as Arc<dyn tauminus_app::preflight::HostBindings>,
            )),
            Arc::clone(access) as Arc<dyn tauminus_app::ports::HostFolders>,
        )
    });
    // The install use case shares the inventory and reaches a host only through a live link.
    let installs = preflight
        .as_ref()
        .zip(state_store)
        .map(|((preflight, _), state)| {
            let installs = Arc::new(
                tauminus_app::host_install::HostInstalls::new(
                    Arc::new(runtime_install::Leases {
                        saved: Arc::clone(saved),
                        local: Arc::clone(&access.local) as Arc<dyn tauminus_app::ports::HostExec>,
                    }),
                    Arc::new(runtime_install::Guard {
                        book: Arc::clone(hosts),
                    }),
                    Arc::clone(preflight),
                    Arc::new(tauminus_app::ports::SystemClock),
                    // Each run is written to state.db before its first command (ADR 0043).
                    Arc::new(tauminus_store::install_runs::StateInstallRuns::new(
                        Arc::clone(state),
                    )),
                )
                .with_session_scanner(Arc::new(tauminus_runtime::TmuxScanner)),
            );
            // A successful check of a host's runtimes ends the unknown state of an interrupted run.
            installs.observe_checks();
            // A run a stop left open is read back before any plan: its host stays locked.
            tauri::async_runtime::block_on(installs.recover());
            installs
        });
    app.manage(runtime_install::InstallState(installs));
    app.manage(preflight::PreflightState(
        preflight,
        Some(Arc::clone(saved)),
    ));
    let assignments = state_store.map(|state| {
        Arc::new(tauminus_app::inventory::SessionAssignments::new(
            Arc::clone(store) as Arc<dyn tauminus_app::ports::ProjectStore>,
            Arc::clone(state),
        ))
    });
    let inventory = state_store
        .zip(assignments.as_ref())
        .map(|(state, assignments)| {
            Arc::new(tauminus_app::inventory::Inventory::new(
                Arc::new(tauminus_runtime::TmuxScanner),
                Arc::new(tauminus_store::sessions::StateSessions::new(Arc::clone(
                    state,
                ))),
                Arc::clone(saved) as Arc<dyn tauminus_app::preflight::HostBindings>,
                Arc::clone(assignments) as Arc<dyn tauminus_app::inventory::PlacementSource>,
            ))
        });
    app.manage(inventory::InventoryState {
        inventory,
        assignments,
        access: Some(Arc::clone(saved)),
    });
}

/// The saved hosts of a test: the production adapter over a fake connection.
/// When one is managed, the agents are composed over it as they are over the
/// real saved hosts.
#[cfg(test)]
pub(crate) struct TestHosts(pub(crate) Arc<tauminus_app::SshHosts>);

/// The sources the tests put in place of the build's own, when they manage
/// them: a process check, a locator of the guard helper and a journal stream.
/// The retry of a journal reader is short in a test.
#[cfg(test)]
fn test_sources<R: tauri::Runtime>(
    app: &tauri::App<R>,
    mut sources: agents::Sources,
) -> agents::Sources {
    sources.journal_retry = std::time::Duration::from_millis(20);
    if let Some(check) = app.try_state::<Arc<dyn tauminus_app::ports::ProcessCheck>>() {
        sources.process = Some(Arc::clone(&check));
        sources.process_every = std::time::Duration::from_millis(10);
    }
    if let Some(helper) = app.try_state::<Arc<dyn tauminus_app::ports::HelperLocator>>() {
        sources.helper = Arc::clone(&helper);
    }
    if let Some(journal) = app.try_state::<Arc<dyn tauminus_app::ports::AgentEventSource>>() {
        sources.journal = Some(Arc::clone(&journal));
    }
    sources
}

/// The agent sessions of every host. An agent starts in a new tmux session on
/// a saved host through its link, planned from the host check's inventory.
/// Without the saved hosts or the host checks, a start says why it cannot.
fn manage_agents<R: tauri::Runtime>(
    app: &tauri::App<R>,
    sessions: &Arc<SessionManager>,
    saved: Option<&Arc<tauminus_app::SshHosts>>,
) {
    let preflight = app
        .state::<preflight::PreflightState>()
        .0
        .as_ref()
        .map(|(preflight, _)| Arc::clone(preflight));
    // The saved hosts decide, at each start, whether the host takes an agent:
    // the guard is read for the start itself and fences it (ADR 0006).
    if let (Some(saved), hosts::Hosts::Ready(book)) = (saved, &*app.state::<hosts::Hosts>()) {
        saved.set_agent_admission(Arc::clone(book) as Arc<dyn tauminus_app::ports::AgentAdmission>);
    }
    #[cfg(test)]
    let test_hosts = app
        .try_state::<TestHosts>()
        .map(|hosts| Arc::clone(&hosts.0));
    #[cfg(test)]
    let saved = test_hosts.as_ref().or(saved);
    // What reads a host's panes and its hook journal besides an attached pane's
    // screen, all over the saved hosts' own links, which never log in or prompt:
    // the process check; the locator of a guard helper that is already on the
    // host and verified (it plans the hook of a launch and decides whether a
    // journal is read); and the journal stream of that helper. Installing the
    // helper is a user action of its own (ADR 0045) and is not here. Without the
    // saved hosts no helper is known: no hook is planned, no journal is read, and
    // the rows say there is no helper on the host.
    let watched = tauminus_agents::journal::Watched::default();
    let sources = agents::Sources {
        process: saved.map(|saved| Arc::clone(saved) as Arc<dyn tauminus_app::ports::ProcessCheck>),
        process_every: agents::PROCESS_EVERY,
        helper: saved.map_or_else(
            || Arc::new(agents::NoHelperKnown) as Arc<dyn tauminus_app::ports::HelperLocator>,
            |saved| Arc::clone(saved) as Arc<dyn tauminus_app::ports::HelperLocator>,
        ),
        journal: saved
            .map(|saved| Arc::clone(saved) as Arc<dyn tauminus_app::ports::AgentEventSource>),
        journal_retry: agents::JOURNAL_RETRY,
        watched: watched.clone(),
    };
    #[cfg(test)]
    let sources = test_sources(app, sources);
    let helper = Arc::clone(&sources.helper);
    let runtime: Arc<dyn tauminus_app::ports::AgentRuntime> = match (saved, preflight) {
        (Some(saved), Some(preflight)) => Arc::new(
            tauminus_agents::TmuxAgentRuntime::new(
                Arc::new(agents::PreflightInventory(preflight)),
                Arc::clone(saved) as Arc<dyn tauminus_app::ports::AgentTmux>,
            )
            .with_journal(Arc::clone(&helper), watched.clone()),
        ),
        _ => Arc::new(agents::Offline(
            "the saved hosts or their checks could not be read".into(),
        )),
    };
    #[cfg(test)]
    let runtime = match (
        app.try_state::<Arc<dyn tauminus_app::ports::AgentTmux>>(),
        app.try_state::<Arc<dyn tauminus_app::ports::AgentInventory>>(),
    ) {
        (Some(tmux), Some(inventory)) => Arc::new(
            tauminus_agents::TmuxAgentRuntime::new(Arc::clone(&inventory), Arc::clone(&tmux))
                .with_journal(Arc::clone(&helper), watched.clone()),
        ) as Arc<dyn tauminus_app::ports::AgentRuntime>,
        _ => runtime,
    };
    // A guarded host, or one whose guard state cannot be read, starts nothing.
    let runtime: Arc<dyn tauminus_app::ports::AgentRuntime> = match &*app.state::<hosts::Hosts>() {
        hosts::Hosts::Ready(book) => Arc::new(agents::GuardedHostGate::new(
            runtime,
            Arc::clone(book) as Arc<dyn agents::HostGuards>,
        )),
        hosts::Hosts::Unavailable(_) => runtime,
    };
    // What an agent pane shows becomes its status: the screen rules, over the
    // built-in rule sets.
    let screens = Arc::new(tauminus_agents::AgentScreens::new(
        tauminus_agents::rules::RuleBook::built_in(),
        tauri::async_runtime::handle().inner().clone(),
    ));
    app.manage(agents::AgentsState::new(
        Arc::new(tauminus_app::agents::AgentSessions::new(
            runtime,
            Arc::clone(sessions),
            agents::now,
        )),
        screens,
        sources,
    ));
}

fn manage_clipboard_gate<R: tauri::Runtime>(app: &tauri::App<R>, sessions: Arc<SessionManager>) {
    let settings_book = match &*app.state::<settings::Settings>() {
        settings::Settings::Ready(book) => Some(Arc::clone(book)),
        settings::Settings::Unavailable(_) => None,
    };
    app.manage(Arc::new(tauminus_app::clipboard::ClipboardGate::new(
        sessions,
        settings_book,
    )));
}

/// Builds every adapter and use case and hands them to Tauri as state. The
/// app and the IPC tests share it, so a command never asks for state the
/// app does not manage.
pub(crate) fn install<R: tauri::Runtime>(app: &tauri::App<R>, paths: Paths) {
    let Paths {
        config_dir,
        local_data_dir,
        cache_dir,
        home,
        downloads,
    } = paths;
    let sessions = Arc::new(SessionManager::new(SessionConfig::default()));
    let transfers = Arc::new(zmodem::Transfers::default());
    sessions
        .set_transfer_host(Arc::clone(&transfers) as Arc<dyn tauminus_app::ports::TransferHost>);
    app.manage(transfers);
    app.manage(zmodem::Choosing::default());
    app.manage(cloud::Cloud::new(tauminus_cloud::Clis::new()));
    app.manage(zmodem::ReceiveRoot(
        downloads
            .or_else(|| home.as_ref().map(|home| home.join("Downloads")))
            .unwrap_or_else(|| config_dir.join("received"))
            .join("Tauminus"),
    ));
    app.manage(
        LocalShells::new(Arc::new(NativePtyLauncher), Arc::clone(&sessions))
            .with_finder(Arc::new(NativeShellFinder)),
    );
    app.manage(Arc::new(ssh::PromptBroker::default()));
    app.manage(clipboard::Clipboard::default());
    app.manage(notices::Notices::default());

    // Keys the user trusts here go to Tauminus's own file; the user's
    // OpenSSH files are read but never written.
    let remember_in = config_dir.join("known_hosts");
    let store = HostKeyStore::new(HostKeyStore::openssh_files(home.as_deref()), remember_in);
    let connector = RusshConnector::new(store, home.clone(), AgentSource::Environment);
    #[cfg(not(windows))]
    let connector = connector.with_security_key(Arc::new(tauminus_fido::HidSecurityKey::default()));
    let connector: Arc<dyn tauminus_app::ports::SshConnector> = Arc::new(connector);
    #[cfg(test)]
    let connector = app
        .try_state::<Arc<dyn tauminus_app::ports::SshConnector>>()
        .map_or(connector, |injected| Arc::clone(&injected));
    let connections = Arc::new(tauminus_app::Connections::new(Arc::clone(&connector)));
    app.manage(Arc::new(tauminus_app::Files::new(Arc::clone(&connections))));
    app.manage(files::UploadState(config_dir.join("transfers")));
    app.manage(files::Home(home.clone()));
    app.manage(drops::Drops::default());
    let forwards = Arc::new(tauminus_app::Forwards::new(
        Arc::clone(&connections),
        Arc::new(tauminus_ssh::OsPorts),
    ));
    manage_previews(app, &forwards, &local_data_dir);
    app.manage(forwards);
    manage_terminals(app, connector, &sessions);
    let recording_sessions = Arc::clone(&sessions);
    app.manage(Arc::clone(&sessions));

    manage_hosts(app, &config_dir);
    manage_libraries(app, &config_dir);
    manage_settings(app, &config_dir);
    manage_clipboard_gate(app, Arc::clone(&sessions));
    manage_avatars(app, &cache_dir);
    if let Ok(book) = app.state::<settings::Settings>().book() {
        files::apply_settings(book, &app.state::<Arc<tauminus_app::Files>>());
    }
    manage_workspaces(app);
    manage_layouts(app);
    manage_recents(app);
    let vault = open_vault(app, &config_dir);
    manage_history(app, &vault, &config_dir);
    app.manage(Arc::new(tauminus_app::recording::Recordings::new(
        Arc::new(tauminus_store::FileRecordingStore::new(
            config_dir.join("recordings"),
        )),
        Arc::clone(&vault),
        recording_sessions,
    )));
    let trust = open_trust(&config_dir);
    let fill_snippets = match &*app.state::<snippets::Snippets>() {
        snippets::Snippets::Ready(book) => Some(Arc::clone(book)),
        snippets::Snippets::Unavailable(_) => None,
    };
    // Without the review list no saved host's password is typed.
    let fill = match (&*app.state::<hosts::Hosts>(), &trust) {
        (hosts::Hosts::Ready(book), Ok(trust)) => Some(Arc::new(
            tauminus_app::Fill::new(Arc::clone(&sessions), Arc::clone(book), Arc::clone(&vault))
                .with_trust(Arc::clone(trust), fill_snippets),
        )),
        _ => None,
    };
    app.manage(fill::FillState(fill));
    remove_retired_ai_settings(&config_dir);
    let saved_access = manage_sync(
        app,
        &vault,
        &config_dir,
        &trust,
        home.as_deref(),
        Arc::clone(&connections),
    );
    manage_agents(app, &sessions, saved_access.as_ref());
    host_links::manage(app, connections, Arc::clone(&vault), saved_access);
    app.manage(vault);
    let local = ssh::local_user().unwrap_or_default();
    app.manage(hosts::SshConfig(
        home.map(|home| OpenSshConfig::user(home, local)),
    ));
}

/// The preview views of the main window. No preview survives a restart, so
/// what a crash left of them is removed first.
fn manage_previews<R: tauri::Runtime>(
    app: &tauri::App<R>,
    forwards: &Arc<tauminus_app::Forwards>,
    local_data_dir: &std::path::Path,
) {
    let root = local_data_dir.join("preview");
    preview::clear_previews(&root);
    app.manage(Arc::new(tauminus_app::Previews::new(
        Arc::clone(forwards),
        Arc::new(preview::TauriPreviewHost::new(app.handle().clone(), root)),
    )));
}

/// The command history, sealed to the vault.
/// The vault, with the OS's presence check and the password managers'
/// CLIs.
fn open_vault<R: tauri::Runtime>(app: &tauri::App<R>, config_dir: &std::path::Path) -> Arc<Vault> {
    let backend = FileVaultBackend::new(
        VaultFile::new(config_dir.join("vault.json")),
        Arc::new(OsKeychain::new()),
    );
    let presence = Arc::new(tauminus_presence::OsPresence::new());
    // Windows Hello's prompt opens over the app's window.
    #[cfg(windows)]
    if let Some(hwnd) = app
        .get_webview_window("main")
        .and_then(|window| window.hwnd().ok())
    {
        presence.set_window(hwnd.0 as isize);
    }
    let vault = tauri::async_runtime::block_on(async {
        Vault::with_presence(
            Arc::new(backend),
            tauminus_app::vault::DEFAULT_IDLE,
            presence,
        )
    });
    // Secrets from password managers (ADR 0035): read through their own
    // CLIs, and a new reference only once the user allows it. A consent
    // managed already (by tests) stands.
    vault.set_secret_source(Arc::new(tauminus_secrets::ManagerClis::new()));
    app.manage::<secrets::Consent>(Arc::new(secrets::DialogConsent(app.handle().clone())));
    vault
}

fn manage_history<R: tauri::Runtime>(
    app: &tauri::App<R>,
    vault: &Arc<Vault>,
    config_dir: &std::path::Path,
) {
    let history = tauri::async_runtime::block_on(tauminus_app::history::History::new(
        Arc::new(FileHistoryBackend::new(config_dir)),
        Arc::clone(vault),
        tauminus_domain::Retention::default(),
    ));
    app.manage(history);
}

/// The sync review list every use of a saved host checks.
fn open_trust(config_dir: &std::path::Path) -> Result<Arc<tauminus_app::trust::Trust>, String> {
    let store = Arc::new(tauminus_store::JsonTrustStore::new(
        config_dir.join("sync-review.json"),
    ));
    tauri::async_runtime::block_on(tauminus_app::trust::Trust::open(store))
        .map(Arc::new)
        .map_err(|e| {
            tracing::error!(error = %e, "sync review list unavailable");
            e.to_string()
        })
}

/// Sync, and the review list every use of a saved host checks. Without
/// the review list no saved host is used; without the saved lists there is
/// nothing to sync.
fn manage_sync<R: tauri::Runtime>(
    app: &tauri::App<R>,
    vault: &Arc<Vault>,
    config_dir: &std::path::Path,
    trust: &Result<Arc<tauminus_app::trust::Trust>, String>,
    home: Option<&std::path::Path>,
    connections: Arc<tauminus_app::Connections>,
) -> Option<Arc<tauminus_app::SshHosts>> {
    let snippets = match &*app.state::<snippets::Snippets>() {
        snippets::Snippets::Ready(book) => Some(Arc::clone(book)),
        snippets::Snippets::Unavailable(_) => None,
    };
    app.manage(sync::Gate::new(
        trust.clone(),
        snippets.clone(),
        Arc::clone(vault),
    ));
    let saved = manage_projects(app, config_dir, home, connections, Arc::clone(vault));
    let projects = match &*app.state::<projects::ProjectsState>() {
        projects::ProjectsState::Ready(book) => Ok(Arc::clone(book)),
        projects::ProjectsState::Unavailable(reason) => Err(reason.clone()),
    };
    let service = match (&*app.state::<hosts::Hosts>(), &snippets, trust) {
        (hosts::Hosts::Ready(hosts), Some(snippets), Ok(trust)) => {
            Ok(Arc::new(tauminus_app::SyncService::new(
                Arc::clone(vault),
                Arc::clone(hosts),
                Arc::clone(snippets),
                projects,
                Arc::clone(trust),
                Arc::new(tauminus_sync::connector::Connector::new(
                    config_dir.join("sync"),
                )),
                Arc::new(sync::SshKeys),
            )))
        }
        (hosts::Hosts::Unavailable(reason), _, _) => Err(reason.clone()),
        (_, None, _) => Err("the saved snippets could not be read".to_owned()),
        (_, _, Err(reason)) => Err(reason.clone()),
    };
    let state = sync::SyncState::new(service);
    sync::schedule(&state);
    app.manage(lifecycle::LifecycleState::default());
    app.manage(state);
    saved
}

/// The session kinds that reach other machines: serial ports, Telnet,
/// Mosh, tmux sessions, and SSH shells.
fn manage_terminals<R: tauri::Runtime>(
    app: &tauri::App<R>,
    connector: Arc<dyn tauminus_app::ports::SshConnector>,
    sessions: &Arc<SessionManager>,
) {
    app.manage(tauminus_app::SerialSessions::new(
        Arc::new(tauminus_serial::NativeSerialPorts::default()),
        Arc::clone(sessions),
    ));
    app.manage(tauminus_app::TelnetSessions::new(
        Arc::new(tauminus_telnet::TcpTelnetConnector::default()),
        Arc::clone(sessions),
    ));
    app.manage(tauminus_app::MoshSessions::new(
        Arc::clone(&connector),
        Arc::new(tauminus_mosh::NativeMoshClient::new(Arc::new(
            NativePtyLauncher,
        ))),
        Arc::clone(sessions),
    ));
    app.manage(Arc::new(tauminus_app::TmuxSessions::new(Arc::clone(
        sessions,
    ))));
    app.manage(SshSessions::new(connector, Arc::clone(sessions)));
    app.manage(host_opens::PendingOpens::default());
}

/// Deletes `ai.json`, the settings file of the retired AI assistant. A
/// file that is already gone is the normal case.
fn remove_retired_ai_settings(config_dir: &std::path::Path) {
    if let Err(error) = std::fs::remove_file(config_dir.join("ai.json"))
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(%error, "could not remove the retired ai.json");
    }
}

pub fn run() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_env("TAUMINUS_LOG").unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let builder = specta_builder();
    tauri::Builder::default()
        // Called from Rust only (`notices`); the window has none of its
        // permissions.
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(update::Updates::default())
        .invoke_handler(builder.invoke_handler())
        .setup(|app| {
            let paths = Paths {
                config_dir: app.path().app_config_dir()?,
                local_data_dir: app.path().app_local_data_dir()?,
                cache_dir: app.path().app_cache_dir()?,
                home: app.path().home_dir().ok(),
                downloads: app.path().download_dir().ok(),
            };
            let update_staging = paths.local_data_dir.join("updates");
            let updates = app.state::<update::Updates>();
            updates.set_staging_dir(update_staging.clone());
            let _ = update::apply_postponed_on_startup(app.handle(), &updates, &update_staging);
            install(app, paths);
            lifecycle::setup_tray(app);
            let notifier = app.handle().clone();
            app.state::<notices::Notices>()
                .set_show(Box::new(move |title, body| {
                    use tauri_plugin_notification::NotificationExt as _;
                    notifier
                        .notification()
                        .builder()
                        .title(title)
                        .body(body)
                        .show()
                        .map_err(|e| e.to_string())
                }));
            if let Some(window) = app.get_webview_window("main") {
                app.state::<notices::Notices>()
                    .set_focused(window.is_focused().unwrap_or(true));
                let handle = app.handle().clone();
                let this = window.clone();
                window.on_window_event(move |event| {
                    if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                        // Close hides to the tray by default, minimizes on Linux
                        // without a tray, or asks Quit when configured (spec 10-R11).
                        api.prevent_close();
                        lifecycle::handle_close_request(&handle, &this);
                    }
                    if let tauri::WindowEvent::Resized(_) = event
                        && let Ok(maximized) = this.is_maximized()
                    {
                        handle
                            .state::<lifecycle::LifecycleState>()
                            .send(lifecycle::LifecycleEvent::MaximizedChanged { maximized });
                    }
                    if let tauri::WindowEvent::Focused(focused) = event {
                        handle.state::<notices::Notices>().set_focused(*focused);
                        handle
                            .state::<Arc<host_links::SavedLinks>>()
                            .focus(*focused);
                    }
                    if let tauri::WindowEvent::DragDrop(tauri::DragDropEvent::Drop {
                        paths,
                        position,
                    }) = event
                    {
                        // Per drop: the window may have moved to another screen.
                        let scale = this.scale_factor().unwrap_or(1.0);
                        handle.state::<drops::Drops>().dropped(
                            paths,
                            position.x / scale,
                            position.y / scale,
                        );
                    }
                });
            }
            Ok(())
        })
        // A reload or navigation destroys every view, and nothing can attach
        // to the old sessions again. End them instead of leaking shells.
        .on_page_load(|webview, payload| {
            if ends_sessions(webview.label(), payload.event() == PageLoadEvent::Started) {
                // The main page's tabs are gone with it, and their previews.
                let previews = Arc::clone(&webview.state::<Arc<tauminus_app::Previews>>());
                // First, so an open that is still resolving registers nothing.
                previews.page_reloaded();
                tauri::async_runtime::spawn(async move { previews.close_retired().await });
                webview
                    .state::<Arc<host_links::SavedLinks>>()
                    .clear_streams();
                webview.state::<agents::AgentsState>().clear_streams();
                host_opens::page_reloaded(webview);
            }
        })
        .run(tauri::generate_context!())?;
    Ok(())
}

/// Whether a page load ends every terminal session and prompt: only the
/// main webview starting a page. A child webview, such as a preview, loads
/// pages of its own all the time and must leave them alone.
pub(crate) fn ends_sessions(webview_label: &str, started: bool) -> bool {
    started && webview_label == "main"
}

#[cfg(test)]
mod ipc_tests;

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::Path;

    use specta_typescript::Typescript;

    include!("command_names.rs");

    #[test]
    fn only_the_main_webview_starting_a_page_ends_sessions() {
        assert!(super::ends_sessions("main", true));
        assert!(!super::ends_sessions("main", false));
        for n in 1..=8 {
            // A preview loading or reloading keeps terminals and prompts.
            assert!(!super::ends_sessions(&format!("preview-{n}"), true));
        }
        assert!(!super::ends_sessions("other", true));
    }

    fn manifest_dir() -> &'static Path {
        Path::new(env!("CARGO_MANIFEST_DIR"))
    }

    /// Regenerates the TypeScript bindings. CI runs the test suite and then
    /// fails if the committed file differs from the generated one.
    #[test]
    fn export_typescript_bindings() {
        let target = manifest_dir().join("../src/ipc/bindings.ts");
        // REUSE-IgnoreStart
        super::specta_builder::<tauri::Wry>()
            .export(
                Typescript::default().header(
                    "// SPDX-FileCopyrightText: 2026 Tauminus contributors\n\
                     // SPDX-License-Identifier: GPL-3.0-or-later\n\
                     // Generated by `cargo test -p tauminus-desktop`. Do not edit.\n",
                ),
                &target,
            )
            .expect("bindings export");
        // REUSE-IgnoreEnd
    }

    /// The command list in `command_names.rs`, the commands registered with
    /// specta, and the main window's capability must name the same commands.
    #[test]
    fn command_lists_agree() {
        let expected: BTreeSet<String> = COMMANDS.iter().map(ToString::to_string).collect();

        let rendered =
            std::env::temp_dir().join(format!("tauminus-bindings-{}.ts", std::process::id()));
        super::specta_builder::<tauri::Wry>()
            .export(Typescript::default(), &rendered)
            .expect("bindings render");
        let bindings = std::fs::read_to_string(&rendered).expect("rendered bindings");
        let _ = std::fs::remove_file(&rendered);
        // Commands returning `Result` render as `__TAURI_INVOKE("name"`, the
        // others as `__TAURI_INVOKE<T>("name"`.
        let registered: BTreeSet<String> = bindings
            .split("__TAURI_INVOKE")
            .skip(1)
            .filter_map(|rest| rest.split_once("(\"").map(|(_, name)| name))
            .filter_map(|rest| rest.split('"').next())
            .map(ToString::to_string)
            .collect();
        assert_eq!(registered, expected, "specta registry vs command_names.rs");

        let capability = std::fs::read_to_string(manifest_dir().join("capabilities/main.json"))
            .expect("capability file");
        // Plugins' permissions (`name:...`) give the webview commands this
        // list does not name: notifications are raised from Rust only.
        let parsed: serde_json::Value = serde_json::from_str(&capability).expect("capability JSON");
        let permissions = parsed["permissions"].as_array().expect("a permission list");
        for permission in permissions {
            let name = permission.as_str().expect("permissions by name");
            assert!(
                name.starts_with("allow-"),
                "capabilities/main.json grants {name}, which is no app command"
            );
        }
        let granted: BTreeSet<String> = capability
            .split("\"allow-")
            .skip(1)
            .filter_map(|rest| rest.split('"').next())
            .map(|name| name.replace('-', "_"))
            .collect();
        assert_eq!(
            granted, expected,
            "capabilities/main.json vs command_names.rs"
        );
    }
}

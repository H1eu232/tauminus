// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Composition root: builds the adapters, hands them to the use cases, and
//! exposes the use cases to the webview as IPC commands.

mod clipboard;
mod cloud;
mod commands;
mod drops;
mod files;
mod fill;
mod forwards;
mod history;
mod host_links;
mod host_opens;
mod hosts;
mod import;
mod ipc;
mod layout;
mod links;
mod mosh;
mod notices;
mod preview;
mod projects;
mod recordings;
mod secrets;
mod serial;
mod settings;
mod snippets;
mod ssh;
mod sync;
mod telnet;
mod tmux;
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
use tauminus_pty::{LocalHost, NativePtyLauncher, NativeShellFinder};
use tauminus_ssh::{AgentSource, HostKeyStore, OpenSshConfig, RusshConnector};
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
        commands::session_write,
        fill::session_fill_offer,
        fill::session_fill_password,
        tmux::tmux_open::<tauri::Wry>,
        tmux::tmux_pane_attach,
        tmux::tmux_new_window,
        tmux::tmux_detach,
        zmodem::zmodem_listen,
        zmodem::zmodem_receive,
        zmodem::zmodem_choose::<tauri::Wry>,
        zmodem::zmodem_cancel,
        zmodem::zmodem_reveal,
        commands::session_write_bytes,
        commands::session_resize,
        commands::session_acknowledge,
        commands::session_close,
        ssh::ssh_open,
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
        workspaces::workspace_load,
        workspaces::workspace_save,
        workspaces::workspace_import_legacy,
        workspaces::workspace_on_close,
        workspaces::workspace_closed,
        layout::layout_open_branches,
        layout::layout_save_open_branches,
        layout::layout_sidebar,
        layout::layout_save_sidebar,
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
        hosts::hosts_import_ssh_config,
        import::hosts_import_from::<tauri::Wry>,
        cloud::cloud_preview,
        cloud::cloud_import,
        update::update_check::<tauri::Wry>,
        update::update_install::<tauri::Wry>,
        ssh::host_connect::<tauri::Wry>,
        forwards::forward_start,
        forwards::forward_stop,
        forwards::forward_apply,
        forwards::forward_check,
        forwards::forward_duplicate,
        forwards::forwards_status,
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
        settings::settings_set,
        settings::settings_set_if,
        settings::settings_reset,
        settings::settings_override,
        settings::settings_clear_override,
        settings::settings_reset_group,
        settings::settings_import_legacy,
        settings::settings_settled,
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
    let book = tauri::async_runtime::block_on(HostBook::open(store));
    app.manage(match book {
        Ok(book) => hosts::Hosts::Ready(Arc::new(book)),
        Err(e) => {
            // Keep the file as it is; saving now would destroy it.
            tracing::error!(error = %e, "saved hosts unavailable");
            hosts::Hosts::Unavailable(e.to_string())
        }
    });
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
            // Overrides of hosts that no longer exist are dropped.
            if let hosts::Hosts::Ready(hosts) = &*app.state::<hosts::Hosts>() {
                let inventory = tauri::async_runtime::block_on(hosts.snapshot());
                if let Err(error) = tauri::async_runtime::block_on(
                    book.retain_hosts(move |h| inventory.host(h).is_some()),
                ) {
                    tracing::warn!(%error, "could not drop overrides of deleted hosts");
                }
            }
            settings::Settings::Ready(Arc::new(book))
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
            app.manage(projects::ProjectsState::Unavailable(format!(
                "the saved hosts could not be read: {reason}"
            )));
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
        },
        gate: app.state::<sync::Gate>().inner().clone(),
    });
    let saved = Arc::new(tauminus_app::SshHosts::new(logins, connections));
    app.manage(Arc::clone(&saved));
    let access = Arc::new(tauminus_app::Routed {
        local: Arc::new(LocalHost::new()),
        saved: Arc::clone(&saved),
    });
    let opened = tauri::async_runtime::block_on(tauminus_app::Projects::open(
        store,
        Arc::clone(&access) as Arc<dyn tauminus_app::ports::HostFolders>,
        access as Arc<dyn tauminus_app::ports::HostExec>,
        hosts,
        home,
    ));
    app.manage(match opened {
        Ok(projects) => projects::ProjectsState::Ready(Arc::new(projects)),
        Err(e) => {
            // Keep the file as it is; saving now would destroy it.
            tracing::error!(error = %e, "saved projects unavailable");
            projects::ProjectsState::Unavailable(e.to_string())
        }
    });
    Some(saved)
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
    let fill_sessions = Arc::clone(&sessions);
    app.manage(sessions);

    manage_hosts(app, &config_dir);
    manage_libraries(app, &config_dir);
    manage_settings(app, &config_dir);
    manage_avatars(app, &cache_dir);
    if let Ok(book) = app.state::<settings::Settings>().book() {
        files::apply_settings(book, &app.state::<Arc<tauminus_app::Files>>());
    }
    manage_workspaces(app);
    manage_layouts(app);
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
            tauminus_app::Fill::new(fill_sessions, Arc::clone(book), Arc::clone(&vault))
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
    app.manage(state);
    saved
}

/// The session kinds that reach other machines: serial ports, Telnet,
/// Mosh, tmux tabs, and SSH shells.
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
            install(app, paths);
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
                        // Every request waits for the save: the first asks
                        // the view to send its last change, writes what is
                        // pending and then closes the window; a request made
                        // meanwhile changes nothing.
                        api.prevent_close();
                        let Some(asked) = handle.state::<workspaces::CloseGate>().begin() else {
                            return;
                        };
                        let handle = handle.clone();
                        let window = this.clone();
                        tauri::async_runtime::spawn(async move {
                            if asked {
                                handle
                                    .state::<workspaces::CloseGate>()
                                    .answered(workspaces::CLOSE_WAIT)
                                    .await;
                            }
                            if let workspaces::WorkspacesState::Ready(workspaces) =
                                &*handle.state::<workspaces::WorkspacesState>()
                                && let Err(error) = workspaces.flush().await
                            {
                                tracing::warn!(%error, "the workspace could not be saved");
                            }
                            if let Err(error) = window.destroy() {
                                tracing::warn!(%error, "the window could not be closed");
                            }
                        });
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

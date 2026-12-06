// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Window lifecycle, system tray, and Quit handshake (spec 10-R11, 10-R12, 10-R13).
//!
//! Close hides the main window to the system tray by default, keeping every
//! session, agent, transfer, and forward running. On Linux without a usable
//! tray host, Close falls back to minimizing the window and Settings reports
//! it. Quit is always its own action and opens the Quit impact dialog in the
//! view before flushing the workspace and exiting.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use specta::Type;
use tauminus_domain::settings::Value;
use tauri::ipc::Channel;
use tauri::menu::{MenuBuilder, MenuItemBuilder};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{App, AppHandle, Manager, Runtime, State, WebviewWindow};

use crate::ipc::{CommandError, ErrorCode};
use crate::settings::Settings;
use crate::workspaces;

/// Identifier for the application's system tray icon.
pub(crate) const TRAY_ID: &str = "main-tray";
/// Tray menu item that restores and focuses the main window.
pub(crate) const TRAY_MENU_SHOW: &str = "tray.show";
/// Tray menu item that opens the Quit confirmation dialog.
pub(crate) const TRAY_MENU_QUIT: &str = "tray.quit";
/// Maximum wait for an individual Linux tray probe step (D-Bus, `KScreen`, or X11).
#[cfg_attr(
    not(any(target_os = "linux", test)),
    allow(dead_code, reason = "Linux tray probe step timeout")
)]
pub(crate) const TRAY_PROBE_TIMEOUT: Duration = Duration::from_millis(500);
/// Overall deadline for a full Linux tray probe (used by both the background
/// monitor and tray-directed Close/Minimize actions), large enough to cover
/// sequential D-Bus + `KScreen` phases while keeping stalled probes bounded.
#[cfg_attr(
    not(any(target_os = "linux", test)),
    allow(dead_code, reason = "Linux full tray probe timeout")
)]
pub(crate) const TRAY_FULL_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Chosen `workspace.closeButton` setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CloseSetting {
    Tray,
    Quit,
}

/// Chosen `workspace.minimizeButton` setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MinimizeSetting {
    Taskbar,
    Tray,
}

/// Effective action taken when the user presses Close.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CloseAction {
    HideToTray,
    AskQuit,
    /// Linux without a usable tray host: keep the app running by minimizing instead of hiding.
    MinimizeFallback,
}

/// Effective action taken when the user presses Minimize.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MinimizeAction {
    Taskbar,
    HideToTray,
}

/// Tray menu action parsed from a menu item id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TrayMenuAction {
    Show,
    Quit,
}

/// State of the `StatusNotifierWatcher` service on the Linux session D-Bus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(
    not(any(target_os = "linux", test)),
    allow(dead_code, reason = "Linux StatusNotifier states")
)]
pub(crate) enum SniWatcherState {
    /// No `StatusNotifierWatcher` owns the D-Bus name.
    Absent,
    /// A watcher is running (e.g. KDE Plasma without a System Tray widget),
    /// but `IsStatusNotifierHostRegistered` is `false`.
    WatcherWithoutHost,
    /// A watcher is running and at least one display host is registered.
    HostRegistered,
}

/// State of the legacy X11 `XEmbed` system tray selection on Linux.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(
    not(any(target_os = "linux", test)),
    allow(dead_code, reason = "Linux XEmbed tray variants")
)]
pub(crate) enum XEmbedTray {
    /// No window owns `_NET_SYSTEM_TRAY_S<screen>`.
    Absent,
    /// Owned by an XEmbed-to-SNI proxy (such as KDE's `xembedsniproxy`), which
    /// cannot display icons on its own without a registered SNI host.
    SniProxy,
    /// Owned by a standalone legacy system tray.
    Standalone,
}

/// Resolves what Close does given the user's setting and whether a usable tray host exists.
pub(crate) const fn decide_close(setting: CloseSetting, tray_available: bool) -> CloseAction {
    match setting {
        CloseSetting::Quit => CloseAction::AskQuit,
        CloseSetting::Tray if tray_available => CloseAction::HideToTray,
        CloseSetting::Tray => CloseAction::MinimizeFallback,
    }
}

/// Resolves what Minimize does given the user's setting and whether a usable tray host exists.
pub(crate) const fn decide_minimize(
    setting: MinimizeSetting,
    tray_available: bool,
) -> MinimizeAction {
    match setting {
        MinimizeSetting::Tray if tray_available => MinimizeAction::HideToTray,
        MinimizeSetting::Taskbar | MinimizeSetting::Tray => MinimizeAction::Taskbar,
    }
}

/// Pure decision for whether the desktop environment offers a usable system tray.
///
/// On macOS and Windows a tray is part of the OS shell. On Linux:
/// - If a `StatusNotifier` display host is registered -> usable only when the
///   desktop is not KDE/Plasma with its System Tray widget removed
///   (`plasma_widget_confirmed`). Plasma 6 reports `IsStatusNotifierHostRegistered`
///   as `true` even when no System Tray applet exists, so we require affirmative
///   confirmation of a System Tray widget on KDE/Plasma.
/// - If a `StatusNotifier` watcher is running with **no** registered host -> `false`.
/// - Only when no SNI watcher exists at all does a standalone (non-proxy)
///   `XEmbed` tray selection owner count as usable.
#[cfg_attr(
    not(any(target_os = "linux", test)),
    allow(dead_code, reason = "Linux tray host availability decision")
)]
pub(crate) const fn detect_tray_host_available(
    is_linux: bool,
    sni: SniWatcherState,
    xembed: XEmbedTray,
    plasma_widget_confirmed: bool,
) -> bool {
    if !is_linux {
        return true;
    }
    match sni {
        SniWatcherState::HostRegistered => plasma_widget_confirmed,
        SniWatcherState::WatcherWithoutHost => false,
        SniWatcherState::Absent => matches!(xembed, XEmbedTray::Standalone),
    }
}

/// Active display information used to verify whether a Plasma System Tray
/// panel belongs to a currently connected screen.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[cfg_attr(
    not(any(target_os = "linux", test)),
    allow(dead_code, reason = "Linux active display tracking")
)]
pub(crate) struct ActiveScreens {
    /// Number of currently connected displays (`0` if none could be confirmed).
    pub(crate) count: usize,
    /// Connector names of currently connected displays (e.g. `"eDP-1"`, `"DP-1"`),
    /// when available from DRM sysfs.
    pub(crate) connected_names: Vec<String>,
}

#[cfg_attr(
    not(any(target_os = "linux", test)),
    allow(dead_code, reason = "Linux display connector matching")
)]
fn connector_matches(mapped: &str, connected: &str) -> bool {
    if mapped.eq_ignore_ascii_case(connected) {
        return true;
    }
    // XRandR names `HDMI-1` while kernel DRM / Wayland names `HDMI-A-1`.
    let normalize = |name: &str| name.to_ascii_lowercase().replace("hdmi-a-", "hdmi-");
    normalize(mapped) == normalize(connected)
}

/// Parses `kscreen-doctor -j` JSON output into the set of currently active
/// logical outputs in KDE Plasma's Display Configuration, excluding disconnected,
/// disabled, and replicated (`replicationSource != 0`) outputs.
#[cfg_attr(
    not(any(target_os = "linux", test)),
    allow(dead_code, reason = "KDE Plasma KScreen active logical output parser")
)]
pub(crate) fn parse_kscreen_active_screens(json: &str) -> Option<ActiveScreens> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct KScreenOutput {
        name: String,
        #[serde(default)]
        connected: bool,
        #[serde(default)]
        enabled: bool,
        /// Non-zero output id when configured as "Replica of" another output.
        #[serde(default)]
        replication_source: Option<i64>,
    }
    #[derive(Deserialize)]
    struct KScreenState {
        outputs: Vec<KScreenOutput>,
    }

    let parsed: KScreenState = serde_json::from_str(json).ok()?;
    let connected_names: Vec<String> = parsed
        .outputs
        .into_iter()
        .filter(|out| {
            out.connected
                && out.enabled
                && out.replication_source.unwrap_or(0) == 0
                && !out.name.trim().is_empty()
        })
        .map(|out| out.name)
        .collect();
    Some(ActiveScreens {
        count: connected_names.len(),
        connected_names,
    })
}

/// Checks whether a KDE Plasma `plasma-org.kde.plasma.desktop-appletsrc` config
/// contains an active System Tray widget (`plugin=org.kde.plasma.systemtray`)
/// placed on a containment whose display is currently connected.
#[cfg_attr(
    not(any(target_os = "linux", test)),
    allow(dead_code, reason = "KDE Plasma System Tray widget check")
)]
pub(crate) fn plasma_has_active_system_tray_widget(
    appletsrc: &str,
    screens: &ActiveScreens,
) -> bool {
    use std::collections::{HashMap, HashSet};

    enum Section {
        Other,
        ScreenMapping,
        Containment(String),
        Applet { containment: String },
    }

    if screens.count == 0 && screens.connected_names.is_empty() {
        return false;
    }

    let mut containment_screen: HashMap<String, i32> = HashMap::new();
    let mut tray_containments: HashSet<String> = HashSet::new();
    let mut screen_mapping: HashMap<i32, String> = HashMap::new();

    let mut current = Section::Other;
    for raw in appletsrc.lines() {
        let line = raw.trim();
        if line.starts_with('[') && line.ends_with(']') {
            if line == "[ScreenMapping]" {
                current = Section::ScreenMapping;
            } else if let Some(rest) = line.strip_prefix("[Containments][") {
                if let Some((cid, tail)) = rest.split_once(']') {
                    if tail.is_empty() {
                        current = Section::Containment(cid.to_string());
                    } else if tail.starts_with("[Applets][") {
                        current = Section::Applet {
                            containment: cid.to_string(),
                        };
                    } else {
                        current = Section::Other;
                    }
                } else {
                    current = Section::Other;
                }
            } else {
                current = Section::Other;
            }
            continue;
        }

        match &current {
            Section::ScreenMapping => {
                if let Some(entries) = line.strip_prefix("screenMapping=") {
                    for pair in entries.split(',') {
                        if let Some((idx_str, connector)) = pair.trim().split_once(':')
                            && let Ok(idx) = idx_str.trim().parse::<i32>()
                            && !connector.trim().is_empty()
                        {
                            screen_mapping.insert(idx, connector.trim().to_string());
                        }
                    }
                }
            }
            Section::Containment(cid) => {
                if let Some(val) = line.strip_prefix("lastScreen=")
                    && let Ok(idx) = val.trim().parse::<i32>()
                {
                    containment_screen.insert(cid.clone(), idx);
                }
            }
            Section::Applet { containment } => {
                if line == "plugin=org.kde.plasma.systemtray" {
                    tray_containments.insert(containment.clone());
                }
            }
            Section::Other => {}
        }
    }

    for cid in tray_containments {
        let Some(&screen_idx) = containment_screen.get(&cid) else {
            continue;
        };
        if screen_idx < 0 {
            continue;
        }
        if !screens.connected_names.is_empty()
            && let Some(mapped_connector) = screen_mapping.get(&screen_idx)
        {
            if screens
                .connected_names
                .iter()
                .any(|c| connector_matches(mapped_connector, c))
            {
                return true;
            }
            continue;
        }
        if screens.count > 0 && usize::try_from(screen_idx).is_ok_and(|idx| idx < screens.count) {
            return true;
        }
    }
    false
}

/// Outcome of an asynchronous tray probe before hiding the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(
    not(any(target_os = "linux", test)),
    allow(dead_code, reason = "Linux async hide transition outcome")
)]
pub(crate) enum HideOutcome {
    /// Tray host is usable; hide the window into the tray.
    HideToTray,
    /// Tray host is unavailable while the window is visible; minimize to taskbar.
    Minimize,
    /// Tray host disappeared while the window was already hidden in the tray;
    /// caller MUST `show()` the window before `minimize()` to restore a taskbar entry.
    ShowAndMinimize,
    /// A newer Show or Quit action superseded this pending hide probe; do nothing.
    Cancelled,
}

/// Returns `true` when an `XEmbed` selection owner's `WM_CLASS`, `WM_NAME`, or
/// process name identifies an XEmbed-to-SNI proxy (such as KDE's `xembedsniproxy`).
#[cfg_attr(
    not(any(target_os = "linux", test)),
    allow(dead_code, reason = "Linux tray probe")
)]
pub(crate) fn is_xembed_proxy_window(class_or_name: &str) -> bool {
    class_or_name
        .to_ascii_lowercase()
        .contains("xembedsniproxy")
}

/// Parses a D-Bus boolean property reply (`IsStatusNotifierHostRegistered`)
/// from `dbus-send`, `gdbus`, or `busctl`.
#[cfg_attr(
    not(any(target_os = "linux", test)),
    allow(dead_code, reason = "Linux tray probe")
)]
pub(crate) fn parse_dbus_bool_property(output: &str) -> Option<bool> {
    if output.contains("boolean true")
        || output.contains("(<true>,)")
        || output.contains("(true,)")
        || output.trim() == "b true"
    {
        Some(true)
    } else if output.contains("boolean false")
        || output.contains("(<false>,)")
        || output.contains("(false,)")
        || output.trim() == "b false"
    {
        Some(false)
    } else {
        None
    }
}

/// Spawns an external helper command asynchronously with a strict deadline.
/// On timeout, drops the `kill_on_drop(true)` child future so the helper
/// process is killed and reaped instead of lingering.
#[cfg_attr(
    not(any(target_os = "linux", test)),
    allow(dead_code, reason = "Bounded async helper command runner")
)]
pub(crate) async fn run_command_with_timeout(
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> Option<std::process::Output> {
    let child = tokio::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .ok()
        .and_then(Result::ok)
}

#[cfg(target_os = "linux")]
async fn probe_sni_watcher(bus_name: &str) -> SniWatcherState {
    let dest_arg = format!("--dest={bus_name}");
    let iface_arg = format!("string:{bus_name}");
    if let Some(out) = run_command_with_timeout(
        "dbus-send",
        &[
            "--session",
            &dest_arg,
            "--type=method_call",
            "--print-reply=literal",
            "--reply-timeout=400",
            "/StatusNotifierWatcher",
            "org.freedesktop.DBus.Properties.Get",
            &iface_arg,
            "string:IsStatusNotifierHostRegistered",
        ],
        TRAY_PROBE_TIMEOUT,
    )
    .await
        && out.status.success()
        && let Some(registered) = parse_dbus_bool_property(&String::from_utf8_lossy(&out.stdout))
    {
        return if registered {
            SniWatcherState::HostRegistered
        } else {
            SniWatcherState::WatcherWithoutHost
        };
    }

    if let Some(out) = run_command_with_timeout(
        "gdbus",
        &[
            "call",
            "--session",
            "--timeout",
            "1",
            "--dest",
            bus_name,
            "--object-path",
            "/StatusNotifierWatcher",
            "--method",
            "org.freedesktop.DBus.Properties.Get",
            bus_name,
            "IsStatusNotifierHostRegistered",
        ],
        TRAY_PROBE_TIMEOUT,
    )
    .await
        && out.status.success()
        && let Some(registered) = parse_dbus_bool_property(&String::from_utf8_lossy(&out.stdout))
    {
        return if registered {
            SniWatcherState::HostRegistered
        } else {
            SniWatcherState::WatcherWithoutHost
        };
    }

    if let Some(out) = run_command_with_timeout(
        "busctl",
        &[
            "--user",
            "--timeout=400ms",
            "get-property",
            bus_name,
            "/StatusNotifierWatcher",
            bus_name,
            "IsStatusNotifierHostRegistered",
        ],
        TRAY_PROBE_TIMEOUT,
    )
    .await
        && out.status.success()
        && let Some(registered) = parse_dbus_bool_property(&String::from_utf8_lossy(&out.stdout))
    {
        return if registered {
            SniWatcherState::HostRegistered
        } else {
            SniWatcherState::WatcherWithoutHost
        };
    }

    SniWatcherState::Absent
}

/// Checks whether a legacy X11 `XEmbed` system tray owns the
/// `_NET_SYSTEM_TRAY_S<screen>` selection, and whether that owner is an
/// XEmbed-to-SNI proxy rather than a standalone tray display.
#[cfg(target_os = "linux")]
fn xembed_tray_status() -> XEmbedTray {
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _};

    if std::env::var_os("DISPLAY").is_none() {
        return XEmbedTray::Absent;
    }
    let Ok((conn, screen_num)) = x11rb::connect(None) else {
        return XEmbedTray::Absent;
    };
    let atom_name = format!("_NET_SYSTEM_TRAY_S{screen_num}");
    let Ok(cookie) = conn.intern_atom(true, atom_name.as_bytes()) else {
        return XEmbedTray::Absent;
    };
    let Ok(reply) = cookie.reply() else {
        return XEmbedTray::Absent;
    };
    if reply.atom == x11rb::NONE {
        return XEmbedTray::Absent;
    }
    let Some(owner) = conn
        .get_selection_owner(reply.atom)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .map(|reply| reply.owner)
        .filter(|&id| id != x11rb::NONE)
    else {
        return XEmbedTray::Absent;
    };

    let wm_class = conn
        .get_property(false, owner, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 256)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .map(|reply| String::from_utf8_lossy(&reply.value).into_owned())
        .unwrap_or_default();
    let wm_name = conn
        .get_property(false, owner, AtomEnum::WM_NAME, AtomEnum::STRING, 0, 256)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .map(|reply| String::from_utf8_lossy(&reply.value).into_owned())
        .unwrap_or_default();
    if is_xembed_proxy_window(&wm_class) || is_xembed_proxy_window(&wm_name) {
        return XEmbedTray::SniProxy;
    }

    // Also inspect `_NET_WM_PID` -> `/proc/<pid>/comm` for unnamed proxy windows.
    if let Ok(pid_atom) = conn.intern_atom(true, b"_NET_WM_PID")
        && let Ok(pid_reply) = pid_atom.reply()
        && pid_reply.atom != x11rb::NONE
        && let Ok(prop) = conn.get_property(false, owner, pid_reply.atom, AtomEnum::CARDINAL, 0, 1)
        && let Ok(prop_reply) = prop.reply()
        && let Some(pid) = prop_reply.value32().and_then(|mut iter| iter.next())
        && let Ok(comm) = std::fs::read_to_string(format!("/proc/{pid}/comm"))
        && is_xembed_proxy_window(&comm)
    {
        return XEmbedTray::SniProxy;
    }

    XEmbedTray::Standalone
}

#[cfg(target_os = "linux")]
fn is_kde_plasma_session() -> bool {
    if std::env::var_os("KDE_FULL_SESSION").is_some() {
        return true;
    }
    std::env::var("XDG_CURRENT_DESKTOP")
        .ok()
        .is_some_and(|desktop| desktop.to_ascii_lowercase().contains("kde"))
}

#[cfg(target_os = "linux")]
async fn kscreen_active_screens() -> Option<ActiveScreens> {
    let out = run_command_with_timeout("kscreen-doctor", &["-j"], TRAY_PROBE_TIMEOUT).await?;
    if !out.status.success() {
        return None;
    }
    parse_kscreen_active_screens(&String::from_utf8_lossy(&out.stdout))
}

#[cfg(target_os = "linux")]
async fn plasma_widget_confirmed() -> bool {
    if !is_kde_plasma_session() {
        return true;
    }
    let config_root = std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|home| std::path::PathBuf::from(home).join(".config"))
        });
    let Some(path) = config_root.map(|dir| dir.join("plasma-org.kde.plasma.desktop-appletsrc"))
    else {
        return false;
    };
    // Require KScreen's live logical-output state (connected, enabled, non-replica)
    // so disabled or mirrored displays never pass as a visible tray display route.
    let Some(screens) = kscreen_active_screens().await else {
        return false;
    };
    tokio::fs::read_to_string(path)
        .await
        .map(|content| plasma_has_active_system_tray_widget(&content, &screens))
        .unwrap_or(false)
}

/// Keeps a blocking probe (such as an X11 `x11rb` query) strictly single-flight
/// across timed-out ticks so an unresponsive Xwayland socket can never accumulate
/// blocked workers in Tokio's shared blocking pool.
#[derive(Default)]
#[cfg_attr(
    not(any(target_os = "linux", test)),
    allow(dead_code, reason = "Linux single-flight blocking X11 probe guard")
)]
pub(crate) struct SingleFlightBlockingProbe {
    in_flight: std::sync::Arc<AtomicBool>,
}

impl SingleFlightBlockingProbe {
    #[cfg_attr(
        not(any(target_os = "linux", test)),
        allow(dead_code, reason = "Linux single-flight blocking X11 probe guard")
    )]
    pub(crate) async fn run<T, F>(&self, probe: F, fallback: T, timeout: Duration) -> T
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        if self.in_flight.swap(true, Ordering::SeqCst) {
            return fallback;
        }
        let flag = std::sync::Arc::clone(&self.in_flight);
        let handle = tokio::task::spawn_blocking(move || {
            struct ClearOnDrop(std::sync::Arc<AtomicBool>);
            impl Drop for ClearOnDrop {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::SeqCst);
                }
            }
            let _guard = ClearOnDrop(flag);
            probe()
        });
        tokio::time::timeout(timeout, handle)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or(fallback)
    }
}

/// Probes asynchronously whether the current Linux session provides a usable tray host.
#[cfg(target_os = "linux")]
async fn probe_tray_host_async(xembed_guard: std::sync::Arc<SingleFlightBlockingProbe>) -> bool {
    let sni = if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some() {
        match probe_sni_watcher("org.kde.StatusNotifierWatcher").await {
            SniWatcherState::Absent => {
                probe_sni_watcher("org.freedesktop.StatusNotifierWatcher").await
            }
            state => state,
        }
    } else {
        SniWatcherState::Absent
    };
    let xembed = if matches!(sni, SniWatcherState::Absent) {
        xembed_guard
            .run(xembed_tray_status, XEmbedTray::Absent, TRAY_PROBE_TIMEOUT)
            .await
    } else {
        XEmbedTray::Absent
    };
    let plasma_ok = if matches!(sni, SniWatcherState::HostRegistered) {
        plasma_widget_confirmed().await
    } else {
        false
    };
    detect_tray_host_available(true, sni, xembed, plasma_ok)
}

/// Coalesces Linux tray probes off the UI thread with a strict timeout while
/// ensuring at most **one** underlying probe runs at a time and sharing its
/// result with any concurrent caller (e.g. background monitor + Close action).
///
/// If a previous probe is already running for a working tray, concurrent
/// callers await the same result instead of falsely returning `false`. If a
/// probe hangs past `timeout`, callers still fall back cleanly within `timeout`
/// without spawning additional tasks.
#[derive(Default)]
#[cfg_attr(
    not(any(target_os = "linux", test)),
    allow(dead_code, reason = "Linux single-flight shared tray probe runner")
)]
pub(crate) struct BoundedProbeRunner {
    in_flight: std::sync::Arc<Mutex<Option<tokio::sync::watch::Receiver<Option<bool>>>>>,
}

impl BoundedProbeRunner {
    #[cfg_attr(
        not(any(target_os = "linux", test)),
        allow(dead_code, reason = "Linux single-flight shared tray probe runner")
    )]
    pub(crate) async fn run_shared<F, Fut>(&self, make_probe: F, timeout: Duration) -> bool
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = bool> + Send + 'static,
    {
        let mut rx = {
            let mut slot = self
                .in_flight
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(existing) = slot.as_ref() {
                existing.clone()
            } else {
                let (tx, rx) = tokio::sync::watch::channel(None);
                *slot = Some(rx.clone());
                let slot_arc = std::sync::Arc::clone(&self.in_flight);
                let fut = make_probe();
                tokio::spawn(async move {
                    struct ClearOnDrop(
                        std::sync::Arc<Mutex<Option<tokio::sync::watch::Receiver<Option<bool>>>>>,
                    );
                    impl Drop for ClearOnDrop {
                        fn drop(&mut self) {
                            *self.0.lock().unwrap_or_else(PoisonError::into_inner) = None;
                        }
                    }
                    let guard = ClearOnDrop(slot_arc);
                    let result = fut.await;
                    // Clear the slot before broadcasting so subsequent probes can start immediately.
                    drop(guard);
                    let _ = tx.send(Some(result));
                });
                rx
            }
        };

        let wait = async {
            loop {
                if let Some(result) = *rx.borrow_and_update() {
                    return result;
                }
                if rx.changed().await.is_err() {
                    return false;
                }
            }
        };
        tokio::time::timeout(timeout, wait).await.unwrap_or(false)
    }
}

/// Maps a tray menu item identifier to its action.
pub(crate) fn parse_tray_menu_action(id: &str) -> Option<TrayMenuAction> {
    match id {
        TRAY_MENU_SHOW => Some(TrayMenuAction::Show),
        TRAY_MENU_QUIT => Some(TrayMenuAction::Quit),
        _ => None,
    }
}

/// Reads `workspace.closeButton` from the settings book, defaulting to `Tray`.
pub(crate) fn read_close_setting(settings: &Settings) -> CloseSetting {
    let Ok(book) = settings.book() else {
        return CloseSetting::Tray;
    };
    match book.get("workspace.closeButton", None) {
        Ok((Value::Text(text), _)) if text == "quit" => CloseSetting::Quit,
        _ => CloseSetting::Tray,
    }
}

/// Reads `workspace.minimizeButton` from the settings book, defaulting to `Taskbar`.
pub(crate) fn read_minimize_setting(settings: &Settings) -> MinimizeSetting {
    let Ok(book) = settings.book() else {
        return MinimizeSetting::Taskbar;
    };
    match book.get("workspace.minimizeButton", None) {
        Ok((Value::Text(text), _)) if text == "tray" => MinimizeSetting::Tray,
        _ => MinimizeSetting::Taskbar,
    }
}

/// Current tray and window lifecycle capabilities reported to the webview.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LifecycleStatus {
    /// Whether the OS desktop provides a usable system tray icon.
    pub(crate) tray_available: bool,
    /// True on Linux when no system tray host is available, so Close falls back
    /// to minimizing and Settings explains why.
    pub(crate) linux_tray_fallback: bool,
    /// Whether the main window is currently maximized.
    pub(crate) maximized: bool,
}

/// Events pushed from Rust to the main webview over `app_lifecycle_watch`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum LifecycleEvent {
    /// Open the Quit confirmation dialog (from OS Close when set to Quit, or tray Quit).
    QuitRequested,
    /// The main window was hidden into the tray.
    HiddenToTray,
    /// The main window was restored from the tray.
    RestoredFromTray,
    /// The window maximized state changed.
    MaximizedChanged { maximized: bool },
    /// System tray availability changed while the window was running.
    TrayAvailabilityChanged {
        tray_available: bool,
        linux_tray_fallback: bool,
    },
}

/// Generation-tracked state for single-flight Linux hide probes.
#[derive(Debug, Default)]
struct HideProbeState {
    generation: u64,
    in_flight: Option<u64>,
}

/// Shared lifecycle state managed by Tauri.
#[derive(Default)]
pub(crate) struct LifecycleState {
    tray_available: AtomicBool,
    linux_tray_fallback: AtomicBool,
    in_tray: AtomicBool,
    quitting: AtomicBool,
    /// Tracks the single-flight Linux hide probe and its invalidation generation.
    hide_probe: Mutex<HideProbeState>,
    /// Ensures at most one underlying blocking Linux tray probe runs at a time.
    #[cfg_attr(
        not(any(target_os = "linux", test)),
        allow(dead_code, reason = "Linux single-flight blocking tray probe runner")
    )]
    probe_runner: BoundedProbeRunner,
    /// Keeps any blocking X11 `XEmbed` probe strictly single-flight even across timed-out ticks.
    #[cfg_attr(
        not(any(target_os = "linux", test)),
        allow(dead_code, reason = "Linux single-flight blocking X11 probe guard")
    )]
    xembed_guard: std::sync::Arc<SingleFlightBlockingProbe>,
    /// Serializes hide-probe invalidation (Show / Quit) with final window transitions
    /// so a stale probe can never hide or minimize a freshly restored window or Quit dialog.
    transition_lock: Mutex<()>,
    /// Set when Quit is requested before the main webview registers its channel,
    /// so confirmation is never bypassed during startup.
    pending_quit: AtomicBool,
    events: Mutex<Option<Channel<LifecycleEvent>>>,
}

impl std::fmt::Debug for LifecycleState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LifecycleState")
            .field("tray_available", &self.tray_available())
            .field("linux_tray_fallback", &self.linux_tray_fallback())
            .field("in_tray", &self.in_tray())
            .field("quitting", &self.is_quitting())
            .field("pending_quit", &self.has_pending_quit())
            .finish_non_exhaustive()
    }
}

impl LifecycleState {
    /// Updates tray availability and notifies the main webview when it changes.
    ///
    /// Returns `true` when the window was hidden in the tray and the tray just
    /// disappeared, signalling that the caller must recover the window to the
    /// taskbar so the user is never stranded without a Show action.
    pub(crate) fn set_tray_status(&self, available: bool, linux_fallback: bool) -> bool {
        let prev_available = self.tray_available.swap(available, Ordering::SeqCst);
        let prev_fallback = self
            .linux_tray_fallback
            .swap(linux_fallback, Ordering::SeqCst);
        let recover_hidden = !available && self.in_tray.swap(false, Ordering::SeqCst);
        if recover_hidden {
            let _ = self.send(LifecycleEvent::RestoredFromTray);
        }
        if prev_available != available || prev_fallback != linux_fallback {
            let _ = self.send(LifecycleEvent::TrayAvailabilityChanged {
                tray_available: available,
                linux_tray_fallback: linux_fallback,
            });
        }
        recover_hidden
    }

    pub(crate) fn tray_available(&self) -> bool {
        self.tray_available.load(Ordering::SeqCst)
    }

    pub(crate) fn linux_tray_fallback(&self) -> bool {
        self.linux_tray_fallback.load(Ordering::SeqCst)
    }

    pub(crate) fn in_tray(&self) -> bool {
        self.in_tray.load(Ordering::SeqCst)
    }

    pub(crate) fn set_in_tray(&self, hidden: bool) {
        self.in_tray.store(hidden, Ordering::SeqCst);
    }

    pub(crate) fn is_quitting(&self) -> bool {
        self.quitting.load(Ordering::SeqCst)
    }

    pub(crate) fn has_pending_quit(&self) -> bool {
        self.pending_quit.load(Ordering::SeqCst)
    }

    /// Marks the app as quitting. Returns `true` on the first call only.
    pub(crate) fn begin_quit(&self) -> bool {
        self.invalidate_hide_probes();
        !self.quitting.swap(true, Ordering::SeqCst)
    }

    /// Runs a window transition under the serialization lock so Show, Quit,
    /// hidden-window recovery, and hide-probe completion never interleave.
    pub(crate) fn with_window_transition<T>(&self, f: impl FnOnce() -> T) -> T {
        let _guard = self
            .transition_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        f()
    }

    /// Invalidates any in-flight hide probe so its completion cannot hide or
    /// minimize a window after a Show or Quit action.
    pub(crate) fn invalidate_hide_probes(&self) {
        let mut probe = self
            .hide_probe
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        probe.generation = probe.generation.wrapping_add(1);
        probe.in_flight = None;
    }

    /// Acquires the single-flight hide-probe slot and returns its generation
    /// token, or `None` if a probe is already running or the app is quitting.
    #[cfg_attr(
        not(any(target_os = "linux", test)),
        allow(dead_code, reason = "Linux hide probe serialization")
    )]
    pub(crate) fn begin_hide_probe(&self) -> Option<u64> {
        if self.is_quitting() {
            return None;
        }
        let mut probe = self
            .hide_probe
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if probe.in_flight.is_some() {
            return None;
        }
        probe.generation = probe.generation.wrapping_add(1);
        let token = probe.generation;
        probe.in_flight = Some(token);
        Some(token)
    }

    /// Runs an async Linux tray probe with a bounded timeout, sharing any
    /// in-flight probe result across concurrent callers.
    #[cfg_attr(
        not(any(target_os = "linux", test)),
        allow(dead_code, reason = "Linux shared bounded tray probe")
    )]
    pub(crate) async fn run_shared_probe<F, Fut>(&self, make_probe: F, timeout: Duration) -> bool
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = bool> + Send + 'static,
    {
        self.probe_runner.run_shared(make_probe, timeout).await
    }

    #[cfg_attr(
        not(any(target_os = "linux", test)),
        allow(dead_code, reason = "Linux single-flight blocking X11 probe guard")
    )]
    pub(crate) fn xembed_guard(&self) -> std::sync::Arc<SingleFlightBlockingProbe> {
        std::sync::Arc::clone(&self.xembed_guard)
    }

    /// Completes a hide-to-tray probe atomically with its final window transition.
    ///
    /// If Show or Quit invalidated `token` while the probe was running, discards
    /// the stale observation completely without mutating `in_tray` or tray
    /// availability and returns [`HideOutcome::Cancelled`].
    #[cfg_attr(
        not(any(target_os = "linux", test)),
        allow(dead_code, reason = "Linux hide probe transition")
    )]
    pub(crate) fn finish_hide_probe<F>(&self, token: u64, probe_ok: bool, apply: F) -> HideOutcome
    where
        F: FnOnce(HideOutcome),
    {
        self.with_window_transition(|| {
            let active = {
                let mut probe = self
                    .hide_probe
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let matches = probe.in_flight == Some(token) && probe.generation == token;
                if matches {
                    probe.in_flight = None;
                }
                matches
            };

            if !active || self.is_quitting() {
                return HideOutcome::Cancelled;
            }

            let outcome = if probe_ok {
                HideOutcome::HideToTray
            } else if self.set_tray_status(false, true) {
                HideOutcome::ShowAndMinimize
            } else {
                HideOutcome::Minimize
            };
            apply(outcome);
            outcome
        })
    }

    /// Reconciles Linux tray availability with live icon creation and serializes
    /// any hidden-window recovery decision with the window transition lock so
    /// Show or Quit can never race with a pending recovery minimize.
    #[cfg_attr(
        not(any(target_os = "linux", test)),
        allow(dead_code, reason = "Linux live tray availability reconciliation")
    )]
    pub(crate) fn reconcile_tray_availability_and_recover<F, R>(
        &self,
        host_available: bool,
        ensure_icon: F,
        recover: R,
    ) -> bool
    where
        F: FnOnce() -> bool,
        R: FnOnce(),
    {
        let icon_ready = if host_available { ensure_icon() } else { false };
        self.with_window_transition(|| {
            let recover_hidden = if host_available {
                self.set_tray_status(icon_ready, !icon_ready)
            } else {
                self.set_tray_status(false, true)
            };
            if recover_hidden {
                recover();
            }
            recover_hidden
        })
    }

    /// Registers the main webview's event channel and flushes any Quit request
    /// that arrived while the view was still initializing.
    pub(crate) fn set_channel(&self, channel: Channel<LifecycleEvent>) {
        *self.events.lock().unwrap_or_else(PoisonError::into_inner) = Some(channel);
        if self.pending_quit.swap(false, Ordering::SeqCst)
            && !self.send(LifecycleEvent::QuitRequested)
        {
            self.pending_quit.store(true, Ordering::SeqCst);
        }
    }

    /// Sends an event to the main webview. Returns `true` when delivered.
    pub(crate) fn send(&self, event: LifecycleEvent) -> bool {
        let guard = self.events.lock().unwrap_or_else(PoisonError::into_inner);
        guard.as_ref().is_some_and(|ch| ch.send(event).is_ok())
    }

    /// Requests the Quit confirmation dialog in the main webview.
    ///
    /// Invalidates any pending hide probe so a slow Close check cannot hide or
    /// minimize the Quit dialog, and queues the request if the webview channel
    /// is not registered yet.
    pub(crate) fn request_quit(&self) -> bool {
        self.invalidate_hide_probes();
        if self.send(LifecycleEvent::QuitRequested) {
            self.pending_quit.store(false, Ordering::SeqCst);
            true
        } else {
            self.pending_quit.store(true, Ordering::SeqCst);
            false
        }
    }
}

/// Creates the OS system tray icon (`Show`, `Quit`) if it does not already exist.
/// Returns `true` when the tray icon is ready.
fn ensure_tray_icon<R: Runtime>(app: &AppHandle<R>) -> bool {
    if app.tray_by_id(TRAY_ID).is_some() {
        return true;
    }

    let show = match MenuItemBuilder::with_id(TRAY_MENU_SHOW, "Show").build(app) {
        Ok(item) => item,
        Err(error) => {
            tracing::warn!(%error, "could not build tray Show item");
            return false;
        }
    };
    let quit = match MenuItemBuilder::with_id(TRAY_MENU_QUIT, "Quit").build(app) {
        Ok(item) => item,
        Err(error) => {
            tracing::warn!(%error, "could not build tray Quit item");
            return false;
        }
    };
    let menu = match MenuBuilder::new(app).items(&[&show, &quit]).build() {
        Ok(menu) => menu,
        Err(error) => {
            tracing::warn!(%error, "could not build tray menu");
            return false;
        }
    };

    let mut builder = TrayIconBuilder::with_id(TRAY_ID)
        .menu(&menu)
        .tooltip("Tauminus")
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| {
            let Some(action) = parse_tray_menu_action(event.id().as_ref()) else {
                return;
            };
            match action {
                TrayMenuAction::Show => restore_main_window(app),
                TrayMenuAction::Quit => request_quit_with_restore(app),
            }
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                restore_main_window(tray.app_handle());
            }
        });

    if let Some(icon) = app.default_window_icon().cloned() {
        builder = builder.icon(icon);
    }

    match builder.build(app) {
        Ok(_tray) => true,
        Err(error) => {
            tracing::warn!(%error, "system tray is unavailable; falling back to minimize");
            false
        }
    }
}

/// Initializes the OS system tray icon with `Show` and `Quit` menu entries.
///
/// On Linux, starts immediately in taskbar fallback without blocking the setup
/// thread on external D-Bus or `KScreen` helpers, and launches the background
/// Linux tray monitor to perform initial and ongoing detection off-thread,
/// creating the tray icon before reporting availability.
pub(crate) fn setup_tray<R: Runtime>(app: &App<R>) {
    let handle = app.handle();
    #[cfg(target_os = "linux")]
    {
        let _ = app.state::<LifecycleState>().set_tray_status(false, true);
        spawn_linux_tray_monitor(handle.clone());
    }
    #[cfg(not(target_os = "linux"))]
    {
        let icon_ready = ensure_tray_icon(handle);
        let _ = app
            .state::<LifecycleState>()
            .set_tray_status(icon_ready, false);
    }
}

/// Polls Linux tray host availability starting immediately off the setup thread
/// and periodically thereafter so tooltips and Settings update promptly when a
/// tray host appears or disappears, creates the tray icon on the UI thread
/// before reporting availability, and recovers an already-hidden window to the
/// taskbar on tray loss.
#[cfg(target_os = "linux")]
fn spawn_linux_tray_monitor<R: Runtime>(app: AppHandle<R>) {
    tauri::async_runtime::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(3));
        loop {
            interval.tick().await;
            let lifecycle = app.state::<LifecycleState>();
            if lifecycle.is_quitting() {
                break;
            }
            let xembed_guard = lifecycle.xembed_guard();
            let host_available = lifecycle
                .run_shared_probe(
                    move || probe_tray_host_async(xembed_guard),
                    TRAY_FULL_PROBE_TIMEOUT,
                )
                .await;
            let app_main = app.clone();
            if let Err(error) = app.run_on_main_thread(move || {
                let lifecycle = app_main.state::<LifecycleState>();
                let _ = lifecycle.reconcile_tray_availability_and_recover(
                    host_available,
                    || ensure_tray_icon(&app_main),
                    || {
                        if let Some(window) = app_main.get_webview_window("main") {
                            // Tray disappeared while hidden: bring the window back to the taskbar.
                            let _ = window.show();
                            let _ = window.minimize();
                        }
                    },
                );
            }) {
                tracing::warn!(%error, "could not reconcile Linux tray state on main thread");
            }
        }
    });
}

/// Restores, unminimizes, and focuses the main window without touching sessions.
/// Serialized with pending hide probes so an in-flight Close probe cannot hide
/// or minimize the restored window.
pub(crate) fn restore_main_window<R: Runtime>(app: &AppHandle<R>) {
    let state = app.state::<LifecycleState>();
    state.with_window_transition(|| {
        state.invalidate_hide_probes();
        if let Some(window) = app.get_webview_window("main") {
            let _ = window.unminimize();
            let _ = window.show();
            let _ = window.set_focus();
        }
        if state.in_tray() {
            state.set_in_tray(false);
            state.send(LifecycleEvent::RestoredFromTray);
        }
    });
}

/// Restores and focuses the main window, invalidates any in-flight hide probe,
/// and requests the Quit confirmation dialog atomically under `transition_lock`.
/// Shared by tray Quit, app-menu/palette Quit, and Close-triggered Quit.
pub(crate) fn request_quit_with_restore<R: Runtime>(app: &AppHandle<R>) {
    let state = app.state::<LifecycleState>();
    state.with_window_transition(|| {
        state.invalidate_hide_probes();
        if let Some(window) = app.get_webview_window("main") {
            let _ = window.unminimize();
            let _ = window.show();
            let _ = window.set_focus();
        }
        if state.in_tray() {
            state.set_in_tray(false);
            state.send(LifecycleEvent::RestoredFromTray);
        }
        let _ = state.request_quit();
    });
}

/// Hides the main window into the tray while keeping all sessions alive.
pub(crate) fn hide_to_tray<R: Runtime>(app: &AppHandle<R>, window: &WebviewWindow<R>) {
    if let Err(error) = window.hide() {
        tracing::warn!(%error, "could not hide window to tray");
        return;
    }
    let state = app.state::<LifecycleState>();
    state.set_in_tray(true);
    state.send(LifecycleEvent::HiddenToTray);
}

/// Hides the window to tray, verifying Linux tray availability off the UI thread
/// with a bounded timeout and dispatching the token check + native transition
/// together on the main UI thread so Show or Quit can never interleave between
/// probe validation and the window action.
fn hide_to_tray_or_minimize<R: Runtime>(app: &AppHandle<R>, window: &WebviewWindow<R>) {
    #[cfg(target_os = "linux")]
    {
        let Some(token) = app.state::<LifecycleState>().begin_hide_probe() else {
            return;
        };
        let app = app.clone();
        let window = window.clone();
        tauri::async_runtime::spawn(async move {
            let lifecycle = app.state::<LifecycleState>();
            let xembed_guard = lifecycle.xembed_guard();
            let available = lifecycle
                .run_shared_probe(
                    move || probe_tray_host_async(xembed_guard),
                    TRAY_FULL_PROBE_TIMEOUT,
                )
                .await;
            let app_main = app.clone();
            if let Err(error) = app.run_on_main_thread(move || {
                let lifecycle = app_main.state::<LifecycleState>();
                let _ = lifecycle.finish_hide_probe(token, available, |outcome| match outcome {
                    HideOutcome::HideToTray => hide_to_tray(&app_main, &window),
                    HideOutcome::ShowAndMinimize => {
                        let _ = window.show();
                        if let Err(error) = window.minimize() {
                            tracing::warn!(%error, "could not minimize recovered window");
                        }
                    }
                    HideOutcome::Minimize => {
                        if let Err(error) = window.minimize() {
                            tracing::warn!(%error, "could not minimize window on tray fallback");
                        }
                    }
                    HideOutcome::Cancelled => {}
                });
            }) {
                tracing::warn!(%error, "could not apply hide transition on main thread");
                app.state::<LifecycleState>().invalidate_hide_probes();
            }
        });
    }
    #[cfg(not(target_os = "linux"))]
    {
        hide_to_tray(app, window);
    }
}

/// Handles an OS-level or header Close request according to `workspace.closeButton`.
///
/// Never blocks the native UI thread with D-Bus probes: Quit and already-known
/// fallback paths run immediately, and Linux tray verification runs off-thread
/// with a bounded fallback.
pub(crate) fn handle_close_request<R: Runtime>(app: &AppHandle<R>, window: &WebviewWindow<R>) {
    let lifecycle = app.state::<LifecycleState>();
    if lifecycle.is_quitting() {
        flush_and_quit(app.clone());
        return;
    }
    let setting = read_close_setting(&app.state::<Settings>());
    match decide_close(setting, lifecycle.tray_available()) {
        CloseAction::AskQuit => request_quit_with_restore(app),
        CloseAction::MinimizeFallback => {
            if let Err(error) = window.minimize() {
                tracing::warn!(%error, "could not minimize window on tray fallback");
            }
        }
        CloseAction::HideToTray => hide_to_tray_or_minimize(app, window),
    }
}

/// Flushes the workspace through `CloseGate` and destroys the main window to exit.
pub(crate) fn flush_and_quit<R: Runtime>(app: AppHandle<R>) {
    quit_with(app, |app| app.exit(0));
}

fn quit_with<R: Runtime>(app: AppHandle<R>, exit: impl FnOnce(AppHandle<R>) + Send + 'static) {
    let _ = app.state::<LifecycleState>().begin_quit();
    let Some(asked) = app.state::<workspaces::CloseGate>().begin() else {
        return;
    };
    tauri::async_runtime::spawn(async move {
        if asked {
            app.state::<workspaces::CloseGate>()
                .answered(workspaces::CLOSE_WAIT)
                .await;
        }
        if let workspaces::WorkspacesState::Ready(workspaces) =
            &*app.state::<workspaces::WorkspacesState>()
            && let Err(error) = workspaces.flush().await
        {
            tracing::warn!(%error, "the workspace could not be saved");
        }
        if let Some(window) = app.get_webview_window("main")
            && let Err(error) = window.destroy()
        {
            tracing::warn!(%error, "the window could not be closed");
        }
        exit(app);
    });
}

#[tauri::command]
#[specta::specta]
#[expect(clippy::needless_pass_by_value, reason = "tauri command")]
pub(crate) fn app_lifecycle_status<R: Runtime>(
    app: AppHandle<R>,
    lifecycle: State<'_, LifecycleState>,
) -> LifecycleStatus {
    let maximized = app
        .get_webview_window("main")
        .and_then(|w| w.is_maximized().ok())
        .unwrap_or(false);
    LifecycleStatus {
        tray_available: lifecycle.tray_available(),
        linux_tray_fallback: lifecycle.linux_tray_fallback(),
        maximized,
    }
}

#[tauri::command]
#[specta::specta]
#[expect(clippy::needless_pass_by_value, reason = "tauri command")]
pub(crate) fn app_lifecycle_watch(
    events: Channel<LifecycleEvent>,
    lifecycle: State<'_, LifecycleState>,
) {
    lifecycle.set_channel(events);
}

#[tauri::command]
#[specta::specta]
#[expect(clippy::needless_pass_by_value, reason = "tauri command")]
pub(crate) fn app_window_minimize<R: Runtime>(
    app: AppHandle<R>,
    lifecycle: State<'_, LifecycleState>,
    settings: State<'_, Settings>,
) -> Result<(), CommandError> {
    let Some(window) = app.get_webview_window("main") else {
        return Err(CommandError::new(
            ErrorCode::Unavailable,
            "main window is not available",
        ));
    };
    let setting = read_minimize_setting(&settings);
    match decide_minimize(setting, lifecycle.tray_available()) {
        MinimizeAction::Taskbar => window
            .minimize()
            .map_err(|e| CommandError::new(ErrorCode::Unavailable, e.to_string()))?,
        MinimizeAction::HideToTray => hide_to_tray_or_minimize(&app, &window),
    }
    Ok(())
}

#[tauri::command]
#[specta::specta]
#[expect(clippy::needless_pass_by_value, reason = "tauri command")]
pub(crate) fn app_window_toggle_maximize<R: Runtime>(
    app: AppHandle<R>,
    lifecycle: State<'_, LifecycleState>,
) -> Result<bool, CommandError> {
    let Some(window) = app.get_webview_window("main") else {
        return Err(CommandError::new(
            ErrorCode::Unavailable,
            "main window is not available",
        ));
    };
    let was_maximized = window.is_maximized().unwrap_or(false);
    let next = if was_maximized {
        window
            .unmaximize()
            .map_err(|e| CommandError::new(ErrorCode::Unavailable, e.to_string()))?;
        false
    } else {
        window
            .maximize()
            .map_err(|e| CommandError::new(ErrorCode::Unavailable, e.to_string()))?;
        true
    };
    lifecycle.send(LifecycleEvent::MaximizedChanged { maximized: next });
    Ok(next)
}

#[tauri::command]
#[specta::specta]
#[expect(clippy::needless_pass_by_value, reason = "tauri command")]
pub(crate) fn app_window_close_request<R: Runtime>(app: AppHandle<R>) -> Result<(), CommandError> {
    let Some(window) = app.get_webview_window("main") else {
        return Err(CommandError::new(
            ErrorCode::Unavailable,
            "main window is not available",
        ));
    };
    handle_close_request(&app, &window);
    Ok(())
}

#[tauri::command]
#[specta::specta]
#[expect(clippy::needless_pass_by_value, reason = "tauri command")]
pub(crate) fn app_window_restore<R: Runtime>(app: AppHandle<R>) {
    restore_main_window(&app);
}

#[tauri::command]
#[specta::specta]
#[expect(clippy::needless_pass_by_value, reason = "tauri command")]
pub(crate) fn app_quit_request<R: Runtime>(app: AppHandle<R>) {
    // Route app-menu and command-palette Quit through the same serialized
    // cancellation + restore path as tray Quit and Close-triggered Quit.
    request_quit_with_restore(&app);
}

#[tauri::command]
#[specta::specta]
pub(crate) fn app_quit_confirm<R: Runtime>(app: AppHandle<R>) {
    flush_and_quit(app);
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use tauri::ipc::InvokeResponseBody;

    use super::*;

    #[test]
    fn demo_m4_confirmed_quit_persists_the_pending_session_before_exit() {
        use tauminus_app::workspaces::Workspaces;
        use tauminus_store::JsonPaneTrees;
        use tauri::test::{mock_builder, mock_context, noop_assets};

        let (owner, _scratch) = crate::ipc_tests::app("m4-quit");
        let state = owner
            .state::<crate::settings::StateDb>()
            .store
            .as_ref()
            .unwrap()
            .clone();
        // Independent workspace readers share the SQLite handle; the store's
        // single-instance lock prevents a second writer for the same directory.
        let open = || {
            Workspaces::with_delay(
                state.clone(),
                Arc::new(JsonPaneTrees),
                None,
                Duration::from_secs(60),
            )
        };
        let app = mock_builder()
            .invoke_handler(crate::specta_builder().invoke_handler())
            .manage(LifecycleState::default())
            .manage(workspaces::CloseGate::default())
            .manage(workspaces::WorkspacesState::Ready(open()))
            .build(mock_context(noop_assets()))
            .unwrap();
        let doc = serde_json::json!({
            "tabs":[{"id":"build","title":"build","hostId":"dev-box","projectId":"demo","kind":"terminal",
                "tree":{"kind":"pane","launch":{"kind":"session","hostId":"dev-box","instance":"tmux:123:456","runtimeId":"$7","witness":789.0,"detached":false}}}],
            "activeTab":"build","selections":[]
        });
        crate::ipc_tests::call(&app, "workspace_save", serde_json::json!({"workspace":doc}))
            .unwrap();
        assert!(
            tauri::async_runtime::block_on(open().load())
                .unwrap()
                .doc
                .tabs
                .is_empty()
        );
        let (finished, exited) = std::sync::mpsc::channel();
        // The mock runtime does not implement process exit. Read the disk at
        // the exit boundary, after the real Quit gate and window shutdown.
        quit_with(app.handle().clone(), move |_| finished.send(()).unwrap());
        exited.recv_timeout(Duration::from_secs(8)).unwrap();
        drop(app);
        let saved = tauri::async_runtime::block_on(open().load()).unwrap().doc;
        assert_eq!(saved.active_tab.as_deref(), Some("build"));
        assert!(matches!(saved.tabs.as_slice(), [tab] if matches!(&tab.tree,
            tauminus_domain::workspace::PaneTree::Pane(tauminus_domain::workspace::PaneLaunch::Session {
                host, instance, runtime_id, witness:789, detached:false
            }) if host == "dev-box" && instance == "tmux:123:456" && runtime_id == "$7")));
    }

    fn capture_channel() -> (Channel<LifecycleEvent>, Arc<Mutex<Vec<LifecycleEvent>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&seen);
        let channel = Channel::new(move |body| {
            if let InvokeResponseBody::Json(json) = body
                && let Ok(event) = serde_json::from_str::<LifecycleEvent>(&json)
            {
                seen_clone.lock().unwrap().push(event);
            }
            Ok(())
        });
        (channel, seen)
    }

    #[test]
    fn close_goes_to_tray_by_default_when_tray_is_available() {
        assert_eq!(
            decide_close(CloseSetting::Tray, true),
            CloseAction::HideToTray
        );
    }

    #[test]
    fn close_falls_back_to_minimize_when_tray_is_unavailable() {
        assert_eq!(
            decide_close(CloseSetting::Tray, false),
            CloseAction::MinimizeFallback
        );
    }

    #[test]
    fn close_asks_to_quit_when_set_to_quit_regardless_of_tray() {
        assert_eq!(decide_close(CloseSetting::Quit, true), CloseAction::AskQuit);
        assert_eq!(
            decide_close(CloseSetting::Quit, false),
            CloseAction::AskQuit
        );
    }

    #[test]
    fn minimize_follows_setting_and_falls_back_to_taskbar_without_tray() {
        assert_eq!(
            decide_minimize(MinimizeSetting::Taskbar, true),
            MinimizeAction::Taskbar
        );
        assert_eq!(
            decide_minimize(MinimizeSetting::Tray, true),
            MinimizeAction::HideToTray
        );
        assert_eq!(
            decide_minimize(MinimizeSetting::Tray, false),
            MinimizeAction::Taskbar
        );
    }

    #[test]
    fn linux_tray_availability_rejects_plasma6_without_widget_and_kde_watcher_without_host() {
        // Non-Linux OSes provide a native shell tray.
        assert!(detect_tray_host_available(
            false,
            SniWatcherState::Absent,
            XEmbedTray::Absent,
            false
        ));
        // Linux with a registered StatusNotifier host and confirmed display (GNOME/Waybar or Plasma with widget).
        assert!(detect_tray_host_available(
            true,
            SniWatcherState::HostRegistered,
            XEmbedTray::Absent,
            true
        ));
        // Plasma 6 where watcher reports IsStatusNotifierHostRegistered = true,
        // but the System Tray widget was removed (plasma_widget_confirmed = false).
        assert!(!detect_tray_host_available(
            true,
            SniWatcherState::HostRegistered,
            XEmbedTray::Absent,
            false
        ));
        // Kubuntu/KDE without a System Tray widget: SNI watcher exists without a host,
        // and xembedsniproxy owns _NET_SYSTEM_TRAY_S0 with an unnamed window.
        assert!(!detect_tray_host_available(
            true,
            SniWatcherState::WatcherWithoutHost,
            XEmbedTray::Standalone,
            false
        ));
        assert!(!detect_tray_host_available(
            true,
            SniWatcherState::WatcherWithoutHost,
            XEmbedTray::SniProxy,
            false
        ));
        // Standalone XEmbed tray when no SNI watcher is running.
        assert!(detect_tray_host_available(
            true,
            SniWatcherState::Absent,
            XEmbedTray::Standalone,
            false
        ));
        // No SNI watcher and only an XEmbed proxy or no tray at all.
        assert!(!detect_tray_host_available(
            true,
            SniWatcherState::Absent,
            XEmbedTray::SniProxy,
            false
        ));
        assert!(!detect_tray_host_available(
            true,
            SniWatcherState::Absent,
            XEmbedTray::Absent,
            false
        ));

        let single_edp = ActiveScreens {
            count: 1,
            connected_names: vec!["eDP-1".into()],
        };
        let dual_displays = ActiveScreens {
            count: 2,
            connected_names: vec!["eDP-1".into(), "HDMI-A-1".into()],
        };
        let only_hdmi = ActiveScreens {
            count: 1,
            connected_names: vec!["HDMI-A-1".into()],
        };

        let tray_on_screen_0 = "\
[ScreenMapping]
screenMapping=0:eDP-1,1:HDMI-A-1

[Containments][2]
lastScreen=0
plugin=org.kde.panel

[Containments][2][Applets][8]
plugin=org.kde.plasma.systemtray
";
        let tray_on_disconnected_screen_1 = "\
[ScreenMapping]
screenMapping=0:eDP-1,1:HDMI-A-1

[Containments][1]
lastScreen=0
plugin=org.kde.panel

[Containments][1][Applets][4]
plugin=org.kde.plasma.digitalclock

[Containments][2]
lastScreen=1
plugin=org.kde.panel

[Containments][2][Applets][8]
plugin=org.kde.plasma.systemtray
";
        let tray_on_detached_screen = "\
[Containments][2]
lastScreen=-1
plugin=org.kde.panel

[Containments][2][Applets][8]
plugin=org.kde.plasma.systemtray
";
        let without_tray = "\
[Containments][2]
lastScreen=0
plugin=org.kde.panel

[Containments][2][Applets][4]
plugin=org.kde.plasma.digitalclock
";

        // Connected screen with System Tray widget -> usable.
        assert!(plasma_has_active_system_tray_widget(
            tray_on_screen_0,
            &single_edp
        ));
        // Saved panel on screen 1 (HDMI-A-1) while only eDP-1 is connected -> NOT usable.
        assert!(!plasma_has_active_system_tray_widget(
            tray_on_disconnected_screen_1,
            &single_edp
        ));
        // Same saved panel becomes usable when HDMI-A-1 is connected.
        assert!(plasma_has_active_system_tray_widget(
            tray_on_disconnected_screen_1,
            &dual_displays
        ));
        // Saved panel on screen 0 (eDP-1) while only HDMI-A-1 is connected -> NOT usable.
        assert!(!plasma_has_active_system_tray_widget(
            tray_on_screen_0,
            &only_hdmi
        ));
        // Detached panel (lastScreen=-1), missing widget, or no active displays -> NOT usable.
        assert!(!plasma_has_active_system_tray_widget(
            tray_on_detached_screen,
            &single_edp
        ));
        assert!(!plasma_has_active_system_tray_widget(
            without_tray,
            &single_edp
        ));
        assert!(!plasma_has_active_system_tray_widget(
            tray_on_screen_0,
            &ActiveScreens::default()
        ));
        assert!(!plasma_has_active_system_tray_widget("", &single_edp));

        // Connected-but-disabled monitor in Display Configuration (KScreen / DRM):
        // HDMI-A-1 is physically plugged in (`connected: true`) but disabled (`enabled: false`),
        // so the tray panel saved on HDMI-A-1 has NO visible display route.
        let kscreen_disabled_second = r#"{
            "outputs": [
                { "name": "eDP-1", "connected": true, "enabled": true },
                { "name": "HDMI-A-1", "connected": true, "enabled": false }
            ]
        }"#;
        let active_from_kscreen =
            parse_kscreen_active_screens(kscreen_disabled_second).expect("valid kscreen json");
        assert_eq!(active_from_kscreen.count, 1);
        assert_eq!(active_from_kscreen.connected_names, vec!["eDP-1"]);
        assert!(!plasma_has_active_system_tray_widget(
            tray_on_disconnected_screen_1,
            &active_from_kscreen
        ));

        // Connected AND enabled replica output ("Replica of" eDP-1):
        // KWin exposes one logical output and Plasma removes the replica's panel view,
        // so a tray saved on HDMI-A-1 has NO visible display route.
        let kscreen_replica_second = r#"{
            "outputs": [
                { "id": 1, "name": "eDP-1", "connected": true, "enabled": true, "replicationSource": 0 },
                { "id": 2, "name": "HDMI-A-1", "connected": true, "enabled": true, "replicationSource": 1 }
            ]
        }"#;
        let active_from_replica =
            parse_kscreen_active_screens(kscreen_replica_second).expect("valid replica json");
        assert_eq!(active_from_replica.count, 1);
        assert_eq!(active_from_replica.connected_names, vec!["eDP-1"]);
        assert!(!plasma_has_active_system_tray_widget(
            tray_on_disconnected_screen_1,
            &active_from_replica
        ));

        assert!(is_xembed_proxy_window("xembedsniproxy\0xembedsniproxy\0"));
        assert!(is_xembed_proxy_window("XEmbedSNIProxy"));
        assert!(!is_xembed_proxy_window("trayer\0panel\0"));
        assert!(!is_xembed_proxy_window(""));
    }

    #[test]
    fn hide_probe_serializes_rapid_requests_and_recovers_hidden_window_on_subsequent_failure() {
        let state = LifecycleState::default();
        assert!(!state.set_tray_status(true, false));

        // First probe acquires the single-flight slot; an overlapping probe is rejected.
        let token1 = state.begin_hide_probe().expect("first probe should start");
        assert!(state.begin_hide_probe().is_none());
        let mut applied = Vec::new();
        assert_eq!(
            state.finish_hide_probe(token1, true, |outcome| applied.push(outcome)),
            HideOutcome::HideToTray
        );
        assert_eq!(applied, vec![HideOutcome::HideToTray]);

        // First close hid the window into the tray.
        state.set_in_tray(true);

        // Next probe fails after tray disappears: must ShowAndMinimize so the window
        // returns to the taskbar rather than minimizing while still hidden.
        let (channel, seen) = capture_channel();
        state.set_channel(channel);
        let token2 = state.begin_hide_probe().expect("second probe should start");
        applied.clear();
        assert_eq!(
            state.finish_hide_probe(token2, false, |outcome| applied.push(outcome)),
            HideOutcome::ShowAndMinimize
        );
        assert_eq!(applied, vec![HideOutcome::ShowAndMinimize]);
        assert!(!state.in_tray());
        assert!(!state.tray_available());
        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                LifecycleEvent::RestoredFromTray,
                LifecycleEvent::TrayAvailabilityChanged {
                    tray_available: false,
                    linux_tray_fallback: true,
                },
            ]
        );
    }

    #[test]
    fn hide_probe_cancelled_when_show_or_quit_runs_while_in_flight() {
        let state = LifecycleState::default();
        assert!(!state.set_tray_status(true, false));

        // 1. Show invalidates a pending probe that later succeeds -> must NOT hide.
        let token_show_ok = state.begin_hide_probe().expect("probe should start");
        state.invalidate_hide_probes();
        let mut applied = false;
        assert_eq!(
            state.finish_hide_probe(token_show_ok, true, |_| applied = true),
            HideOutcome::Cancelled
        );
        assert!(!applied);
        assert!(!state.in_tray());

        // 2. Close -> Show -> Close (second probe hides window) -> cancelled first probe fails:
        //    the stale cancelled probe MUST be discarded without clearing `in_tray` or
        //    `tray_available`, so a later tray loss still triggers monitor recovery.
        let token_first = state.begin_hide_probe().expect("first probe should start");
        state.invalidate_hide_probes();
        let token_second = state.begin_hide_probe().expect("second probe should start");
        assert_eq!(
            state.finish_hide_probe(token_second, true, |_| state.set_in_tray(true)),
            HideOutcome::HideToTray
        );
        assert!(state.in_tray());
        assert_eq!(
            state.finish_hide_probe(token_first, false, |_| applied = true),
            HideOutcome::Cancelled
        );
        assert!(!applied);
        assert!(state.in_tray());
        assert!(state.tray_available());

        // Later monitor tray loss still sees `in_tray == true` and recovers the hidden window.
        let mut recovered = false;
        assert!(state.reconcile_tray_availability_and_recover(
            false,
            || false,
            || recovered = true,
        ));
        assert!(recovered);
        assert!(!state.in_tray());

        // 3. If Show/Quit restores the window before the monitor's recovery transition runs,
        //    the serialized recovery decision sees `in_tray == false` and does NOT minimize.
        assert!(!state.set_tray_status(true, false));
        state.set_in_tray(true);
        state.with_window_transition(|| {
            state.invalidate_hide_probes();
            state.set_in_tray(false);
        });
        let mut recovered_after_show = false;
        assert!(!state.reconcile_tray_availability_and_recover(
            false,
            || false,
            || recovered_after_show = true,
        ));
        assert!(!recovered_after_show);

        // Restore tray availability for Quit tests.
        assert!(!state.set_tray_status(true, false));

        // 4. Quit requested while probe is running, probe later succeeds -> must NOT hide Quit dialog.
        let token_quit_ok = state.begin_hide_probe().expect("probe should start");
        let _ = state.request_quit();
        assert_eq!(
            state.finish_hide_probe(token_quit_ok, true, |_| applied = true),
            HideOutcome::Cancelled
        );
        assert!(!applied);

        // 5. Quit requested while probe is running, probe later fails -> must NOT minimize Quit dialog.
        let token_quit_fail = state.begin_hide_probe().expect("probe should start");
        let _ = state.request_quit();
        assert_eq!(
            state.finish_hide_probe(token_quit_fail, false, |_| applied = true),
            HideOutcome::Cancelled
        );
        assert!(!applied);

        // 6. Close-triggered Quit arriving after a Minimize-to-tray probe completed off-thread
        //    but before the UI-thread transition closure validates the token:
        //    the serialized Quit invalidates the token so the UI-thread transition is Cancelled
        //    and cannot hide or minimize the Quit confirmation dialog.
        assert!(!state.set_tray_status(true, false));
        let token_min = state
            .begin_hide_probe()
            .expect("minimize probe should start");
        let off_thread_probe_result = true;
        // Close (set to Quit) arrives before the UI-thread transition runs.
        state.with_window_transition(|| {
            state.invalidate_hide_probes();
            let _ = state.request_quit();
        });
        assert_eq!(
            state.finish_hide_probe(token_min, off_thread_probe_result, |_| applied = true),
            HideOutcome::Cancelled
        );
        assert!(!applied);
        assert!(!state.in_tray());

        // 7. Confirmed quit cancels any pending probe and blocks new probes.
        assert!(!state.set_tray_status(true, false));
        let token_quitting = state.begin_hide_probe().expect("probe should start");
        assert!(state.begin_quit());
        assert_eq!(
            state.finish_hide_probe(token_quitting, true, |_| applied = true),
            HideOutcome::Cancelled
        );
        assert!(!applied);
        assert!(state.begin_hide_probe().is_none());
    }

    #[test]
    fn live_tray_appearance_creates_icon_before_reporting_available() {
        let state = LifecycleState::default();
        assert!(!state.set_tray_status(false, true));

        let (channel, seen) = capture_channel();
        state.set_channel(channel);

        // If creating the tray icon fails, the app stays in fallback mode.
        assert!(!state.reconcile_tray_availability_and_recover(true, || false, || {}));
        assert!(!state.tray_available());
        assert!(state.linux_tray_fallback());
        assert!(seen.lock().unwrap().is_empty());

        // When creating the tray icon succeeds, icon creation runs BEFORE tray_available turns true.
        let mut icon_created_before_available = false;
        assert!(!state.reconcile_tray_availability_and_recover(
            true,
            || {
                icon_created_before_available = !state.tray_available();
                true
            },
            || {},
        ));
        assert!(icon_created_before_available);
        assert!(state.tray_available());
        assert!(!state.linux_tray_fallback());
        assert_eq!(
            *seen.lock().unwrap(),
            vec![LifecycleEvent::TrayAvailabilityChanged {
                tray_available: true,
                linux_tray_fallback: false,
            }]
        );
    }

    #[test]
    fn dbus_property_parser_distinguishes_true_false_and_error() {
        assert_eq!(
            parse_dbus_bool_property("   variant       boolean true\n"),
            Some(true)
        );
        assert_eq!(parse_dbus_bool_property("(<true>,)\n"), Some(true));
        assert_eq!(parse_dbus_bool_property("b true\n"), Some(true));
        assert_eq!(
            parse_dbus_bool_property("   variant       boolean false\n"),
            Some(false)
        );
        assert_eq!(parse_dbus_bool_property("(<false>,)\n"), Some(false));
        assert_eq!(parse_dbus_bool_property("b false\n"), Some(false));
        assert_eq!(parse_dbus_bool_property(""), None);
    }

    #[test]
    fn tray_loss_while_hidden_signals_window_recovery_and_notifies_view() {
        let state = LifecycleState::default();
        assert!(!state.set_tray_status(true, false));

        let (channel, seen) = capture_channel();
        state.set_channel(channel);
        state.set_in_tray(true);

        // Tray host disappears while the window is hidden in the tray.
        assert!(state.set_tray_status(false, true));
        assert!(!state.in_tray());
        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                LifecycleEvent::RestoredFromTray,
                LifecycleEvent::TrayAvailabilityChanged {
                    tray_available: false,
                    linux_tray_fallback: true,
                },
            ]
        );
    }

    #[tokio::test]
    async fn unresponsive_tray_watcher_falls_back_within_timeout() {
        let state = Arc::new(LifecycleState::default());

        // Fast probe succeeds.
        assert!(
            state
                .run_shared_probe(|| async { true }, Duration::from_millis(200))
                .await
        );

        // Overlap order 1 (monitor starts probe -> Close joins -> probe succeeds):
        // BOTH receive `true` and only ONE underlying probe executes.
        let (gate_tx, gate_rx) = tokio::sync::oneshot::channel::<()>();
        let started = Arc::new(tokio::sync::Notify::new());
        let probe_runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let monitor_state = Arc::clone(&state);
        let started_clone = Arc::clone(&started);
        let runs_clone = Arc::clone(&probe_runs);
        let monitor_task = tokio::spawn(async move {
            monitor_state
                .run_shared_probe(
                    move || async move {
                        runs_clone.fetch_add(1, Ordering::SeqCst);
                        started_clone.notify_one();
                        let _ = gate_rx.await;
                        true
                    },
                    Duration::from_millis(400),
                )
                .await
        });
        started.notified().await;
        let close_state = Arc::clone(&state);
        let runs_clone2 = Arc::clone(&probe_runs);
        let close_task = tokio::spawn(async move {
            close_state
                .run_shared_probe(
                    move || async move {
                        runs_clone2.fetch_add(1, Ordering::SeqCst);
                        false
                    },
                    Duration::from_millis(400),
                )
                .await
        });
        tokio::task::yield_now().await;
        let _ = gate_tx.send(());
        assert!(monitor_task.await.unwrap());
        assert!(close_task.await.unwrap());
        assert_eq!(probe_runs.load(Ordering::SeqCst), 1);

        // Overlap order 2 (Close starts probe -> monitor joins -> probe succeeds):
        // BOTH receive `true` (no false tray loss) and only ONE underlying probe executes.
        let (gate_tx2, gate_rx2) = tokio::sync::oneshot::channel::<()>();
        let started2 = Arc::new(tokio::sync::Notify::new());
        let probe_runs2 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let close_state2 = Arc::clone(&state);
        let started2_clone = Arc::clone(&started2);
        let runs2_clone = Arc::clone(&probe_runs2);
        let close_task2 = tokio::spawn(async move {
            close_state2
                .run_shared_probe(
                    move || async move {
                        runs2_clone.fetch_add(1, Ordering::SeqCst);
                        started2_clone.notify_one();
                        let _ = gate_rx2.await;
                        true
                    },
                    Duration::from_millis(400),
                )
                .await
        });
        started2.notified().await;
        let monitor_state2 = Arc::clone(&state);
        let runs2_clone2 = Arc::clone(&probe_runs2);
        let monitor_task2 = tokio::spawn(async move {
            monitor_state2
                .run_shared_probe(
                    move || async move {
                        runs2_clone2.fetch_add(1, Ordering::SeqCst);
                        false
                    },
                    Duration::from_millis(400),
                )
                .await
        });
        tokio::task::yield_now().await;
        let _ = gate_tx2.send(());
        assert!(close_task2.await.unwrap());
        assert!(monitor_task2.await.unwrap());
        assert_eq!(probe_runs2.load(Ordering::SeqCst), 1);

        // Stalled startup / background probe: starts in fallback, times out cleanly,
        // does not spawn extra probes while stuck, and resumes once unblocked.
        assert!(!state.set_tray_status(false, true));
        let (stall_tx, stall_rx) = tokio::sync::oneshot::channel::<()>();
        let extra_spawns = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let stalled = state
            .run_shared_probe(
                move || async move {
                    let _ = stall_rx.await;
                    true
                },
                Duration::from_millis(40),
            )
            .await;
        assert!(!stalled);
        assert!(!state.reconcile_tray_availability_and_recover(stalled, || true, || {}));
        assert!(!state.tray_available());
        assert!(state.linux_tray_fallback());

        for _ in 0..3 {
            let counter = Arc::clone(&extra_spawns);
            let res = state
                .run_shared_probe(
                    move || async move {
                        counter.fetch_add(1, Ordering::SeqCst);
                        true
                    },
                    Duration::from_millis(20),
                )
                .await;
            assert!(!res);
        }
        assert_eq!(extra_spawns.load(Ordering::SeqCst), 0);

        let _ = stall_tx.send(());
        tokio::task::yield_now().await;
        let mut recovered = false;
        for _ in 0..20 {
            if state
                .run_shared_probe(|| async { true }, Duration::from_millis(200))
                .await
            {
                recovered = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(recovered);

        // Bounded child helper kills and reaps a stalled helper process within deadline.
        #[cfg(unix)]
        {
            let stalled_child =
                run_command_with_timeout("sh", &["-c", "sleep 60"], Duration::from_millis(60))
                    .await;
            assert!(stalled_child.is_none());
        }

        // Two sequential successful phases (e.g. D-Bus 100ms + KScreen 450ms = 550ms > 500ms)
        // complete within TRAY_FULL_PROBE_TIMEOUT for BOTH the monitor and a Close-to-tray
        // transition instead of timing out and minimizing at 500ms.
        assert!(TRAY_FULL_PROBE_TIMEOUT > TRAY_PROBE_TIMEOUT * 2);
        assert!(!state.set_tray_status(true, false));
        let close_token = state
            .begin_hide_probe()
            .expect("close hide probe should start");
        let multi_phase = state
            .run_shared_probe(
                || async {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    tokio::time::sleep(Duration::from_millis(450)).await;
                    true
                },
                TRAY_FULL_PROBE_TIMEOUT,
            )
            .await;
        assert!(multi_phase);
        assert_eq!(
            state.finish_hide_probe(close_token, multi_phase, |_| {}),
            HideOutcome::HideToTray
        );

        // Repeated monitor polls with an inner blocking X11 worker that outlives the inner timeout:
        // the outer shared-probe slot finishes and releases, yet the inner SingleFlightBlockingProbe
        // keeps the blocking X11 worker single-flight (never accumulating blocked workers).
        let (x11_tx, x11_rx) = std::sync::mpsc::channel::<()>();
        let (x11_done_tx, x11_done_rx) = tokio::sync::oneshot::channel::<()>();
        let x11_spawns = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        // First poll starts the inner blocking worker and times out its inner wait at 30ms.
        let guard1 = state.xembed_guard();
        let spawns1 = Arc::clone(&x11_spawns);
        let first_x11 = state
            .run_shared_probe(
                move || async move {
                    let res = guard1
                        .run(
                            move || {
                                spawns1.fetch_add(1, Ordering::SeqCst);
                                let _ = x11_rx.recv();
                                let _ = x11_done_tx.send(());
                                XEmbedTray::Standalone
                            },
                            XEmbedTray::Absent,
                            Duration::from_millis(30),
                        )
                        .await;
                    matches!(res, XEmbedTray::Standalone)
                },
                TRAY_FULL_PROBE_TIMEOUT,
            )
            .await;
        assert!(!first_x11);
        assert_eq!(x11_spawns.load(Ordering::SeqCst), 1);

        // Subsequent monitor ticks while that X11 worker is still stuck must NOT spawn new workers.
        for _ in 0..3 {
            let guard = state.xembed_guard();
            let spawns = Arc::clone(&x11_spawns);
            let tick = state
                .run_shared_probe(
                    move || async move {
                        let res = guard
                            .run(
                                move || {
                                    spawns.fetch_add(1, Ordering::SeqCst);
                                    XEmbedTray::Standalone
                                },
                                XEmbedTray::Absent,
                                Duration::from_millis(30),
                            )
                            .await;
                        matches!(res, XEmbedTray::Standalone)
                    },
                    TRAY_FULL_PROBE_TIMEOUT,
                )
                .await;
            assert!(!tick);
        }
        assert_eq!(x11_spawns.load(Ordering::SeqCst), 1);

        // Once the hung X11 worker exits, the next poll runs normally and succeeds.
        drop(x11_tx);
        let _ = x11_done_rx.await;
        let mut x11_recovered = false;
        for _ in 0..20 {
            let guard = state.xembed_guard();
            let res = state
                .run_shared_probe(
                    move || async move {
                        let out = guard
                            .run(
                                || XEmbedTray::Standalone,
                                XEmbedTray::Absent,
                                Duration::from_millis(100),
                            )
                            .await;
                        matches!(out, XEmbedTray::Standalone)
                    },
                    TRAY_FULL_PROBE_TIMEOUT,
                )
                .await;
            if res {
                x11_recovered = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(x11_recovered);
    }

    #[test]
    fn quit_request_before_channel_queues_and_delivers_on_attach_without_quitting() {
        let state = LifecycleState::default();
        assert!(!state.request_quit());
        assert!(!state.is_quitting());
        assert!(state.has_pending_quit());

        let (channel, seen) = capture_channel();
        state.set_channel(channel);
        assert!(!state.has_pending_quit());
        assert!(!state.is_quitting());
        assert_eq!(*seen.lock().unwrap(), vec![LifecycleEvent::QuitRequested]);
    }

    #[test]
    fn quit_request_with_failing_channel_stays_open_and_redelivers_to_next_channel() {
        let state = LifecycleState::default();
        let broken: Channel<LifecycleEvent> =
            Channel::new(|_| Err(tauri::Error::AssetNotFound("closed".into())));
        state.set_channel(broken);

        assert!(!state.request_quit());
        assert!(!state.is_quitting());
        assert!(state.has_pending_quit());

        let (channel, seen) = capture_channel();
        state.set_channel(channel);
        assert!(!state.has_pending_quit());
        assert_eq!(*seen.lock().unwrap(), vec![LifecycleEvent::QuitRequested]);
    }

    #[test]
    fn tray_menu_parses_show_and_quit_only() {
        assert_eq!(
            parse_tray_menu_action(TRAY_MENU_SHOW),
            Some(TrayMenuAction::Show)
        );
        assert_eq!(
            parse_tray_menu_action(TRAY_MENU_QUIT),
            Some(TrayMenuAction::Quit)
        );
        assert_eq!(parse_tray_menu_action("other"), None);
    }

    #[test]
    fn begin_quit_is_idempotent() {
        let state = LifecycleState::default();
        assert!(!state.is_quitting());
        assert!(state.begin_quit());
        assert!(state.is_quitting());
        assert!(!state.begin_quit());
    }
}

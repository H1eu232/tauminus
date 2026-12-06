// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use serde::Serialize;
use specta::Type;
use tauminus_app::host_links::{
    CheckedSnapshot, Fresh, HerdrScan, HostLinks, HostSnapshot, IncompleteState, JournalCursor,
    LinkFailure, LinkSource, LinkStatus, TmuxSessionScan, TmuxVersionRead,
};
use tauminus_app::ports::{BoxFuture, ExecError, SshConnection};
use tauminus_app::vault::{Vault, VaultError};
use tauminus_app::{Connections, HostBook, Login, LoginError, SshHosts};
use tauminus_domain::reconnect::Failure;
use tauminus_domain::{
    ConnectionErrorClass, Freshness, HostConnection, HostId, HostRuntime, HostStatus, Inventory,
    Known, Protocol, RuntimeKind, TmuxVersion, UserName,
};
use tauri::{Manager, State, ipc::Channel};

use crate::hosts::Hosts;
use crate::ipc::{CommandError, ErrorCode};
use crate::{ssh, sync};

#[derive(Default)]
pub(crate) struct SavedLinks {
    links: Option<HostLinks>,
    streams: Mutex<StatusStreams>,
    away_since: Mutex<Option<std::time::Instant>>,
}

const MAX_STATUS_STREAMS_PER_HOST: usize = 16;

#[derive(Default)]
struct StatusStreams {
    generation: u64,
    next_id: u32,
    tasks: HashMap<HostId, HashMap<u32, StatusStream>>,
}

struct StatusStream {
    task: tauri::async_runtime::JoinHandle<()>,
    channel: Channel<LinkView>,
}

impl SavedLinks {
    fn links(&self) -> Result<&HostLinks, CommandError> {
        self.links
            .as_ref()
            .ok_or_else(|| CommandError::new(ErrorCode::NotAllowed, "Saved hosts are unavailable"))
    }

    /// The status of `host`'s link, for what follows it. `None` without saved
    /// hosts.
    /// The incarnation is the number of the link entry the status is of: a host that is
    /// removed and added again has a greater one.
    pub(crate) fn status_with_incarnation(
        &self,
        host: &HostId,
    ) -> Option<(tokio::sync::watch::Receiver<LinkStatus>, u64)> {
        self.links
            .as_ref()
            .map(|links| links.status_with_incarnation(host))
    }

    pub(crate) fn agent_link(&self, host: &HostId) -> Option<tauminus_app::ports::AgentLink> {
        self.links.as_ref().map(|links| links.agent_link(host))
    }

    pub(crate) fn wake(&self) {
        if let Some(links) = &self.links {
            links.wake();
        }
    }

    pub(crate) fn focus(&self, focused: bool) {
        let mut away = self
            .away_since
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !focused {
            *away = Some(std::time::Instant::now());
        } else if away
            .take()
            .is_some_and(|when| when.elapsed().as_secs() >= 15)
        {
            self.wake();
        }
    }
    pub(crate) fn clear_streams(&self) {
        let mut streams = self.streams.lock().unwrap_or_else(PoisonError::into_inner);
        streams.generation = streams.generation.wrapping_add(1);
        for (_, tasks) in streams.tasks.drain() {
            for (_, stream) in tasks {
                stream.task.abort();
            }
        }
    }

    fn retire_removed(&self, before: &Inventory, current: &Inventory) {
        for host in before
            .hosts()
            .filter(|host| current.host(&host.id).is_none())
        {
            if let Some(links) = &self.links {
                links.remove(&host.id);
            }
            let removed = self
                .streams
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .tasks
                .remove(&host.id);
            if let Some(tasks) = removed {
                for (_, stream) in tasks {
                    stream.task.abort();
                    let _ = stream.channel.send(LinkView::Removed);
                }
            }
        }
    }
}

struct SavedSource {
    hosts: Arc<HostBook>,
    vault: Arc<Vault>,
    gate: sync::Gate,
    user: Option<UserName>,
    access: Option<Arc<SshHosts>>,
}

impl SavedSource {
    async fn checked_login(&self, host: &HostId) -> Result<Login, LinkFailure> {
        {
            let inventory = self.hosts.reading().await;
            check_ssh(&inventory, host).map_err(|error| LinkFailure {
                kind: Failure::UnsupportedPlatform,
                class: ConnectionErrorClass::UnsupportedPlatform,
                reason: error.message,
            })?;
        }
        let user = self.user.as_ref().ok_or_else(|| LinkFailure {
            kind: Failure::MissingPermission,
            class: ConnectionErrorClass::MissingPermission,
            reason: "The local SSH user name is unavailable".into(),
        })?;
        let login =
            Login::resolve_transport_gated(&self.hosts, &self.vault, host, user, Some(&self.gate))
                .await
                .map_err(|error| match error {
                    LoginError::Refused(reason) => LinkFailure {
                        kind: Failure::MissingPermission,
                        class: ConnectionErrorClass::MissingPermission,
                        reason,
                    },
                    LoginError::Vault(VaultError::Locked) => LinkFailure {
                        kind: Failure::SignInRequired,
                        class: ConnectionErrorClass::Authentication,
                        reason: "Sign-in needs you".into(),
                    },
                    error => LinkFailure {
                        kind: Failure::MissingPermission,
                        class: ConnectionErrorClass::MissingPermission,
                        reason: error.to_string(),
                    },
                })?;
        let revisions = self.gate.sign_in_changes(host, login.identity.as_ref());
        let login = login.with_sign_in_sources(revisions);
        self.gate
            .check_with(&self.hosts, host, login.identity.as_ref())
            .await
            .map_err(|error| LinkFailure {
                kind: Failure::MissingPermission,
                class: ConnectionErrorClass::MissingPermission,
                reason: error.message,
            })?;
        Ok(login)
    }
}

impl LinkSource for SavedSource {
    fn revisions(&self, host: &HostId) -> tokio::sync::watch::Receiver<u64> {
        self.user.as_ref().map_or_else(
            || self.hosts.changes(),
            |user| self.hosts.transport_changes(host, user),
        )
    }

    fn login<'a>(&'a self, host: &'a HostId) -> BoxFuture<'a, Result<Login, LinkFailure>> {
        Box::pin(self.checked_login(host))
    }

    fn auto_reconnect(&self, host: &HostId) -> bool {
        self.hosts.link_settings(host).auto_reconnect
    }

    fn refresh<'a>(
        &'a self,
        host: &'a HostId,
        connection: &'a Arc<dyn SshConnection>,
    ) -> BoxFuture<'a, Result<CheckedSnapshot, String>> {
        Box::pin(async move {
            let Some(access) = &self.access else {
                return Err("Remote session scanning is unavailable".into());
            };
            let identity = self
                .hosts
                .identity(host)
                .await
                .map_err(|error| error.to_string())?;
            let revisions = self.gate.sign_in_changes(host, identity.as_ref());
            let current = || {
                revisions.iter().all(|revision| {
                    let value = revision.borrow();
                    value.is_multiple_of(2) && matches!(revision.has_changed(), Ok(false))
                })
            };
            self.gate
                .check_with(&self.hosts, host, identity.as_ref())
                .await
                .map_err(|error| error.message)?;
            if !current() {
                return Err("Saved host authorization changed during refresh".into());
            }
            // With what a create would check, so the runtime axis can say
            // why tmux makes no new session there before the person tries:
            // a version too old, or a check that fails.
            let (tmux, tmux_version) = access
                .scan_tmux_state(host, connection)
                .await
                .map_err(|error| format!("Could not read tmux session state: {error}"))?;
            if !current() {
                return Err("Saved host authorization changed during refresh".into());
            }
            let additional = access.scan_snapshot_sources(host, connection).await;
            self.gate
                .check_with(&self.hosts, host, identity.as_ref())
                .await
                .map_err(|error| error.message)?;
            if !current() {
                return Err("Saved host authorization changed during refresh".into());
            }
            let result = snapshot_result(tmux, tmux_version, additional);
            Ok(CheckedSnapshot::new(result, revisions))
        })
    }
}

/// A failed Herdr or journal read keeps the tmux part and says why the rest
/// is missing. An absent Herdr or journal is a complete snapshot.
fn snapshot_result(
    tmux: TmuxSessionScan,
    tmux_version: TmuxVersionRead,
    additional: Result<(HerdrScan, Option<JournalCursor>), ExecError>,
) -> Result<HostSnapshot, IncompleteState> {
    match additional {
        Ok((herdr, journal)) => Ok(HostSnapshot {
            tmux,
            tmux_version,
            herdr,
            journal,
        }),
        Err(error) => Err(IncompleteState {
            reason: error.to_string(),
            tmux: Some(Arc::new(tmux)),
        }),
    }
}

pub(crate) fn manage<R: tauri::Runtime>(
    app: &tauri::App<R>,
    connections: Arc<Connections>,
    vault: Arc<Vault>,
    access: Option<Arc<SshHosts>>,
) {
    app.manage(Arc::clone(&connections));
    let hosts = app.state::<Hosts>();
    let links = match &*hosts {
        Hosts::Ready(hosts) => {
            let source = SavedSource {
                hosts: Arc::clone(hosts),
                vault,
                access,
                gate: app.state::<sync::Gate>().inner().clone(),
                user: ssh::local_user()
                    .ok()
                    .and_then(|user| UserName::parse(&user).ok()),
            };
            Some(HostLinks::new(connections, Arc::new(source)))
        }
        Hosts::Unavailable(_) => None,
    };
    let saved = Arc::new(SavedLinks {
        links,
        ..SavedLinks::default()
    });
    if let Hosts::Ready(book) = &*hosts {
        let weak = Arc::downgrade(&saved);
        assert!(
            book.observe_publications(move |before, inventory| {
                if let Some(saved) = weak.upgrade() {
                    saved.retire_removed(before, inventory);
                }
            }),
            "host link observer already installed"
        );
    }
    app.manage(saved);
}

fn check_ssh(inventory: &Inventory, id: &HostId) -> Result<(), CommandError> {
    let host = inventory
        .host(id)
        .ok_or_else(|| CommandError::new(ErrorCode::NotFound, "No saved host has that ID"))?;
    if host.protocol == Protocol::Ssh {
        Ok(())
    } else {
        Err(CommandError::new(
            ErrorCode::NotAllowed,
            "This host uses a different connection protocol",
        ))
    }
}

pub(crate) async fn with_ssh_host<T>(
    hosts: &Hosts,
    value: &str,
    register: impl FnOnce(HostId) -> Result<T, CommandError>,
) -> Result<T, CommandError> {
    let id = HostId::parse(value)
        .map_err(|error| CommandError::new(ErrorCode::InvalidArgument, error.to_string()))?;
    let inventory = hosts.book()?.reading().await;
    check_ssh(&inventory, &id)?;
    register(id)
}

pub(crate) async fn start_after_open(
    hosts: &Hosts,
    links: &SavedLinks,
    id: &HostId,
) -> Option<impl Future<Output = bool> + use<>> {
    with_ssh_host(hosts, id.as_str(), |id| Ok(links.links()?.start(&id)))
        .await
        .ok()
}

async fn control_link<F: Future<Output = bool>>(
    hosts: &Hosts,
    links: &SavedLinks,
    id: &str,
    control: impl FnOnce(&HostLinks, &HostId) -> F,
) -> Result<(), CommandError> {
    let command = with_ssh_host(hosts, id, |id| Ok(control(links.links()?, &id))).await?;
    if command.await {
        Ok(())
    } else {
        Err(CommandError::new(
            ErrorCode::Cancelled,
            "The saved host link retired",
        ))
    }
}

/// A saved host's status on its three axes (spec 2.4), as the view reads it.
#[derive(Debug, Clone, PartialEq, Serialize, Type)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum LinkView {
    Status {
        connection: ConnectionView,
        runtime: HostRuntimeView,
        freshness: FreshnessView,
        /// Persistent runtimes (`"tmux"`, `"herdr"`) the live host snapshot
        /// confirmed running; empty unless freshness is live.
        runtimes: Vec<String>,
        survives_logout: KnownView,
        survives_reboot: KnownView,
    },
    /// The saved host was deleted; the stream ends.
    Removed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Type)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum ConnectionView {
    Connecting {
        /// The link is up and the host's current state is being read.
        syncing: bool,
    },
    Connected,
    Reconnecting {
        attempt: u32,
        retry_at_ms: f64,
        reason: String,
        class: ErrorClassView,
    },
    NeedsAttention {
        reason: String,
        retry_at_ms: Option<f64>,
        class: ErrorClassView,
    },
    Unreachable {
        since_ms: f64,
        reason: String,
        class: ErrorClassView,
    },
    Disabled,
}

#[derive(Debug, Clone, PartialEq, Serialize, Type)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum HostRuntimeView {
    Unchecked,
    Running {
        version: Option<String>,
    },
    NotRunning,
    /// tmux is not on the host and Herdr does not run: why, for the row.
    NotInstalled {
        reason: String,
    },
    NeedsUpdate {
        /// The runtime to update, as `runtimes` names it: `tmux` or `herdr`.
        name: String,
        version: Option<String>,
        /// Which runtime, and the range Tauminus supports, when known.
        reason: Option<String>,
    },
    CheckFailed {
        reason: String,
    },
}

/// The eight connection error classes of spec 4.3.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ErrorClassView {
    NetworkOrDns,
    Timeout,
    Authentication,
    HostKey,
    ProxyOrJump,
    MissingPermission,
    RuntimeNeedsUpdate,
    UnsupportedPlatform,
}

impl From<ConnectionErrorClass> for ErrorClassView {
    fn from(class: ConnectionErrorClass) -> Self {
        match class {
            ConnectionErrorClass::NetworkOrDns => Self::NetworkOrDns,
            ConnectionErrorClass::Timeout => Self::Timeout,
            ConnectionErrorClass::Authentication => Self::Authentication,
            ConnectionErrorClass::HostKey => Self::HostKey,
            ConnectionErrorClass::ProxyOrJump => Self::ProxyOrJump,
            ConnectionErrorClass::MissingPermission => Self::MissingPermission,
            ConnectionErrorClass::RuntimeNeedsUpdate => Self::RuntimeNeedsUpdate,
            ConnectionErrorClass::UnsupportedPlatform => Self::UnsupportedPlatform,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum KnownView {
    Yes,
    No,
    Unknown,
}

impl From<Known> for KnownView {
    fn from(known: Known) -> Self {
        match known {
            Known::Yes => Self::Yes,
            Known::No => Self::No,
            Known::Unknown => Self::Unknown,
        }
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "absolute dates in milliseconds fit a JavaScript number"
)]
fn milliseconds(value: u64) -> f64 {
    value as f64
}

/// Folds link statuses into a [`HostStatus`]: connection and runtime come
/// from each status, freshness from the order they arrive in.
pub(crate) struct StatusTracker {
    status: HostStatus,
}

impl StatusTracker {
    pub(crate) fn new() -> Self {
        Self {
            status: HostStatus::connecting(),
        }
    }

    /// The view of `link`, with `fresh` the shared record of the host's last
    /// full state, so a late subscriber reads the same freshness and runtime.
    pub(crate) fn update(&mut self, link: &LinkStatus, fresh: &Fresh) -> LinkView {
        let (connection, view) = connection_of(link);
        self.status.connection = connection;
        match link {
            LinkStatus::Connected(snapshot) => self.status.set_runtime(runtime_of(snapshot)),
            // Connected, but the host's state could not be read: the
            // connection stays and the runtime axis shows why (spec 2.4-R3).
            LinkStatus::StateUnavailable(state) => {
                self.status.set_runtime(HostRuntime::CheckFailed {
                    reason: state.reason.clone(),
                });
            }
            // Down: the runtime is the last one the host reported.
            _ => {
                if let Some(snapshot) = &fresh.snapshot {
                    self.status.set_runtime(runtime_of(snapshot));
                }
            }
        }
        // Live only while the link holds a fresh full state; otherwise the
        // time that state was last fresh, the same for every subscriber.
        self.status.freshness = if matches!(link, LinkStatus::Connected(_)) {
            Freshness::Live
        } else {
            fresh
                .at_ms
                .map_or(Freshness::NeverRead, |at_ms| Freshness::Cached { at_ms })
        };
        LinkView::Status {
            connection: view,
            runtime: runtime_view(
                &self.status.runtime,
                match link {
                    LinkStatus::Connected(snapshot) => Some(snapshot),
                    LinkStatus::StateUnavailable(_) => None,
                    _ => fresh.snapshot.as_ref(),
                },
            ),
            freshness: match self.status.freshness {
                // The link records the read before it publishes it; the clock
                // stands in only if it has not.
                Freshness::Live => FreshnessView::Live {
                    at_ms: milliseconds(fresh.at_ms.unwrap_or_else(now_ms)),
                },
                Freshness::Cached { at_ms } => FreshnessView::Cached {
                    at_ms: milliseconds(at_ms),
                },
                Freshness::NeverRead => FreshnessView::NeverRead,
            },
            runtimes: match link {
                LinkStatus::Connected(snapshot) => persistent_runtimes(snapshot),
                _ => Vec::new(),
            },
            survives_logout: self.status.survival.logout.into(),
            survives_reboot: self.status.survival.reboot.into(),
        }
    }
}

/// The connection axis of a link status, for the domain and for the view.
fn connection_of(link: &LinkStatus) -> (HostConnection, ConnectionView) {
    match link {
        LinkStatus::Idle | LinkStatus::Connecting => (
            HostConnection::Connecting,
            ConnectionView::Connecting { syncing: false },
        ),
        LinkStatus::Syncing => (
            HostConnection::Connecting,
            ConnectionView::Connecting { syncing: true },
        ),
        LinkStatus::Connected(_) | LinkStatus::StateUnavailable(_) => {
            (HostConnection::Connected, ConnectionView::Connected)
        }
        LinkStatus::Reconnecting {
            attempt,
            retry_at_ms,
            reason,
            class,
        } => (
            HostConnection::Reconnecting {
                attempt: *attempt,
                next_try_ms: *retry_at_ms,
                reason: *class,
            },
            ConnectionView::Reconnecting {
                attempt: *attempt,
                retry_at_ms: milliseconds(*retry_at_ms),
                reason: reason.clone(),
                class: (*class).into(),
            },
        ),
        LinkStatus::NeedsAttention {
            reason,
            retry_at_ms,
            class,
        } => (
            HostConnection::NeedsAttention { reason: *class },
            ConnectionView::NeedsAttention {
                reason: reason.clone(),
                retry_at_ms: retry_at_ms.map(milliseconds),
                class: (*class).into(),
            },
        ),
        LinkStatus::Unreachable {
            since_ms,
            reason,
            class,
        } => (
            HostConnection::Unreachable {
                since_ms: *since_ms,
                reason: *class,
            },
            ConnectionView::Unreachable {
                since_ms: milliseconds(*since_ms),
                reason: reason.clone(),
                class: (*class).into(),
            },
        ),
        LinkStatus::Disabled => (HostConnection::Disabled, ConnectionView::Disabled),
    }
}

/// The runtime axis as the view reads it; `source` is the snapshot it came
/// from, which names the runtime that needs an update.
fn runtime_view(runtime: &HostRuntime, source: Option<&Arc<HostSnapshot>>) -> HostRuntimeView {
    match runtime {
        HostRuntime::Unchecked => HostRuntimeView::Unchecked,
        HostRuntime::Running { version } => HostRuntimeView::Running {
            version: version.clone(),
        },
        HostRuntime::NotRunning => HostRuntimeView::NotRunning,
        HostRuntime::NotInstalled => HostRuntimeView::NotInstalled {
            reason: "tmux is not installed, or not on the login shell's PATH".to_owned(),
        },
        HostRuntime::NeedsUpdate { runtime, version } => HostRuntimeView::NeedsUpdate {
            name: runtime_name(*runtime).to_owned(),
            version: version.clone(),
            reason: match runtime {
                RuntimeKind::Herdr => source.and_then(|snapshot| match &snapshot.herdr {
                    HerdrScan::NeedsUpdate { version } => Some(format!(
                        "Herdr {version} needs an update. {}",
                        crate::inventory::HERDR_RANGE
                    )),
                    _ => None,
                }),
                RuntimeKind::Tmux | RuntimeKind::Plain => version.as_ref().map(|version| {
                    let running = source.is_some_and(|snapshot| {
                        matches!(snapshot.tmux, TmuxSessionScan::Sessions(_))
                    });
                    format!(
                        "tmux {version} needs an update: new tmux sessions need tmux {}.{} or later.{}",
                        TmuxVersion::MIN.major,
                        TmuxVersion::MIN.minor,
                        if running {
                            " Its running sessions still open."
                        } else {
                            ""
                        }
                    )
                }),
            },
        },
        HostRuntime::CheckFailed { reason } => HostRuntimeView::CheckFailed {
            reason: reason.clone(),
        },
    }
}

/// A runtime as the view names it, as in `runtimes`.
fn runtime_name(runtime: RuntimeKind) -> &'static str {
    match runtime {
        RuntimeKind::Plain => "plain",
        RuntimeKind::Tmux => "tmux",
        RuntimeKind::Herdr => "herdr",
    }
}

/// The persistent runtimes a host snapshot shows running.
fn persistent_runtimes(snapshot: &HostSnapshot) -> Vec<String> {
    let mut runtimes = Vec::new();
    if matches!(snapshot.herdr, HerdrScan::Running { .. }) {
        runtimes.push("herdr".into());
    }
    if matches!(snapshot.tmux, TmuxSessionScan::Sessions(_)) {
        runtimes.push("tmux".into());
    }
    runtimes
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| u64::try_from(elapsed.as_millis()).ok())
        .unwrap_or(0)
}

/// The freshness axis: live, cached at the time the host's state was last
/// fresh, or never read (spec 2.4-R1, 4.6-R6).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Type)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum FreshnessView {
    /// Read at `at_ms`, and the link still holds that state.
    Live {
        at_ms: f64,
    },
    Cached {
        at_ms: f64,
    },
    NeverRead,
}

/// The runtime axis from a full host snapshot. A runtime that refuses what
/// the person may ask of it (a Herdr core outside the supported range, a
/// tmux too old to create a session or whose version check fails) is the
/// axis's issue even while the other runtime runs (spec 2.4-R3).
fn runtime_of(snapshot: &HostSnapshot) -> HostRuntime {
    // A core outside the supported range is told apart from an empty one.
    if let HerdrScan::NeedsUpdate { version } = &snapshot.herdr {
        return HostRuntime::NeedsUpdate {
            runtime: RuntimeKind::Herdr,
            version: Some(version.clone()),
        };
    }
    let tmux_version = match &snapshot.tmux_version {
        TmuxVersionRead::Read(version) => Some(version),
        TmuxVersionRead::NotAsked => None,
        // Listing worked, and a create would fail on this check.
        TmuxVersionRead::Failed(error) => {
            return HostRuntime::CheckFailed {
                reason: format!("tmux sessions are listed, but new ones cannot start: {error}"),
            };
        }
    };
    let tmux_too_old = tmux_version
        .and_then(|version| TmuxVersion::parse(version))
        .is_some_and(|version| version < TmuxVersion::MIN);
    if tmux_too_old && !matches!(snapshot.tmux, TmuxSessionScan::NotInstalled) {
        return HostRuntime::NeedsUpdate {
            runtime: RuntimeKind::Tmux,
            version: tmux_version.cloned(),
        };
    }
    if let HerdrScan::Running { version, .. } = &snapshot.herdr {
        return HostRuntime::Running {
            version: Some(version.clone()),
        };
    }
    match snapshot.tmux {
        TmuxSessionScan::Sessions(_) => HostRuntime::Running {
            version: tmux_version.cloned(),
        },
        TmuxSessionScan::NotRunning => HostRuntime::NotRunning,
        // A stopped server is no issue; a missing tmux is one.
        TmuxSessionScan::NotInstalled => HostRuntime::NotInstalled,
    }
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn link_status(
    hosts: State<'_, Hosts>,
    links: State<'_, Arc<SavedLinks>>,
    id: String,
    on_status: Channel<LinkView>,
) -> Result<u32, CommandError> {
    let generation = links
        .streams
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .generation;
    with_ssh_host(&hosts, &id, |id| {
        let mut streams = links.streams.lock().unwrap_or_else(PoisonError::into_inner);
        if streams.generation != generation {
            return Err(CommandError::new(ErrorCode::Cancelled, "The view reloaded"));
        }
        if let Some(tasks) = streams.tasks.get_mut(&id) {
            tasks.retain(|_, stream| !stream.task.inner().is_finished());
            if tasks.len() >= MAX_STATUS_STREAMS_PER_HOST {
                return Err(CommandError::new(
                    ErrorCode::NotAllowed,
                    "Too many link status subscriptions",
                ));
            }
        }
        let subscription = streams.next_id;
        streams.next_id = subscription.checked_add(1).ok_or_else(|| {
            CommandError::new(ErrorCode::Internal, "Link status id space exhausted")
        })?;
        let mut link = links.links()?.watch(&id);
        let channel = on_status.clone();
        let task = tauri::async_runtime::spawn(async move {
            let mut tracker = StatusTracker::new();
            loop {
                // The status and the fresh state published with it.
                let (current, fresh) = link.current();
                let view = tracker.update(&current, &fresh);
                if on_status.send(view).is_err() || link.changed().await.is_err() {
                    break;
                }
            }
        });
        streams
            .tasks
            .entry(id)
            .or_default()
            .insert(subscription, StatusStream { task, channel });
        Ok(subscription)
    })
    .await
}

#[tauri::command]
#[specta::specta]
#[expect(clippy::needless_pass_by_value, reason = "Tauri injects command state")]
pub(crate) fn link_status_release(
    links: State<'_, Arc<SavedLinks>>,
    id: String,
    subscription: u32,
) -> Result<(), CommandError> {
    let id = HostId::parse(&id)
        .map_err(|error| CommandError::new(ErrorCode::InvalidArgument, error.to_string()))?;
    let mut streams = links.streams.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(tasks) = streams.tasks.get_mut(&id) {
        if let Some(stream) = tasks.remove(&subscription) {
            stream.task.abort();
        }
        if tasks.is_empty() {
            streams.tasks.remove(&id);
        }
    }
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn link_reconnect(
    hosts: State<'_, Hosts>,
    links: State<'_, Arc<SavedLinks>>,
    broker: State<'_, Arc<ssh::PromptBroker>>,
    id: String,
    on_prompt: Channel<ssh::PromptRequest>,
) -> Result<(), CommandError> {
    control_link(&hosts, &links, &id, |links, id| {
        links.reconnect(id, ssh::prompter(&broker, on_prompt))
    })
    .await
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn link_cancel(
    hosts: State<'_, Hosts>,
    links: State<'_, Arc<SavedLinks>>,
    id: String,
) -> Result<(), CommandError> {
    control_link(&hosts, &links, &id, HostLinks::cancel).await
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn link_disable(
    hosts: State<'_, Hosts>,
    links: State<'_, Arc<SavedLinks>>,
    id: String,
    disabled: bool,
) -> Result<(), CommandError> {
    control_link(&hosts, &links, &id, |links, id| links.disable(id, disabled)).await
}

#[tauri::command]
#[specta::specta]
#[expect(clippy::needless_pass_by_value, reason = "Tauri injects command state")]
pub(crate) fn link_wake(links: State<'_, Arc<SavedLinks>>) {
    links.wake();
}

#[cfg(test)]
mod tests;

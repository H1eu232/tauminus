// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Supervision of a saved SSH host's shared transport.

use std::collections::hash_map::RandomState;
use std::collections::{BTreeMap, HashMap};
use std::future::{Future, pending};
use std::hash::BuildHasher as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tauminus_domain::reconnect::{Failure, Ladder, Retry};
use tauminus_domain::{ConnectionErrorClass, HostId, SessionKey};
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio::time::{Instant, sleep, timeout};

use crate::connections::{BackgroundLoginError, Connections, Login, SignInSource, sign_in_guards};
use crate::ports::{BoxFuture, Clock as _, ConnectError, Prompter, SshConnection, SystemClock};

/// How long the first state of a host may take to arrive after a connect
/// (spec 4.6-R1). Fixed: it covers the host's answer, which no setting bounds.
const FIRST_DATA: Duration = Duration::from_secs(60);
/// How long an automatic dial may wait for the dial gate and for its login to
/// resolve, before any network call. Fixed: nothing here touches the host.
const PREPARE: Duration = Duration::from_secs(60);
const SILENCE: Duration = Duration::from_secs(5);
const ANSWER: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TmuxSessionIdentity {
    pub key: SessionKey,
    pub created_seconds: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TmuxSessionScan {
    NotInstalled,
    NotRunning,
    Sessions(Vec<TmuxSessionIdentity>),
}

/// One live terminal of a Herdr core (ADR 0044).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HerdrSession {
    pub key: SessionKey,
    /// `None` when the terminal's metadata could not be read.
    pub created_ms: Option<u64>,
    pub name: Option<String>,
    /// Directory the terminal started in.
    pub cwd: Option<String>,
    /// Current working directory reported by the foreground process.
    pub current_dir: Option<String>,
    pub labels: BTreeMap<String, String>,
    /// The core listed the terminal's address and the rest of its entry could
    /// not be read. The session is still listed, so it can be attached by
    /// hand (spec 6.4-R5).
    pub metadata_unavailable: bool,
}

/// The label a terminal started by the Herdr app carries (ADR 0044).
pub const HERDR_SPACE_LABEL: &str = "herdr.space";

impl HerdrSession {
    /// The Herdr space the terminal belongs to, from its label. O(log L).
    #[must_use]
    pub fn space(&self) -> Option<&str> {
        self.labels
            .get(HERDR_SPACE_LABEL)
            .map(String::as_str)
            .filter(|space| !space.is_empty())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HerdrScan {
    Absent,
    Running {
        version: String,
        sessions: Vec<HerdrSession>,
    },
    /// A core answered with a protocol generation or a version outside the
    /// supported range (ADR 0044). Its terminals are not read.
    NeedsUpdate {
        version: String,
    },
}

/// Upper bound of complete journal records at the time of the refresh.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JournalCursor {
    pub generation: u64,
    pub created_ms: u64,
    pub offset: u64,
}

/// The host's tmux version as `tmux -V` gives it, the check a create runs
/// before it makes a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TmuxVersionRead {
    /// Not asked: tmux is not on the host.
    NotAsked,
    /// The version as `tmux -V` names it (`3.1c`).
    Read(String),
    /// The check failed, so a create fails with it: why.
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostSnapshot {
    pub tmux: TmuxSessionScan,
    /// What `tmux -V`, the check a create runs, said at this read.
    pub tmux_version: TmuxVersionRead,
    pub herdr: HerdrScan,
    pub journal: Option<JournalCursor>,
}

/// The snapshot result and authorization revisions captured for its read.
#[derive(Debug)]
pub struct CheckedSnapshot {
    result: Result<HostSnapshot, IncompleteState>,
    authorizations: Vec<SignInSource>,
}

impl CheckedSnapshot {
    pub fn new(
        result: Result<HostSnapshot, IncompleteState>,
        authorizations: impl IntoIterator<Item = watch::Receiver<u64>>,
    ) -> Self {
        Self {
            result,
            authorizations: authorizations
                .into_iter()
                .map(SignInSource::approval)
                .collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncompleteState {
    pub reason: String,
    pub tmux: Option<Arc<TmuxSessionScan>>,
}

impl From<String> for IncompleteState {
    fn from(reason: String) -> Self {
        Self { reason, tmux: None }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkStatus {
    Idle,
    Connecting,
    Syncing,
    Connected(Arc<HostSnapshot>),
    StateUnavailable(IncompleteState),
    Reconnecting {
        attempt: u32,
        retry_at_ms: u64,
        reason: String,
        class: ConnectionErrorClass,
    },
    NeedsAttention {
        reason: String,
        retry_at_ms: Option<u64>,
        class: ConnectionErrorClass,
    },
    Unreachable {
        since_ms: u64,
        reason: String,
        class: ConnectionErrorClass,
    },
    Disabled,
}

impl LinkStatus {
    /// The link to the host cannot be used now and is being retried, waits
    /// for the user, or was disabled. What was seen through it may be out of
    /// date (spec 9.2-R13). Starting out (`Idle`, `Connecting`, `Syncing`) and
    /// a link that is up, with its state read or not, are not.
    #[must_use]
    pub const fn is_lost(&self) -> bool {
        matches!(
            self,
            Self::Reconnecting { .. }
                | Self::NeedsAttention { .. }
                | Self::Unreachable { .. }
                | Self::Disabled
        )
    }
}

#[derive(Debug)]
pub struct LinkFailure {
    pub kind: Failure,
    /// Which of the eight classes of spec 4.3 the view shows.
    pub class: ConnectionErrorClass,
    pub reason: String,
}

impl From<ConnectError> for LinkFailure {
    fn from(error: ConnectError) -> Self {
        let kind = match &error {
            ConnectError::HostKeyChanged { .. }
            | ConnectError::HostKeyRevoked { .. }
            | ConnectError::HostKeyRejected { .. } => Failure::HostKey,
            ConnectError::AuthFailed { .. } => Failure::Authentication,
            ConnectError::Protocol(_) | ConnectError::Cancelled | ConnectError::Secret(_) => {
                Failure::SignInRequired
            }
            ConnectError::HostDisabled => Failure::MissingPermission,
            ConnectError::Io(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                Failure::MissingPermission
            }
            _ => Failure::Passing,
        };
        Self {
            kind,
            class: error_class(&error),
            reason: error.to_string(),
        }
    }
}

/// The class of spec 4.3 a connect error belongs to.
pub fn error_class(error: &ConnectError) -> ConnectionErrorClass {
    match error {
        ConnectError::Timeout { .. } => ConnectionErrorClass::Timeout,
        ConnectError::Proxy(_) => ConnectionErrorClass::ProxyOrJump,
        ConnectError::HostKeyChanged { .. }
        | ConnectError::HostKeyRevoked { .. }
        | ConnectError::HostKeyRejected { .. } => ConnectionErrorClass::HostKey,
        ConnectError::AuthFailed { .. }
        | ConnectError::LoginChanged
        | ConnectError::Protocol(_)
        | ConnectError::Cancelled
        | ConnectError::Secret(_) => ConnectionErrorClass::Authentication,
        // The host answered; the saved folder is not one the login can use.
        ConnectError::HostDisabled | ConnectError::FolderUnavailable(_) => {
            ConnectionErrorClass::MissingPermission
        }
        ConnectError::Io(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            ConnectionErrorClass::MissingPermission
        }
        ConnectError::Io(error) if error.kind() == std::io::ErrorKind::TimedOut => {
            ConnectionErrorClass::Timeout
        }
        ConnectError::Resolve { .. } | ConnectError::Refused { .. } | ConnectError::Io(_) => {
            ConnectionErrorClass::NetworkOrDns
        }
    }
}

impl From<BackgroundLoginError> for LinkFailure {
    fn from(error: BackgroundLoginError) -> Self {
        match error {
            BackgroundLoginError::Connect(error) => error.into(),
            BackgroundLoginError::PromptRequired => Self {
                kind: Failure::SignInRequired,
                class: ConnectionErrorClass::Authentication,
                reason: error.to_string(),
            },
        }
    }
}

/// The composition edge checks saved SSH protocol, current configuration,
/// credentials and authorization for every dial. Revisions invalidate
/// attempts and snapshots taken against older input.
pub trait LinkSource: Send + Sync + 'static {
    /// Changes to this host's effective saved login.
    fn revisions(&self, host: &HostId) -> watch::Receiver<u64>;

    fn login<'a>(&'a self, host: &'a HostId) -> BoxFuture<'a, Result<Login, LinkFailure>>;

    /// Whether a link of `host` that fails is retried by itself (settings
    /// group Connections). Read when a connect starts, so a change applies
    /// to the next connect. Retries by default.
    fn auto_reconnect(&self, _host: &HostId) -> bool {
        true
    }

    /// Reads fresh remote state over `connection`. An
    /// unavailable source returns its reason. This operation is read-only
    /// on the host and never replays earlier calls.
    fn refresh<'a>(
        &'a self,
        host: &'a HostId,
        connection: &'a Arc<dyn SshConnection>,
    ) -> BoxFuture<'a, Result<CheckedSnapshot, String>>;
}

pub(crate) struct AuthorizationEdit(watch::Sender<u64>);

impl AuthorizationEdit {
    pub(crate) fn begin(revision: &watch::Sender<u64>) -> Self {
        revision.send_modify(|value| *value = value.wrapping_add(1));
        Self(revision.clone())
    }
}

impl Drop for AuthorizationEdit {
    fn drop(&mut self) {
        self.0.send_modify(|value| *value = value.wrapping_add(1));
    }
}

enum Command {
    Start,
    Reconnect(Arc<dyn Prompter>),
    Cancel,
    Disable(bool),
}

struct Control {
    command: Command,
    handled: oneshot::Sender<()>,
}

struct Link {
    // Only this entry owns the sender. Removing it retires outstanding launches
    // synchronously, even while the old status worker is being cancelled.
    lifetime: watch::Sender<()>,
    status: watch::Sender<LinkStatus>,
    fresh: Arc<Mutex<Fresh>>,
    runner: Option<Runner>,
    /// Which entry this is: numbers are taken from one counter of the
    /// [`HostLinks`], rise with each entry made and are never reused, so of two
    /// entries of a host (one removed, one made after) the later has the greater.
    incarnation: u64,
}

impl Link {
    fn new(incarnation: u64) -> Self {
        Self {
            status: watch::Sender::new(LinkStatus::Idle),
            lifetime: watch::Sender::new(()),
            fresh: Arc::default(),
            runner: None,
            incarnation,
        }
    }
}

/// The last full state of a host and when it was fresh.
#[derive(Debug, Clone, Default)]
pub struct Fresh {
    /// Unix milliseconds the last full state was read. Losing the link does
    /// not move it: a state read hours before a loss is cached from then.
    /// `None` before any full state was read.
    pub at_ms: Option<u64>,
    /// The last full state read, kept while the link is down.
    pub snapshot: Option<Arc<HostSnapshot>>,
}

/// A view's subscription to a link: its status together with the last fresh
/// state, kept with the shared link so every view, however late it
/// subscribes, reads the same snapshot and time (spec 2.4-R1, 4.6-R6).
///
/// The link publishes a status and its fresh record in one step, under the
/// record's lock, and [`LinkWatch::current`] reads both under it: a status
/// is never read with the time of a newer or an older state.
#[derive(Debug)]
pub struct LinkWatch {
    status: watch::Receiver<LinkStatus>,
    fresh: Arc<Mutex<Fresh>>,
}

impl LinkWatch {
    /// The status and the fresh record published with it, marked seen. O(1)
    /// and a reference count.
    pub fn current(&mut self) -> (LinkStatus, Fresh) {
        let fresh = self.fresh.lock().unwrap_or_else(PoisonError::into_inner);
        let status = self.status.borrow_and_update().clone();
        (status, fresh.clone())
    }

    /// Waits for a status not yet seen.
    ///
    /// # Errors
    /// When the link is gone.
    pub async fn changed(&mut self) -> Result<(), watch::error::RecvError> {
        self.status.changed().await
    }
}

/// The worker's status, which it publishes with the last fresh state in one
/// step, so a reader never pairs a status with another state's record.
struct StatusOut {
    status: watch::Sender<LinkStatus>,
    fresh: Arc<Mutex<Fresh>>,
}

impl StatusOut {
    fn borrow(&self) -> watch::Ref<'_, LinkStatus> {
        self.status.borrow()
    }

    fn send_replace(&self, next: LinkStatus) -> LinkStatus {
        // The record and the status change under one lock: a
        // [`LinkWatch::current`] sees both before or both after.
        let mut fresh = self.fresh.lock().unwrap_or_else(PoisonError::into_inner);
        if let LinkStatus::Connected(snapshot) = &next {
            fresh.snapshot = Some(Arc::clone(snapshot));
            fresh.at_ms = Some(SystemClock.unix_ms());
        }
        let previous = self.status.send_replace(next);
        drop(fresh);
        previous
    }
}

struct Runner {
    commands: mpsc::Sender<Control>,
    wake: Arc<Notify>,
    active: Arc<Mutex<bool>>,
    worker: tokio::task::JoinHandle<()>,
}

impl Drop for Runner {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

/// One supervised shared connection per saved host. Private shell
/// transports continue to belong to their own sessions.
pub struct HostLinks {
    connections: Arc<Connections>,
    source: Arc<dyn LinkSource>,
    links: Mutex<HashMap<HostId, Link>>,
    incarnations: AtomicU64,
}

impl std::fmt::Debug for HostLinks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostLinks").finish_non_exhaustive()
    }
}

impl HostLinks {
    pub fn new(connections: Arc<Connections>, source: Arc<dyn LinkSource>) -> Self {
        Self {
            connections,
            source,
            links: Mutex::default(),
            incarnations: AtomicU64::new(0),
        }
    }

    pub fn status(&self, host: &HostId) -> watch::Receiver<LinkStatus> {
        self.entry(host, |link| link.status.subscribe())
    }

    /// `host`'s status with its last fresh state, read together; the record
    /// is shared by every subscriber.
    pub fn watch(&self, host: &HostId) -> LinkWatch {
        self.entry(host, |link| LinkWatch {
            status: link.status.subscribe(),
            fresh: Arc::clone(&link.fresh),
        })
    }

    /// The status of `host`'s link with the incarnation of the entry it is of. A
    /// host that is removed and added again has a new entry with a greater
    /// number, so a follower that holds an older one knows it is behind.
    pub fn status_with_incarnation(&self, host: &HostId) -> (watch::Receiver<LinkStatus>, u64) {
        self.entry(host, |link| (link.status.subscribe(), link.incarnation))
    }

    /// Captures the lifetime of this saved host entry for dispatch and token recovery.
    pub fn agent_link(&self, host: &HostId) -> crate::ports::AgentLink {
        self.entry(host, |link| {
            crate::ports::AgentLink(link.lifetime.subscribe())
        })
    }

    /// Starts monitoring after an explicit open, without prompting or
    /// resetting a link already in use or waiting to retry.
    pub fn start(&self, host: &HostId) -> impl Future<Output = bool> + use<> {
        self.command(host, Command::Start)
    }

    /// Selects the current worker now, then waits for it to apply the control
    /// when the returned future is polled. False if the worker retired first.
    pub fn reconnect(
        &self,
        host: &HostId,
        prompter: Arc<dyn Prompter>,
    ) -> impl Future<Output = bool> + use<> {
        self.command(host, Command::Reconnect(prompter))
    }

    pub fn cancel(&self, host: &HostId) -> impl Future<Output = bool> + use<> {
        self.command(host, Command::Cancel)
    }

    pub fn disable(&self, host: &HostId, disabled: bool) -> impl Future<Output = bool> + use<> {
        self.command(host, Command::Disable(disabled))
    }

    pub fn wake(&self) {
        let links = self.links.lock().unwrap_or_else(PoisonError::into_inner);
        for runner in links.values().filter_map(|link| link.runner.as_ref()) {
            runner.wake.notify_one();
        }
    }

    /// Retires a deleted host's worker and shared registry entry. Existing
    /// consumers keep their leases until their own operations end.
    pub fn remove(&self, host: &HostId) {
        let mut links = self.links.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(runner) = links.remove(host).and_then(|link| link.runner) {
            // Serialize retirement with the worker's disconnect and mode
            // updates before allowing a replacement under the same ID.
            *runner.active.lock().unwrap_or_else(PoisonError::into_inner) = false;
        }
        self.connections.retire_host(host);
    }

    fn command(&self, host: &HostId, command: Command) -> impl Future<Output = bool> + use<> {
        let commands = self.entry(host, |link| {
            link.runner
                .get_or_insert_with(|| {
                    self.spawn(
                        host,
                        StatusOut {
                            status: link.status.clone(),
                            fresh: Arc::clone(&link.fresh),
                        },
                    )
                })
                .commands
                .clone()
        });
        async move {
            let (handled, applied) = oneshot::channel();
            commands.send(Control { command, handled }).await.is_ok() && applied.await.is_ok()
        }
    }

    fn entry<T>(&self, host: &HostId, get: impl FnOnce(&mut Link) -> T) -> T {
        let mut links = self.links.lock().unwrap_or_else(PoisonError::into_inner);
        get(links
            .entry(host.clone())
            .or_insert_with(|| Link::new(self.incarnations.fetch_add(1, Ordering::Relaxed) + 1)))
    }

    fn spawn(&self, host: &HostId, status: StatusOut) -> Runner {
        let (commands, receiver) = mpsc::channel(8);
        let wake = Arc::new(Notify::new());
        let worker = Worker {
            host: host.clone(),
            connections: Arc::clone(&self.connections),
            source: Arc::clone(&self.source),
            status,
            work: Box::pin(pending()),
            heartbeat: Box::pin(pending()),
            lease: None,
            probe: Arc::new(Notify::new()),
            ladder: Ladder::default(),
            retries: true,
            started: Instant::now(),
            random: RandomState::new(),
            last_error: None,
        };
        let active = Arc::new(Mutex::new(true));
        let worker = tokio::spawn(worker.run(receiver, Arc::clone(&wake), Arc::clone(&active)));
        Runner {
            commands,
            wake,
            active,
            worker,
        }
    }
}

enum Progress {
    Dialed(Result<Arc<dyn SshConnection>, LinkFailure>),
    Refreshed(Result<CheckedSnapshot, String>),
    Retry,
}

struct Worker {
    host: HostId,
    connections: Arc<Connections>,
    source: Arc<dyn LinkSource>,
    status: StatusOut,
    work: BoxFuture<'static, Progress>,
    heartbeat: BoxFuture<'static, ()>,
    lease: Option<Arc<dyn SshConnection>>,
    probe: Arc<Notify>,
    ladder: Ladder,
    /// Whether a failure of the connect now running is retried; read when
    /// it began.
    retries: bool,
    started: Instant,
    random: RandomState,
    last_error: Option<(u64, String, ConnectionErrorClass)>,
}

impl Worker {
    async fn run(
        mut self,
        mut commands: mpsc::Receiver<Control>,
        wake: Arc<Notify>,
        active: Arc<Mutex<bool>>,
    ) {
        let mut revisions = self.source.revisions(&self.host);
        loop {
            tokio::select! {
                biased;
                command = commands.recv() => match command {
                    Some(Control { command, handled }) => {
                        let active = active.lock().unwrap_or_else(PoisonError::into_inner);
                        if !*active { break; }
                        self.control(command);
                        let _ = handled.send(());
                    },
                    None => break,
                },
                revised = revisions.changed() => {
                    if revised.is_err() {
                        self.stop(false);
                        self.unreachable("The host configuration is unavailable".into());
                        break;
                    }
                    let connecting = matches!(*self.status.borrow(), LinkStatus::Connecting);
                    if self.lease.is_some() || connecting {
                        self.begin(None);
                    }
                },
                () = wake.notified() => {
                    let retry = matches!(*self.status.borrow(), LinkStatus::Reconnecting { .. });
                    if self.lease.is_some() {
                        self.probe.notify_one();
                    } else if retry {
                        self.begin(None);
                    }
                },
                () = &mut self.heartbeat => {
                    let active = active.lock().unwrap_or_else(PoisonError::into_inner);
                    if !*active { break; }
                    self.stop(true);
                    self.failed(LinkFailure {
                        kind: Failure::Passing,
                        class: ConnectionErrorClass::Timeout,
                        reason: "The SSH link stopped answering".into(),
                    });
                },
                progress = &mut self.work => {
                    let active = active.lock().unwrap_or_else(PoisonError::into_inner);
                    if !*active { break; }
                    match progress {
                        Progress::Dialed(Ok(lease)) => self.refresh(lease),
                        Progress::Dialed(Err(error)) => self.failed(error),
                        Progress::Refreshed(result) => {
                            self.work = Box::pin(pending());
                            let _revision = revisions.borrow();
                            if matches!(revisions.has_changed(), Ok(false)) {
                                match result {
                                    Ok(checked) => {
                                        if let Ok(_approval) = sign_in_guards(&checked.authorizations)
                                            && self.lease.as_ref().is_some_and(|lease| lease.is_open())
                                        {
                                            self.status.send_replace(match checked.result {
                                                Ok(snapshot) => LinkStatus::Connected(Arc::new(snapshot)),
                                                Err(state) => LinkStatus::StateUnavailable(state),
                                            });
                                        } else {
                                            self.status.send_replace(LinkStatus::StateUnavailable(
                                                "The host link or its authorization changed during refresh".to_owned().into(),
                                            ));
                                        }
                                    }
                                    Err(reason) => {
                                        self.status.send_replace(LinkStatus::StateUnavailable(reason.into()));
                                    }
                                }
                            }
                        },
                        Progress::Retry => self.begin(None),
                    }
                },
            }
        }
    }

    fn control(&mut self, command: Command) {
        let status = self.status.borrow().clone();
        match command {
            Command::Start
                if matches!(status, LinkStatus::Idle | LinkStatus::Unreachable { .. }) =>
            {
                self.begin(None);
            }
            Command::Reconnect(prompter) if status != LinkStatus::Disabled => {
                self.begin(Some(prompter));
            }
            Command::Cancel
                if matches!(
                    status,
                    LinkStatus::Connecting
                        | LinkStatus::Syncing
                        | LinkStatus::Reconnecting { .. }
                        | LinkStatus::NeedsAttention {
                            retry_at_ms: Some(_),
                            ..
                        }
                ) =>
            {
                self.stop(false);
                self.unreachable("Connection cancelled".into());
            }
            Command::Disable(true) => {
                self.stop(true);
                self.connections.set_disabled(&self.host, true);
                self.status.send_replace(LinkStatus::Disabled);
            }
            Command::Disable(false) if status == LinkStatus::Disabled => {
                self.connections.set_disabled(&self.host, false);
                self.status.send_replace(LinkStatus::Idle);
            }
            _ => {}
        }
    }

    fn stop(&mut self, disconnect: bool) {
        self.work = Box::pin(pending());
        self.heartbeat = Box::pin(pending());
        if let Some(lease) = self.lease.take()
            && disconnect
            && let Some(link) = lease.link()
        {
            link.disconnect();
        }
    }

    fn begin(&mut self, prompter: Option<Arc<dyn Prompter>>) {
        self.stop(false);
        self.retries = self.source.auto_reconnect(&self.host);
        self.status.send_replace(LinkStatus::Connecting);
        let source = Arc::clone(&self.source);
        let connections = Arc::clone(&self.connections);
        let host = self.host.clone();
        self.work = Box::pin(async move {
            Progress::Dialed(dial(&connections, source.as_ref(), &host, prompter).await)
        });
    }

    fn refresh(&mut self, lease: Arc<dyn SshConnection>) {
        if lease.link().is_none() {
            self.failed(LinkFailure {
                kind: Failure::UnsupportedPlatform,
                class: ConnectionErrorClass::UnsupportedPlatform,
                reason: "This connection cannot monitor an SSH link".into(),
            });
            return;
        }
        self.ladder.connected(self.elapsed_ms());
        self.last_error = None;
        self.lease = Some(Arc::clone(&lease));
        let probe = Arc::clone(&self.probe);
        self.heartbeat = Box::pin(monitor(Arc::clone(&lease), probe));
        self.refresh_state(lease);
    }

    fn refresh_state(&mut self, lease: Arc<dyn SshConnection>) {
        self.status.send_replace(LinkStatus::Syncing);
        let source = Arc::clone(&self.source);
        let host = self.host.clone();
        self.work = Box::pin(async move {
            Progress::Refreshed(
                timeout(FIRST_DATA, source.refresh(&host, &lease))
                    .await
                    .unwrap_or_else(|_| {
                        Err("Current host state did not arrive within 60 seconds".into())
                    }),
            )
        });
    }

    fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn failed(&mut self, error: LinkFailure) {
        let now = self.elapsed_ms();
        let wall = SystemClock.unix_ms();
        let jitter = 750 + u16::try_from(self.random.hash_one(now) % 501).expect("bounded");
        let reason = error.reason;
        let class = error.class;
        let since = self.last_error.as_ref().map_or(wall, |(since, ..)| *since);
        self.last_error = Some((since, reason.clone(), class));
        if !self.retries {
            // Retrying by itself is off for this host: stay down, say why,
            // and wait for Reconnect.
            self.work = Box::pin(pending());
            self.status.send_replace(LinkStatus::Unreachable {
                since_ms: since,
                reason,
                class,
            });
            return;
        }
        let (status, retry) = match self.ladder.failed(now, error.kind, jitter) {
            Retry::Reconnecting { attempt, at_ms } => (
                LinkStatus::Reconnecting {
                    attempt,
                    retry_at_ms: wall.saturating_add(at_ms - now),
                    reason,
                    class,
                },
                Some(at_ms),
            ),
            Retry::NeedsAttention { at_ms } => (
                LinkStatus::NeedsAttention {
                    reason,
                    retry_at_ms: at_ms.map(|at| wall.saturating_add(at - now)),
                    class,
                },
                at_ms,
            ),
        };
        self.status.send_replace(status);
        self.work = match retry {
            Some(at) => Box::pin(async move {
                sleep(Duration::from_millis(at - now)).await;
                Progress::Retry
            }),
            None => Box::pin(pending()),
        };
    }

    fn unreachable(&mut self, fallback: String) {
        let (since_ms, reason, class) = self.last_error.clone().unwrap_or_else(|| {
            (
                SystemClock.unix_ms(),
                fallback,
                ConnectionErrorClass::NetworkOrDns,
            )
        });
        self.status.send_replace(LinkStatus::Unreachable {
            since_ms,
            reason,
            class,
        });
    }
}

async fn dial(
    connections: &Connections,
    source: &dyn LinkSource,
    host: &HostId,
    prompter: Option<Arc<dyn Prompter>>,
) -> Result<Arc<dyn SshConnection>, LinkFailure> {
    let gate = connections.gate(host);
    let mut mode = gate.mode.subscribe();
    let admitted = *mode.borrow_and_update();
    if !admitted.is_multiple_of(2) {
        return Err(ConnectError::HostDisabled.into());
    }
    let prepare = async {
        let one_login = tokio::select! {
            biased;
            _ = mode.changed() => return Err(ConnectError::HostDisabled.into()),
            guard = gate.dialing.lock() => guard,
        };
        let login = source.login(host).await?;
        Ok::<_, LinkFailure>((one_login, login))
    };
    // A person answering is not on a clock; an automatic dial is.
    let (_one_login, login) = if prompter.is_some() {
        prepare.await?
    } else {
        timeout(PREPARE, prepare).await.map_err(|_| LinkFailure {
            kind: Failure::Passing,
            class: ConnectionErrorClass::Timeout,
            reason: format!(
                "The SSH link was not ready within {} seconds",
                PREPARE.as_secs()
            ),
        })??
    };
    if let Some(lease) = connections.authorized_live(&login, admitted)? {
        return Ok(lease);
    }
    let lease = if let Some(prompter) = prompter {
        connections
            .connect(&login, prompter, Arc::clone(&login.credentials), admitted)
            .await?
    } else {
        // The saved connect timeout for this host, read with the login at
        // this connect, for each phase of each hop, as the connector bounds them.
        let deadline = dial_deadline(&login.target);
        timeout(deadline, connections.connect_background(&login, admitted))
            .await
            .map_err(|_| LinkFailure {
                kind: Failure::Passing,
                class: ConnectionErrorClass::Timeout,
                reason: format!(
                    "The SSH link did not answer within {} seconds",
                    deadline.as_secs()
                ),
            })??
    };
    let checked = source.login(host).await;
    let same = checked.as_ref().is_ok_and(|rechecked| {
        login.identity == rechecked.identity
            && login.target == rechecked.target
            && login.credentials.same_sign_in(&rechecked.credentials)
    });
    if !same {
        if let Some(link) = lease.link() {
            link.disconnect();
        }
        return Err(checked
            .err()
            .unwrap_or_else(|| ConnectError::LoginChanged.into()));
    }
    connections.offer(&login, &lease, admitted)?;
    Ok(lease)
}

/// How long an automatic dial of `target` may take: every connect phase of
/// every hop (resolve, each address, proxy, handshake, sign-in) may use the
/// saved connect timeout (5 to 120 s), up to 30 minutes. O(1).
fn dial_deadline(target: &tauminus_domain::SshTarget) -> Duration {
    target.tuning.dial_budget(target.jumps.len() + 1)
}

async fn monitor(lease: Arc<dyn SshConnection>, probe: Arc<Notify>) {
    let Some(link) = lease.link() else { return };
    let closed = lease.closed();
    tokio::pin!(closed);
    loop {
        let forced = tokio::select! {
            biased;
            () = &mut closed => return,
            () = probe.notified() => true,
            () = sleep(SILENCE.saturating_sub(link.idle_for())) => false,
        };
        if !forced && link.idle_for() < SILENCE {
            continue;
        }
        let ping = link.ping();
        let sent = Instant::now();
        tokio::pin!(ping);
        loop {
            tokio::select! {
                biased;
                () = &mut closed => return,
                answered = &mut ping => {
                    if !answered {
                        return;
                    }
                    break;
                },
                () = sleep(ANSWER.saturating_sub(sent.elapsed().min(link.idle_for()))) => {
                    if sent.elapsed() >= ANSWER && link.idle_for() >= ANSWER {
                        return;
                    }
                },
            }
        }
    }
}

#[cfg(test)]
mod tests;

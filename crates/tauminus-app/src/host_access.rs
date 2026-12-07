// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Saved hosts for the Projects use case: [`HostExec`] and [`HostFolders`]
//! over the SSH connection the other features share, and a router that
//! sends This computer to a local adapter and a saved host to this one.
//!
//! The login is the same as for a shell: the host's group settings and
//! identity. A folder lookup (family, home, list, check) uses a connection
//! that is already open and never logs in, so opening the dialog on a host
//! that is not connected asks nothing of it and says "not connected".
//! [`SshHosts::connect`] is the one way in: the dialog's Reconnect button
//! calls it with the view's prompter, which can ask for a password. A
//! connection it opens is held while it is used and dropped after
//! [`HOLD_IDLE`] without use. A command run without `live_only` still logs
//! in without asking; no project code runs commands that way.
//!
//! Limit: a terminal opens its own connection (see `connections.rs`), and
//! the project adapter only reuses a live one for the same login. A host
//! that asks for an interactive password or a one-time code can therefore
//! still fail here while a terminal to it is open, because the prompt is
//! declined and the terminal's connection is not shared.
//!
//! Channel opens are the one thing a deadline cannot cancel. Cutting the
//! SSH library's open half way can leave a channel the server confirms late
//! without a handle, holding one of the connection's session slots for as
//! long as the connection lives (and Files or Forwards may hold it for
//! days). So an open runs in a task that owns it to the end, and the slot is
//! an owned permit held until the channel is closed. Opening and running
//! are separate steps ([`ControlChannel`]): a channel that arrives after
//! the caller left is closed without any command sent. A dead peer can hold
//! at most [`OPENS_PER_HOST`] such tasks, and the next open fails at once
//! with `Unreachable`. The other choice, a connection of its own that the
//! deadline closes, was not taken: it would cost a login (and a prompt) per
//! project call.
//!
//! Every call is bounded as a whole. One deadline covers the login, the
//! discovery of the host's OS, the channel open and the command, so a stalled
//! step cannot hold the caller: a folder check, a listing and a family
//! lookup give up after 15 s with [`FolderProblem::TimedOut`], a command
//! after its own `timeout` with `TimedOut`.

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use tokio::time::Instant;

use tauminus_domain::{
    HostId, HostPath, HostRef, OsFamily, UserName, family_of_login_dir, from_sftp_path,
    to_sftp_path,
};

use crate::connections::{Connections, LiveKey, Login};
use crate::host_links::{HerdrScan, JournalCursor};
use crate::hosts::HostBook;
use crate::ports::{
    BoundHostExec, BoxFuture, ConnectError, ControlChannel, DirIdentity, EntryKind,
    ExecChannelStream, ExecCloseState, ExecError, ExecEvent, ExecOutput, ExecRequest,
    FolderProblem, FolderScan, HostExec, HostFolders, MAX_GIT_INDEX_SNAPSHOT_BYTES,
    MAX_PINNED_FILE_BYTES, OutputLimit, PathPin, PinnedFile, Prompter, RemoteEntry, SftpError,
    SftpPort, SshConnection, SubFolder, exec_cancelled,
};
use crate::vault::Vault;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot, watch};

/// Channel opens that may be outstanding on one host at once. An open that
/// the caller gave up on keeps its slot until the server answers and the
/// channel is closed. A further open fails at once instead of waiting.
const OPENS_PER_HOST: usize = 4;
/// The open slots of one connection, with the connection they belong to.
struct Opens {
    connection: Weak<dyn SshConnection>,
    channels: ExecChannels,
}

/// The connection's capacity and the host policy that admits an open on it.
#[derive(Clone)]
struct OpenSlots {
    permits: Arc<Semaphore>,
    mode: watch::Receiver<u64>,
}

#[derive(Clone)]
struct ExecChannels {
    opens: OpenSlots,
    active: Arc<Semaphore>,
    passive: Arc<Semaphore>,
}

impl ExecChannels {
    fn new(mode: watch::Receiver<u64>) -> Self {
        Self {
            opens: OpenSlots {
                permits: Arc::new(Semaphore::new(OPENS_PER_HOST)),
                mode,
            },
            active: Arc::new(Semaphore::new(3)),
            passive: Arc::new(Semaphore::new(2)),
        }
    }

    fn admit(&self, class: OpenClass) -> Result<Arc<ExecPermits>, ExecError> {
        let busy =
            |_| ExecError::Unreachable("too many active exec channels on this connection".into());
        let passive = if matches!(class, OpenClass::Passive) {
            Some(
                Arc::clone(&self.passive)
                    .try_acquire_owned()
                    .map_err(busy)?,
            )
        } else {
            None
        };
        let active = Arc::clone(&self.active).try_acquire_owned().map_err(busy)?;
        Ok(Arc::new(ExecPermits {
            passive,
            _active: active,
        }))
    }
}

struct ExecPermits {
    passive: Option<OwnedSemaphorePermit>,
    _active: OwnedSemaphorePermit,
}

/// Whether two handles are the same connection (data address, not vtable).
fn same_connection(a: &Arc<dyn SshConnection>, b: &Arc<dyn SshConnection>) -> bool {
    std::ptr::eq(Arc::as_ptr(a).cast::<()>(), Arc::as_ptr(b).cast::<()>())
}

/// How long a folder check may take in all.
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);
/// Symbolic links one listing follows (one `stat` each), and how many of
/// those stats run at once on the SFTP session. Links past it are left out
/// and the listing is reported incomplete.
const MAX_LINKS: usize = 256;
const LINK_STATS: usize = 16;
/// What the folder check script prints: the folder can be entered and read.
const CHECK_OK: &str = "tauminus-folder-check:ok";
/// What it prints when `cd` into the folder fails.
const CHECK_NO_SEARCH: &str = "tauminus-folder-check:no-search";
/// What it prints when the folder can be entered but not read.
const CHECK_NO_READ: &str = "tauminus-folder-check:no-read";
/// How long a connection this adapter opened stays open without use.
pub(crate) const HOLD_IDLE: Duration = Duration::from_secs(300);

/// A connection this adapter keeps open, and when it was last used.
struct Held {
    connection: Arc<dyn SshConnection>,
    used: Instant,
}

/// The account a connection logs in as, read once with `id`: what decides
/// whether it may open a folder from its mode bits.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Account {
    uid: u32,
    groups: Vec<u32>,
}

/// Resolves a saved host to a login. The desktop's implementation reads the
/// host book and the vault; tests give a fixed one.
pub trait LoginSource: Send + Sync + 'static {
    fn login<'a>(&'a self, host: &'a HostId) -> BoxFuture<'a, Result<Login, String>>;

    /// Finds the host's live connection without reading login credentials
    /// or resetting vault idle time.
    fn live_key<'a>(&'a self, host: &'a HostId) -> BoxFuture<'a, Result<LiveKey, String>>;
}

/// The logins of the host book, with the vault's identities.
pub struct BookLogins {
    pub book: Arc<HostBook>,
    pub vault: Arc<Vault>,
    /// The name `ssh` would log in as when a host gives none; `None` when
    /// unknown.
    pub local_user: Option<UserName>,
    /// Asked before an identity's credentials are read.
    pub gate: Option<Arc<dyn crate::connections::LoginGate>>,
}

impl std::fmt::Debug for BookLogins {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BookLogins").finish_non_exhaustive()
    }
}

impl LoginSource for BookLogins {
    fn login<'a>(&'a self, host: &'a HostId) -> BoxFuture<'a, Result<Login, String>> {
        Box::pin(async move {
            let user = self
                .local_user
                .as_ref()
                .ok_or_else(|| "the local user name is unknown".to_owned())?;
            Login::resolve_gated(&self.book, &self.vault, host, user, self.gate.as_deref())
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn live_key<'a>(&'a self, host: &'a HostId) -> BoxFuture<'a, Result<LiveKey, String>> {
        Box::pin(async move {
            let user = self
                .local_user
                .as_ref()
                .ok_or_else(|| "the local user name is unknown".to_owned())?;
            LiveKey::resolve(&self.book, host, user)
                .await
                .map_err(|e| e.to_string())
        })
    }
}

struct SnapshotEnv {
    home: String,
    uid: u32,
    runtime_dir: Option<String>,
    config_home: String,
    state_home: String,
}

/// Why a lease could not be taken. `binding` is that of the login the attempt resolved,
/// or `None` when the login itself could not be resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseFailure {
    pub binding: Option<String>,
    /// A code with a fixed message: nothing the host or the connection said is kept.
    pub reason: crate::preflight::Reason,
}

/// One explicitly requested preflight, pinned to its authorized SSH lease.
pub struct PreflightLease {
    host: HostRef,
    connection: Arc<dyn SshConnection>,
    channels: ExecChannels,
    pub family: OsFamily,
    pub binding: String,
    /// `user@host:port` of the login the link was made for. No secret is in it.
    pub endpoint: String,
}
impl std::fmt::Debug for PreflightLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreflightLease")
            .field("host", &self.host)
            .finish_non_exhaustive()
    }
}
impl PreflightLease {
    /// The saved layout in the connected Core. A remote desktop may have written it.
    pub async fn herdr_space_ids(&self) -> Option<Vec<String>> {
        if self.family != OsFamily::Posix || !self.connection.is_open() {
            return None;
        }
        tokio::time::timeout(PROBE_TIMEOUT, async {
            let (sftp, env) = snapshot_env(&self.channels, &self.connection).await?;
            herdr_scan::space_ids(&self.connection, &self.channels.opens, sftp.as_ref(), &env).await
        })
        .await
        .ok()?
        .ok()
    }

    async fn run_lease(
        &self,
        host: &HostRef,
        request: ExecRequest,
        sink: Option<crate::ports::ExecSink<'_>>,
        stop: Option<crate::ports::StopSignal>,
        dispatch: Option<crate::ports::Dispatch>,
    ) -> Result<Sent, ExecError> {
        if host != &self.host {
            return Err(ExecError::Unreachable(
                "preflight lease belongs to another host".into(),
            ));
        }
        if self.family == OsFamily::Windows {
            return Err(ExecError::Spawn(
                "Windows SSH login shell is unsupported".into(),
            ));
        }
        // The fixed scripts hold newlines; the channel carries them as one plain word.
        let mut request = request;
        request.argv = crate::preflight::wire_argv(&request.argv);
        let Some(sink) = sink else {
            return self
                .bound()
                .run(request)
                .await
                .map(|out| Sent::Ran(out, None));
        };
        let command = remote_command(&request)?;
        tokio::time::timeout(
            request.timeout,
            run_command_stoppable(
                &self.channels,
                &self.connection,
                &command,
                sink,
                stop,
                dispatch,
            ),
        )
        .await
        .unwrap_or(Err(ExecError::TimedOut))
    }
}

impl HostExec for PreflightLease {
    fn run<'a>(
        &'a self,
        host: &'a HostRef,
        request: ExecRequest,
    ) -> BoxFuture<'a, Result<ExecOutput, ExecError>> {
        Box::pin(async move {
            self.run_lease(host, request, None, None, None)
                .await
                .and_then(Sent::finished)
        })
    }

    fn run_streaming<'a>(
        &'a self,
        host: &'a HostRef,
        request: ExecRequest,
        sink: crate::ports::ExecSink<'a>,
    ) -> BoxFuture<'a, Result<ExecOutput, ExecError>> {
        Box::pin(async move {
            self.run_lease(host, request, Some(sink), None, None)
                .await
                .and_then(Sent::finished)
        })
    }

    /// The channel is asked to end on a stop request. The stop is confirmed only when the
    /// channel then reports the exit of the command; a channel that merely closes is not proof.
    fn run_stoppable<'a>(
        &'a self,
        host: &'a HostRef,
        request: ExecRequest,
        sink: crate::ports::ExecSink<'a>,
        stop: crate::ports::StopSignal,
        _escalate: bool,
        dispatch: crate::ports::Dispatch,
    ) -> BoxFuture<'a, Result<crate::ports::Run, ExecError>> {
        Box::pin(async move {
            let sent = self
                .run_lease(host, request, Some(sink), Some(stop), Some(dispatch))
                .await?;
            Ok(match sent {
                Sent::Ran(_, Some(confirmed)) => crate::ports::Run::Stopped { confirmed },
                Sent::Ran(output, None) => crate::ports::Run::Finished(output),
                Sent::Declined => crate::ports::Run::NotSent,
            })
        })
    }

    fn bind<'a>(
        &'a self,
        host: &'a HostRef,
        _live_only: bool,
    ) -> BoxFuture<'a, Result<Arc<dyn BoundHostExec>, ExecError>> {
        Box::pin(async move {
            if host != &self.host || !self.connection.is_open() {
                return Err(ExecError::Unreachable(
                    "preflight lease is unavailable".into(),
                ));
            }
            if self.family == OsFamily::Windows {
                return Err(ExecError::Spawn(
                    "Windows SSH login shell is unsupported".into(),
                ));
            }
            let bound: Arc<dyn BoundHostExec> = Arc::new(self.bound());
            Ok(bound)
        })
    }

    fn is_live<'a>(&'a self, host: &'a HostRef) -> BoxFuture<'a, Result<bool, ExecError>> {
        Box::pin(async move { Ok(host == &self.host && self.connection.is_open()) })
    }
}

impl crate::inventory::HerdrSource for PreflightLease {
    /// The socket snapshot of the login's default Herdr core, on the lease's
    /// own connection: it never logs in and never starts a core.
    fn read(&self) -> BoxFuture<'_, Result<HerdrScan, ExecError>> {
        Box::pin(async move {
            let HostRef::Saved(id) = &self.host else {
                return Err(ExecError::Unreachable(
                    "Herdr is read on saved hosts only".into(),
                ));
            };
            if self.family == OsFamily::Windows || !self.connection.is_open() {
                return Err(ExecError::Unreachable(
                    "preflight lease is unavailable".into(),
                ));
            }
            let read = async {
                let (sftp, env) = snapshot_env(&self.channels, &self.connection).await?;
                herdr_scan::scan_herdr(
                    id,
                    &self.connection,
                    &self.channels.opens,
                    sftp.as_ref(),
                    &env,
                )
                .await
            };
            tokio::time::timeout(PROBE_TIMEOUT, read)
                .await
                .unwrap_or(Err(ExecError::TimedOut))
        })
    }
}

impl PreflightLease {
    fn bound(&self) -> SshBoundExec {
        SshBoundExec {
            pending: Mutex::default(),
            connection: Arc::clone(&self.connection),
            channels: self.channels.clone(),
        }
    }
}

impl crate::preflight::HostBindings for SshHosts {
    fn current<'a>(&'a self, host: &'a HostRef) -> BoxFuture<'a, Result<Option<String>, String>> {
        Box::pin(async move {
            match host {
                HostRef::Local => Ok(None),
                HostRef::Saved(id) => self
                    .logins
                    .login(id)
                    .await
                    .map(|login| Some(crate::preflight::login_binding(&login))),
            }
        })
    }
}

impl SnapshotEnv {
    fn parse(bytes: &[u8]) -> Result<Self, ExecError> {
        let unavailable =
            || ExecError::Spawn("Could not determine the saved host's state paths".into());
        let text = std::str::from_utf8(bytes).map_err(|_| unavailable())?;
        let [home, runtime, config, state, uid] = text
            .split('\0')
            .collect::<Vec<_>>()
            .try_into()
            .map_err(|_| unavailable())?;
        let path = |value: &str| {
            if value.is_empty() {
                Ok(None)
            } else if value.starts_with('/')
                && value.len() <= 4096
                && !value.chars().any(char::is_control)
            {
                Ok(Some(value.to_owned()))
            } else {
                Err(unavailable())
            }
        };
        let home = path(home)?.ok_or_else(unavailable)?;
        let uid = uid
            .strip_suffix('\n')
            .and_then(|text| text.parse().ok())
            .ok_or_else(unavailable)?;
        Ok(Self {
            runtime_dir: path(runtime)?,
            config_home: path(config)?
                .unwrap_or_else(|| format!("{}/.config", home.trim_end_matches('/'))),
            state_home: path(state)?
                .unwrap_or_else(|| format!("{}/.local/state", home.trim_end_matches('/'))),
            home,
            uid,
        })
    }
}

/// Why [`SshHosts::connect`] did not log in.
#[derive(Debug, thiserror::Error)]
pub enum HostLoginError {
    /// The saved host cannot be turned into a login: gone, or under review.
    #[error("{0}")]
    Login(String),
    #[error(transparent)]
    Connect(#[from] ConnectError),
}

/// Runs argvs and looks at folders on saved hosts. Answers
/// [`ExecError::Unreachable`] and [`FolderProblem::Unreachable`] for This
/// computer: the router never sends it there.
pub struct SshHosts {
    logins: Arc<dyn LoginSource>,
    connections: Arc<Connections>,
    families: Mutex<HashMap<HostId, Learnt<OsFamily>>>,
    opens: Mutex<HashMap<HostId, Vec<Opens>>>,
    held: Arc<Mutex<HashMap<HostId, Held>>>,
    /// `None` inside: the host runs no commands, so it is not known.
    accounts: Mutex<HashMap<HostId, Learnt<Option<Account>>>>,
    /// What admits an agent start. Without one no agent starts: the
    /// production guard is decided by it, at the start.
    agent_admission: std::sync::OnceLock<Arc<dyn crate::ports::AgentAdmission>>,
    /// The guard helper already on each host, verified, and its journal streams.
    helpers: helper::Helpers,
}

/// What one connection told about its host. It holds for that connection
/// only: a later login, after the old one closed or the host was repointed,
/// may be another account or another machine. The weak pointer keeps the
/// old connection's address from being reused while the entry exists.
struct Learnt<T> {
    connection: Weak<dyn SshConnection>,
    value: T,
}

/// What `connection` told about host `id`, if it was asked. O(1).
fn learnt<T: Clone>(
    map: &Mutex<HashMap<HostId, Learnt<T>>>,
    id: &HostId,
    connection: &Arc<dyn SshConnection>,
) -> Option<T> {
    let map = map.lock().unwrap_or_else(PoisonError::into_inner);
    let known = map.get(id)?;
    let from = known.connection.upgrade()?;
    same_connection(&from, connection).then(|| known.value.clone())
}

/// Remembers what `connection` told about host `id`, replacing what an
/// earlier connection told. O(1).
fn learn<T>(
    map: &Mutex<HashMap<HostId, Learnt<T>>>,
    id: &HostId,
    connection: &Arc<dyn SshConnection>,
    value: T,
) {
    map.lock().unwrap_or_else(PoisonError::into_inner).insert(
        id.clone(),
        Learnt {
            connection: Arc::downgrade(connection),
            value,
        },
    );
}

impl std::fmt::Debug for SshHosts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SshHosts").finish_non_exhaustive()
    }
}

impl SshHosts {
    pub fn new(logins: Arc<dyn LoginSource>, connections: Arc<Connections>) -> Self {
        Self {
            logins,
            connections,
            families: Mutex::default(),
            opens: Mutex::default(),
            held: Arc::default(),
            accounts: Mutex::default(),
            agent_admission: std::sync::OnceLock::new(),
            helpers: helper::Helpers::default(),
        }
    }

    /// Sets what admits an agent start, once. Until it is set, none starts.
    pub fn set_agent_admission(&self, admission: Arc<dyn crate::ports::AgentAdmission>) {
        let _ = self.agent_admission.set(admission);
    }

    /// Logs in to a saved host, asking `prompter` whatever the login needs,
    /// and holds the connection for the calls that follow. A connection
    /// already open is reused without asking.
    ///
    /// # Errors
    /// The host has no login, or the login failed or was declined.
    pub async fn connect(
        &self,
        host: &HostRef,
        prompter: Arc<dyn Prompter>,
    ) -> Result<(), HostLoginError> {
        let HostRef::Saved(id) = host else {
            return Ok(());
        };
        let login = self.logins.login(id).await.map_err(HostLoginError::Login)?;
        let connection = self.connections.acquire(&login, prompter).await?;
        self.hold(id, connection);
        Ok(())
    }

    /// The connection a folder lookup uses: one that is already open. It
    /// never logs in, so opening the project dialog on a host that is not
    /// connected asks nothing of it; `project_connect` (Reconnect) is where
    /// a login happens. A use keeps the connection for another
    /// [`HOLD_IDLE`].
    async fn open_connection(
        &self,
        host: &HostRef,
    ) -> Result<(HostId, Arc<dyn SshConnection>), String> {
        let (id, connection) = self.connection_with(host, true).await?;
        self.hold(&id, Arc::clone(&connection));
        Ok((id, connection))
    }

    /// Reads the default Herdr inventory and journal cursor on the same lease.
    pub async fn scan_snapshot_sources(
        &self,
        host: &HostId,
        connection: &Arc<dyn SshConnection>,
    ) -> Result<(HerdrScan, Option<JournalCursor>), ExecError> {
        let read = async {
            let channels = self.exec_channels(host, connection);
            let (sftp, env) = snapshot_env(&channels, connection).await?;
            let herdr =
                herdr_scan::scan_herdr(host, connection, &channels.opens, sftp.as_ref(), &env)
                    .await
                    .map_err(|e| {
                        ExecError::Spawn(format!("Could not read Herdr session state: {e}"))
                    })?;
            let journal = journal_scan::scan_journal(sftp.as_ref(), &env)
                .await
                .map_err(|e| {
                    ExecError::Spawn(format!("Could not read the agent journal cursor: {e}"))
                })?;
            Ok((herdr, journal))
        };
        tokio::time::timeout(PROBE_TIMEOUT, read)
            .await
            .unwrap_or(Err(ExecError::TimedOut))
    }

    /// A no-prompt lease held for an explicit foreground check. Background reads
    /// must keep using `live_only`. The link owner in #124 can supply this lease later.
    ///
    /// The saved host's login is resolved once, inside the one deadline. The binding of
    /// that login is the only attempt identity: it comes back with the lease and with
    /// every failure after the lookup, so no later lookup can name another endpoint.
    pub async fn preflight_lease(&self, host: &HostRef) -> Result<PreflightLease, LeaseFailure> {
        self.lease(host, false).await
    }

    /// The lease of an install: only a connection that is already open and authorized.
    /// It never logs in and never prompts, so an install cannot start a connection by itself.
    pub async fn install_lease(&self, host: &HostRef) -> Result<PreflightLease, LeaseFailure> {
        self.lease(host, true).await
    }

    async fn lease(&self, host: &HostRef, live_only: bool) -> Result<PreflightLease, LeaseFailure> {
        let seen = Mutex::new(None);
        let outcome = tokio::time::timeout(
            PROBE_TIMEOUT,
            self.acquire_preflight(host, &seen, live_only),
        )
        .await;
        let binding = seen.lock().unwrap_or_else(PoisonError::into_inner).take();
        match outcome {
            Ok(Ok(lease)) => Ok(lease),
            Ok(Err(reason)) => Err(LeaseFailure { binding, reason }),
            Err(_) => Err(LeaseFailure {
                binding,
                reason: crate::preflight::Reason::LeaseTimeout,
            }),
        }
    }

    async fn acquire_preflight(
        &self,
        host: &HostRef,
        seen: &Mutex<Option<String>>,
        live_only: bool,
    ) -> Result<PreflightLease, crate::preflight::Reason> {
        let HostRef::Saved(id) = host else {
            return Err(crate::preflight::Reason::NotConnected);
        };
        let login = self
            .logins
            .login(id)
            .await
            .map_err(|_| crate::preflight::Reason::Unreachable)?;
        let binding = crate::preflight::login_binding(&login);
        let destination = &login.target.destination;
        let endpoint = format!(
            "{}@{}:{}",
            destination.user, destination.host, destination.port
        );
        *seen.lock().unwrap_or_else(PoisonError::into_inner) = Some(binding.clone());
        let connection = if live_only {
            self.connection_with(host, true)
                .await
                .map(|(_, connection)| connection)
                .map_err(|_| crate::preflight::Reason::NotConnected)?
        } else {
            self.connections
                .acquire_background(&login)
                .await
                .map_err(|_| crate::preflight::Reason::ConnectFailed)?
        };
        // The lease owns the exact connection and channel budget; no host-id
        // lookup occurs after this point, even if the saved endpoint changes.
        let family = self
            .family_of(id, &connection, OpenClass::Regular)
            .await
            .map_err(|_| crate::preflight::Reason::ConnectFailed)?;
        let channels = self.exec_channels(id, &connection);
        Ok(PreflightLease {
            host: host.clone(),
            connection,
            channels,
            family,
            binding,
            endpoint,
        })
    }

    /// With `live_only`, a connection already open or an error: no login.
    async fn connection_with(
        &self,
        host: &HostRef,
        live_only: bool,
    ) -> Result<(HostId, Arc<dyn SshConnection>), String> {
        let HostRef::Saved(id) = host else {
            return Err("This computer is not a saved host".to_owned());
        };
        let connection = if live_only {
            let admitted = *self.connections.gate(id).mode.borrow();
            let key = self.logins.live_key(id).await?;
            self.connections
                .authorized_live_by(&key, admitted)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "not connected".to_owned())?
        } else {
            let login = self.logins.login(id).await?;
            self.connections
                .acquire_background(&login)
                .await
                .map_err(|e| e.to_string())?
        };
        Ok((id.clone(), connection))
    }

    /// Keeps `connection` open for [`HOLD_IDLE`] after its last use. One
    /// task per held host drops it once that passes. O(1).
    fn hold(&self, id: &HostId, connection: Arc<dyn SshConnection>) {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        if let Some(known) = held.get_mut(id) {
            if !same_connection(&known.connection, &connection) {
                known.connection = connection;
            }
            known.used = now;
            return;
        }
        held.insert(
            id.clone(),
            Held {
                connection,
                used: now,
            },
        );
        drop(held);
        let held = Arc::downgrade(&self.held);
        let id = id.clone();
        tokio::spawn(async move {
            let mut until = now + HOLD_IDLE;
            loop {
                tokio::time::sleep_until(until).await;
                let Some(held) = held.upgrade() else { return };
                let mut held = held.lock().unwrap_or_else(PoisonError::into_inner);
                match held.get(&id) {
                    Some(known) if known.used + HOLD_IDLE > Instant::now() => {
                        until = known.used + HOLD_IDLE;
                    }
                    Some(_) => {
                        held.remove(&id);
                        return;
                    }
                    None => return,
                }
            }
        });
    }

    /// The account the connection logs in as, asked once per connection.
    /// `None` when the host runs no commands.
    async fn account(&self, id: &HostId, connection: &Arc<dyn SshConnection>) -> Option<Account> {
        if let Some(known) = learnt(&self.accounts, id, connection) {
            return known;
        }
        let account = run_command(
            &self.exec_channels(id, connection),
            OpenClass::Regular,
            connection,
            "sh -c 'id -u && id -G'",
            4096,
            Duration::from_secs(10),
        )
        .await
        .ok()
        .filter(|out| out.code == Some(0))
        .and_then(|out| parse_account(&String::from_utf8_lossy(&out.stdout)));
        learn(&self.accounts, id, connection, account.clone());
        account
    }

    /// The open slots of the connection a host is reached through: at most
    /// [`OPENS_PER_HOST`] opens outstanding on it, whoever still waits. They
    /// belong to the connection, not to the host id: when the pool hands out
    /// another connection for the host (it was repointed, or the old one
    /// closed), that one gets a fresh set, and the old connection keeps its
    /// own until it is gone. The list per host is bounded by the connections
    /// alive at once; dead entries are dropped on each lookup.
    fn exec_channels(&self, id: &HostId, connection: &Arc<dyn SshConnection>) -> ExecChannels {
        let mut opens = self.opens.lock().unwrap_or_else(PoisonError::into_inner);
        let sets = opens.entry(id.clone()).or_default();
        // A set lives as long as its connection: dead ones go, live ones stay
        // even when another connection for the host has appeared, so a request
        // still on the old connection finds its own exhausted set again.
        sets.retain(|known| known.connection.strong_count() > 0);
        if let Some(known) = sets.iter().find(|known| {
            known
                .connection
                .upgrade()
                .is_some_and(|c| same_connection(&c, connection))
        }) {
            return known.channels.clone();
        }
        let channels = ExecChannels::new(self.connections.gate(id).mode.subscribe());
        sets.push(Opens {
            connection: Arc::downgrade(connection),
            channels: channels.clone(),
        });
        channels
    }

    /// Windows when the login directory has a drive (OpenSSH for Windows
    /// answers `/C:/Users/me`), else POSIX. Remembered per connection.
    async fn family_of(
        &self,
        id: &HostId,
        connection: &Arc<dyn SshConnection>,
        class: OpenClass,
    ) -> Result<OsFamily, String> {
        if let Some(family) = learnt(&self.families, id, connection) {
            return Ok(family);
        }
        let sftp = open_sftp(&self.exec_channels(id, connection).opens, class, connection).await?;
        let home = sftp.canonicalize(".").await.map_err(|e| e.to_string())?;
        let family = family_of_login_dir(&home);
        learn(&self.families, id, connection, family);
        Ok(family)
    }

    async fn check(&self, host: &HostRef, path: &HostPath) -> Result<(), FolderProblem> {
        let unreachable = FolderProblem::Unreachable;
        let (id, connection) = self.open_connection(host).await.map_err(unreachable)?;
        let channels = self.exec_channels(&id, &connection);
        let sftp = open_sftp(&channels.opens, OpenClass::Regular, &connection)
            .await
            .map_err(unreachable)?;
        let remote = to_sftp_path(path);
        let entry = sftp.stat(&remote).await.map_err(|e| sftp_problem(&e))?;
        if entry.kind != EntryKind::Dir {
            return Err(FolderProblem::NotADirectory);
        }
        if path.family() == OsFamily::Posix && shell_safe(path.as_str()) {
            // A shell proves both permissions in one round trip: search to
            // enter, read to list. O(1) whatever the folder holds. SFTP is
            // asked too below: the browser lists through it, and a server
            // can allow the shell and refuse SFTP the folder.
            //
            // A denial is taken from what the script prints, never from an
            // exit status: an account restricted to internal-sftp can have
            // its shell request rejected with a status while SFTP lists the
            // folder. The script always exits 0 and prints one marker line
            // ([`CHECK_OK`], [`CHECK_NO_SEARCH`] or [`CHECK_NO_READ`]). A
            // login banner or an rc file can print lines of its own, before
            // the script or after it, so the marker is read as a line by
            // itself, the last one wins, and any other output is ignored.
            // No marker leaves SFTP to decide.
            let command = format!(
                "sh -c 'if cd -- \"$1\" 2>/dev/null; then if test -r .; then echo {CHECK_OK}; \
                 else echo {CHECK_NO_READ}; fi; else echo {CHECK_NO_SEARCH}; fi' sh {}",
                sh_quote(path.as_str())
            );
            let result = run_command(
                &channels,
                OpenClass::Regular,
                &connection,
                &command,
                4096,
                Duration::from_secs(10),
            )
            .await;
            if result == Err(ExecError::TimedOut) {
                return Err(FolderProblem::TimedOut);
            }
            if let Ok(out) = result
                && out.code == Some(0)
            {
                match check_marker(&String::from_utf8_lossy(&out.stdout)) {
                    Some(CHECK_NO_SEARCH) => {
                        return Err(FolderProblem::Unreadable(
                            "the folder cannot be entered (no search permission)".to_owned(),
                        ));
                    }
                    Some(CHECK_NO_READ) => {
                        return Err(FolderProblem::Unreadable(
                            "the folder cannot be read (no read permission)".to_owned(),
                        ));
                    }
                    _ => {}
                }
            }
        }
        // Opening the folder for a listing needs read permission. Nothing is
        // read from it, so a huge folder costs the same as an empty one.
        sftp.open_dir(&remote).await.map_err(|e| sftp_problem(&e))
    }
}

impl SshHosts {
    async fn session(&self, host: &HostRef) -> Result<Arc<dyn SftpPort>, FolderProblem> {
        let unreachable = FolderProblem::Unreachable;
        let (id, connection) = self.open_connection(host).await.map_err(unreachable)?;
        open_sftp(
            &self.exec_channels(&id, &connection).opens,
            OpenClass::Regular,
            &connection,
        )
        .await
        .map_err(unreachable)
    }

    async fn home_of(&self, host: &HostRef) -> Result<HostPath, FolderProblem> {
        let family = self.family(host).await?;
        let sftp = self.session(host).await?;
        let home = sftp.canonicalize(".").await.map_err(|e| sftp_problem(&e))?;
        from_sftp_path(family, &home).map_err(|error| FolderProblem::Unreadable(error.to_string()))
    }

    async fn list_of(&self, host: &HostRef, path: &HostPath) -> Result<FolderScan, FolderProblem> {
        let unreachable = FolderProblem::Unreachable;
        let (id, connection) = self.open_connection(host).await.map_err(unreachable)?;
        let slots = self.exec_channels(&id, &connection).opens;
        let sftp = open_sftp(&slots, OpenClass::Regular, &connection)
            .await
            .map_err(unreachable)?;
        let remote = to_sftp_path(path);
        let entry = sftp.stat(&remote).await.map_err(|e| sftp_problem(&e))?;
        if entry.kind != EntryKind::Dir {
            return Err(FolderProblem::NotADirectory);
        }
        // Past the cap the entries read so far still show, marked incomplete.
        let (entries, complete) = sftp
            .list_partial(&remote)
            .await
            .map_err(|e| sftp_problem(&e))?;
        let account = if path.family() == OsFamily::Posix {
            self.account(&id, &connection).await
        } else {
            None
        };
        let mut scan = FolderScan {
            folders: Vec::new(),
            complete,
            links_skipped: 0,
        };
        let mut links = Vec::new();
        for entry in entries {
            match entry.kind {
                EntryKind::Dir => scan
                    .folders
                    .push(sub_folder(&entry, false, account.as_ref())),
                EntryKind::Link if links.len() < MAX_LINKS => links.push(entry.name),
                EntryKind::Link => scan.links_skipped += 1,
                EntryKind::File | EntryKind::Other | EntryKind::NoAccess => {}
            }
        }
        scan.folders
            .extend(follow_links(&sftp, &remote, links, account.as_ref()).await);
        Ok(scan)
    }
}

/// Stats each link (`stat` follows it) at most [`LINK_STATS`] at a time and
/// keeps those that lead to a folder. A broken link, or one to a file, is
/// left out. O(links) round trips, [`LINK_STATS`] deep.
async fn follow_links(
    sftp: &Arc<dyn SftpPort>,
    dir: &str,
    names: Vec<String>,
    account: Option<&Account>,
) -> Vec<SubFolder> {
    let mut found = Vec::new();
    let mut running = tokio::task::JoinSet::new();
    let mut names = names.into_iter();
    loop {
        while running.len() < LINK_STATS {
            let Some(name) = names.next() else { break };
            let sftp = Arc::clone(sftp);
            let target = format!("{}/{name}", dir.trim_end_matches('/'));
            running.spawn(async move {
                let target = sftp
                    .stat(&target)
                    .await
                    .ok()
                    .filter(|e| e.kind == EntryKind::Dir);
                (name, target)
            });
        }
        let Some(done) = running.join_next().await else {
            break;
        };
        if let Ok((name, Some(target))) = done {
            found.push(sub_folder(&RemoteEntry { name, ..target }, true, account));
        }
    }
    found
}

/// The SFTP client decodes names lossily: a replacement character means the
/// host's bytes were not text, and the name would open another folder.
fn sub_folder(entry: &RemoteEntry, link: bool, account: Option<&Account>) -> SubFolder {
    SubFolder {
        exact_name: !entry.name.contains('\u{fffd}'),
        name: entry.name.clone(),
        link,
        // The mode bits are a hint, never a denial: see `denied_by_mode`.
        denied: None,
        likely_denied: account.and_then(|a| denied_by_mode(entry, a)),
    }
}

/// Why `account` probably cannot open a folder, from its mode bits and
/// owner: it needs read to list and search to enter. `None` when it may, or
/// when the server sent no mode or owner. Root may open any folder.
///
/// This is a hint and is never reported as a denial. A named-user ACL, or a
/// supplementary group of the account that `id -G` did not give, can grant
/// what the bits do not. Only the live check (the shell marker or the SFTP
/// open) when the folder is picked has the last word.
fn denied_by_mode(entry: &RemoteEntry, account: &Account) -> Option<String> {
    let (Some(mode), Some(owner), Some(group)) = (entry.mode, entry.uid, entry.gid) else {
        return None;
    };
    if account.uid == 0 {
        return None;
    }
    let bits = if owner == account.uid {
        mode >> 6
    } else if account.groups.contains(&group) {
        mode >> 3
    } else {
        mode
    };
    (bits & 0o5 != 0o5).then(|| "your account has no read and search permission here".to_owned())
}

/// `id -u`, then `id -G`, one per line.
fn parse_account(out: &str) -> Option<Account> {
    let mut lines = out.lines();
    let uid = lines.next()?.trim().parse().ok()?;
    let groups = lines
        .next()
        .unwrap_or_default()
        .split_whitespace()
        .filter_map(|g| g.parse().ok())
        .collect();
    Some(Account { uid, groups })
}

fn sftp_problem(error: &SftpError) -> FolderProblem {
    let text = error.to_string();
    let lower = text.to_lowercase();
    match error {
        SftpError::Closed => FolderProblem::Unreachable(text),
        _ if lower.contains("no such") || lower.contains("not found") => FolderProblem::Missing,
        _ => FolderProblem::Unreadable(text),
    }
}

/// One argument as every common login shell reads it: `sh`, dash, bash,
/// zsh, ksh, fish, csh and tcsh read back `text`, and PowerShell reads one
/// word that runs nothing.
///
/// Plain runs go in single quotes. Three kinds of character leave them:
/// - `'`, and U+2018 to U+201B, which PowerShell also takes as single
///   quotes, go in double quotes: `"'"`.
/// - A backslash goes out bare as `\\`: fish reads `\\` and `\'` inside
///   single quotes as escapes, so a name ending in a backslash would close
///   the quote under fish.
/// - `!` goes out as `\!`: tcsh expands history even under `-c`, also in
///   single quotes.
///
/// Every shell above reads `\\`, `\!` and a double-quoted quote as that
/// one character. PowerShell keeps the backslash of `\\` and `\!`, so a
/// word with either reaches the command changed, but still as one word. A
/// control character (a newline breaks a csh word) is refused by the
/// callers. O(text length).
pub(crate) fn sh_quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    let mut open = false;
    for c in text.chars() {
        let bare = match c {
            '\'' | '\u{2018}'..='\u{201B}' => Some(format!("\"{c}\"")),
            '\\' => Some("\\\\".to_owned()),
            '!' => Some("\\!".to_owned()),
            _ => None,
        };
        if let Some(piece) = bare {
            if open {
                out.push('\'');
                open = false;
            }
            out.push_str(&piece);
        } else {
            if !open {
                out.push('\'');
                open = true;
            }
            out.push(c);
        }
    }
    if out.is_empty() {
        out.push_str("''");
    } else if open {
        out.push('\'');
    }
    out
}

/// Whether `text` can go to a login shell as a word: no control character.
fn shell_safe(text: &str) -> bool {
    !text.chars().any(char::is_control)
}

#[derive(Clone, Copy)]
enum OpenClass {
    Regular,
    Passive,
}

/// Why an open did not give a channel.
enum OpenFailure {
    /// All the slots this class can use are occupied.
    Busy,
    Failed(String),
}

impl OpenFailure {
    fn text(self) -> String {
        match self {
            Self::Busy => "too many channel opens are waiting on this host".to_owned(),
            Self::Failed(why) => why,
        }
    }
}

/// Runs `open` in a task of its own, which owns the result. The caller may
/// stop waiting, but the open is never dropped while the connection lives.
/// The slot stays held through cleanup when the channel arrives late.
async fn open_owned<A, T, Discard>(
    slots: &OpenSlots,
    class: OpenClass,
    connection: Arc<dyn SshConnection>,
    open: impl for<'a> FnOnce(
        &'a dyn SshConnection,
        &'a (dyn Fn() -> bool + Sync),
    ) -> BoxFuture<'a, Result<A, ConnectError>>
    + Send
    + 'static,
    deliver: impl FnOnce(A) -> T + Send + 'static,
    discard: impl FnOnce(T) -> Discard + Send + 'static,
) -> Result<T, OpenFailure>
where
    A: Send + 'static,
    T: Send + 'static,
    Discard: Future<Output = ()> + Send + 'static,
{
    let opens = match class {
        OpenClass::Regular => 1,
        OpenClass::Passive => 2,
    };
    let mode = slots.mode.clone();
    let admitted = *mode.borrow();
    if !admitted.is_multiple_of(2) {
        return Err(OpenFailure::Failed(ConnectError::HostDisabled.to_string()));
    }
    let mut permit = Arc::clone(&slots.permits)
        .try_acquire_many_owned(opens)
        .map_err(|_| OpenFailure::Busy)?;
    // Check capacity atomically and leave one slot available for refresh.
    if matches!(class, OpenClass::Passive) {
        drop(permit.split(1));
    }
    let (tx, rx) = oneshot::channel::<Result<T, String>>();
    tokio::spawn(async move {
        let lifecycle = async {
            // Disable publishes the new host epoch before it acknowledges the user.
            // The caller may still own its receiver until it is polled again.
            let waiting = || !tx.is_closed() && *mode.borrow() == admitted;
            let result = if waiting() {
                open(connection.as_ref(), &waiting).await.map(deliver)
            } else {
                Err(ConnectError::Cancelled)
            };
            match result {
                Ok(late) if !waiting() => {
                    discard(late).await;
                    let _ = tx.send(Err(ConnectError::Cancelled.to_string()));
                }
                result => {
                    if let Err(Ok(late)) = tx.send(result.map_err(|e| e.to_string())) {
                        discard(late).await;
                    }
                }
            }
        };
        tokio::select! {
            () = connection.closed() => (),
            () = lifecycle => (),
        }
        drop(permit);
    });
    rx.await
        .map_err(|_| OpenFailure::Failed("the open ended without an answer".to_owned()))?
        .map_err(OpenFailure::Failed)
}

/// An SFTP session on `connection` and the state paths of its login, which
/// the Herdr and journal reads look under. Refused on a Windows login.
async fn snapshot_env(
    channels: &ExecChannels,
    connection: &Arc<dyn SshConnection>,
) -> Result<(Arc<dyn SftpPort>, SnapshotEnv), ExecError> {
    let sftp = open_sftp(&channels.opens, OpenClass::Regular, connection)
        .await
        .map_err(ExecError::Unreachable)?;
    sftp_env(channels, connection, sftp).await
}

/// [`snapshot_env`] on an SFTP session already open.
async fn sftp_env(
    channels: &ExecChannels,
    connection: &Arc<dyn SshConnection>,
    sftp: Arc<dyn SftpPort>,
) -> Result<(Arc<dyn SftpPort>, SnapshotEnv), ExecError> {
    let home = sftp
        .canonicalize(".")
        .await
        .map_err(|e| ExecError::Unreachable(e.to_string()))?;
    if family_of_login_dir(&home) == OsFamily::Windows {
        return Err(ExecError::Spawn(
            "Herdr and journal snapshots are unavailable on Windows hosts".into(),
        ));
    }
    Ok((sftp, login_env(channels, connection).await?))
}

/// The state paths of the login on `connection`, read over exec.
async fn login_env(
    channels: &ExecChannels,
    connection: &Arc<dyn SshConnection>,
) -> Result<SnapshotEnv, ExecError> {
    let request = ExecRequest::new(vec![
        "sh".into(),
        "-c".into(),
        r#"printf '%s\000' "$HOME" "$XDG_RUNTIME_DIR" "$XDG_CONFIG_HOME" "$XDG_STATE_HOME"; id -ru"#.into(),
    ]).limited(16_400, PROBE_TIMEOUT);
    let output = run_exec_command(
        channels,
        OpenClass::Regular,
        connection,
        &remote_command(&request)?,
        &request,
        None,
        None,
    )
    .await?;
    if output.code != Some(0) || output.truncated {
        return Err(ExecError::Spawn(
            "Could not determine the saved host's state paths".into(),
        ));
    }
    SnapshotEnv::parse(&output.stdout)
}

async fn open_sftp(
    slots: &OpenSlots,
    class: OpenClass,
    connection: &Arc<dyn SshConnection>,
) -> Result<Arc<dyn SftpPort>, String> {
    open_owned(
        slots,
        class,
        Arc::clone(connection),
        |conn, waiting| conn.open_sftp_while(waiting),
        std::convert::identity,
        |late| async move { drop(late) },
    )
    .await
    .map_err(OpenFailure::text)
}

async fn run_command(
    channels: &ExecChannels,
    class: OpenClass,
    connection: &Arc<dyn SshConnection>,
    command: &str,
    cap: usize,
    timeout: Duration,
) -> Result<ExecOutput, ExecError> {
    run_exec_command(
        channels,
        class,
        connection,
        command,
        &ExecRequest::new(Vec::new()).limited(cap, timeout),
        None,
        None,
    )
    .await
}

enum Sent {
    /// The command ran. `Some` when a stop ended it, `true` if the channel reported its exit.
    Ran(ExecOutput, Option<bool>),
    /// The dispatch check said no with the channel open: nothing was sent and it was closed.
    Declined,
}

impl Sent {
    /// The output of a call that had no dispatch check to decline it.
    fn finished(self) -> Result<ExecOutput, ExecError> {
        match self {
            Self::Ran(output, _) => Ok(output),
            Self::Declined => Err(ExecError::Spawn("the command was not sent".to_owned())),
        }
    }
}

/// How long a channel that was asked to end may take to report its exit.
const STOP_WAIT: Duration = Duration::from_secs(30);

async fn wait_for_stop(stop: Option<crate::ports::StopSignal>) {
    if let Some(mut signal) = stop
        && signal.wait_for(|asked| *asked).await.is_ok()
    {
        return;
    }
    std::future::pending::<()>().await;
}

/// Writes `command` to the channel, deciding at the moment the connection's send queue accepts it.
///
/// `exec` waits when the queue is full, and a check made before that wait is stale when room
/// comes. The send future is kept and polled only right after the check answered `go` in the
/// same poll: each wake runs the check again (the dispatch future, then the stop request) and
/// polls the send future only if it still says go. The poll that finds room writes the command
/// inside that poll, so nothing is awaited between the last check and the write, and a refusal
/// drops the send future without it ever having been given room. The send future keeps its place
/// in the queue meanwhile, so waiting costs no turn.
async fn send_checked(
    mut exec: BoxFuture<'_, Result<(), ConnectError>>,
    dispatch: Option<&crate::ports::Dispatch>,
    stop: Option<&crate::ports::StopSignal>,
) -> Result<bool, ConnectError> {
    use std::task::Poll;
    let mut check: Option<BoxFuture<'static, bool>> = None;
    let asked = wait_for_stop(stop.cloned());
    tokio::pin!(asked);
    std::future::poll_fn(|cx| {
        if asked.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Ok(false));
        }
        if let Some(dispatch) = dispatch {
            let go = match check.get_or_insert_with(|| dispatch()).as_mut().poll(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(go) => go,
            };
            // The answer is used by this poll alone; the next wake asks again.
            check = None;
            if !go || stop.is_some_and(|signal| *signal.borrow()) {
                return Poll::Ready(Ok(false));
            }
        }
        match exec.as_mut().poll(cx) {
            Poll::Ready(Ok(())) => Poll::Ready(Ok(true)),
            Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
            Poll::Pending => Poll::Pending,
        }
    })
    .await
}

async fn run_command_stoppable(
    channels: &ExecChannels,
    connection: &Arc<dyn SshConnection>,
    command: &str,
    sink: crate::ports::ExecSink<'_>,
    stop: Option<crate::ports::StopSignal>,
    dispatch: Option<crate::ports::Dispatch>,
) -> Result<Sent, ExecError> {
    let permits = channels.admit(OpenClass::Regular)?;
    let mut unsent = open_exec(&channels.opens, permits, connection).await?;
    let channel = unsent.channel.as_ref().expect("confirmed SSH channel");
    let sent = send_checked(
        channel.exec(command.to_owned()),
        dispatch.as_ref(),
        stop.as_ref(),
    )
    .await
    .map_err(|error| ExecError::Spawn(error.to_string()))?;
    if !sent {
        unsent.close().await;
        return Ok(Sent::Declined);
    }
    let mut run = unsent.start(None, false);
    let read = async {
        while let Some(event) = run.stream.events.recv().await {
            match event {
                ExecEvent::Stdout(bytes) | ExecEvent::Stderr(bytes) => sink(&bytes),
                ExecEvent::Exited { code } => {
                    return Ok(code.and_then(|code| i32::try_from(code).ok()));
                }
                ExecEvent::Rejected => {
                    return Err(ExecError::Spawn("remote host refused exec request".into()));
                }
                ExecEvent::Lost => break,
            }
        }
        Err(ExecError::Unreachable(
            "the channel closed without an exit report".into(),
        ))
    };
    let (code, stopped) = {
        tokio::pin!(read);
        tokio::select! {
            biased;
            result = &mut read => (result?, None),
            () = wait_for_stop(stop) => {
                run.stream.terminator.terminate();
                let confirmed = matches!(tokio::time::timeout(STOP_WAIT, &mut read).await, Ok(Ok(_)));
                (None, Some(confirmed))
            }
        }
    };
    run.close(stopped == Some(false), false).await;
    Ok(Sent::Ran(
        ExecOutput {
            code,
            stdout: Vec::new(),
            stderr: Vec::new(),
            truncated: false,
            stopped_at_cap: false,
            post_pin_error: None,
        },
        stopped,
    ))
}

struct ExecStream {
    stream: crate::ports::TerminalStream,
    complete: bool,
}

impl Drop for ExecStream {
    fn drop(&mut self) {
        if !self.complete {
            self.stream.terminator.kill();
        }
    }
}

const EXEC_CLOSE_TIMEOUT: Duration = Duration::from_millis(2200);

struct ExecRun {
    stream: ExecChannelStream,
    permits: Option<Arc<ExecPermits>>,
    connection: Arc<dyn SshConnection>,
}

impl ExecRun {
    async fn close(&mut self, interrupt: bool, atomic_stdin: bool) -> ExecCloseState {
        if interrupt {
            self.stream.terminator.kill();
            self.stream.events.close();
        }
        let mut closed = self.stream.closed.clone();
        tokio::select! {
            biased;
            state = tokio::time::timeout(EXEC_CLOSE_TIMEOUT, closed.wait_for(|state| {
                state.is_peer_closed() || *state == ExecCloseState::Unresolved
            })) => match state {
                Ok(Ok(state)) => *state,
                _ => ExecCloseState::Unresolved,
            },
            () = self.connection.closed() => if atomic_stdin {
                ExecCloseState::Unresolved
            } else {
                ExecCloseState::PeerClosed
            },
        }
    }

    fn defer_release(&mut self) -> watch::Receiver<bool> {
        let mut closed = self.stream.closed.clone();
        let permits = self.permits.take();
        let connection = Arc::clone(&self.connection);
        let (resolved, receiver) = watch::channel(false);
        tokio::spawn(async move {
            let peer = async {
                if closed
                    .wait_for(|state| state.is_peer_closed())
                    .await
                    .is_err()
                {
                    std::future::pending::<()>().await;
                }
            };
            tokio::select! {
                () = peer => (),
                () = connection.closed() => (),
            }
            drop(permits);
            resolved.send_replace(true);
        });
        receiver
    }
}

impl Drop for ExecRun {
    fn drop(&mut self) {
        if self.permits.is_some()
            && self.connection.is_open()
            && !self.stream.closed.borrow().is_peer_closed()
        {
            self.stream.terminator.kill();
            self.stream.events.close();
            self.defer_release();
        }
    }
}

struct UnsentExec {
    channel: Option<Box<dyn ControlChannel>>,
    permits: Option<Arc<ExecPermits>>,
    connection: Arc<dyn SshConnection>,
}

impl UnsentExec {
    fn start(mut self, stdin: Option<Vec<u8>>, atomic_stdin: bool) -> ExecRun {
        ExecRun {
            stream: self
                .channel
                .take()
                .expect("confirmed SSH channel")
                .exec_stream(stdin, atomic_stdin),
            permits: self.permits.take(),
            connection: Arc::clone(&self.connection),
        }
    }

    fn defer_close(&mut self) -> watch::Receiver<bool> {
        let channel = self.channel.take();
        let permits = self.permits.take();
        let connection = Arc::clone(&self.connection);
        let (resolved, receiver) = watch::channel(false);
        tokio::spawn(async move {
            if let Some(channel) = channel {
                tokio::select! {
                    () = channel.close() => (),
                    () = connection.closed() => (),
                }
            }
            connection.closed().await;
            drop(permits);
            resolved.send_replace(true);
        });
        receiver
    }

    fn close(&mut self) -> impl Future<Output = ()> + use<> {
        let channel = self.channel.take();
        let permits = self.permits.take();
        let connection = Arc::clone(&self.connection);
        async move {
            if let Some(channel) = channel {
                tokio::select! {
                    () = channel.close() => (),
                    () = connection.closed() => (),
                }
            }
            drop(permits);
        }
    }
}

impl Drop for UnsentExec {
    fn drop(&mut self) {
        if self.channel.is_some() {
            tokio::spawn(self.close());
        }
    }
}

/// Holds active permits through late opens, execution, and channel cleanup.
async fn run_exec_command(
    channels: &ExecChannels,
    class: OpenClass,
    connection: &Arc<dyn SshConnection>,
    command: &str,
    request: &ExecRequest,
    cancel: Option<watch::Receiver<bool>>,
    pending: Option<&Mutex<Option<watch::Receiver<bool>>>>,
) -> Result<ExecOutput, ExecError> {
    let permits = channels.admit(class)?;
    run_admitted_exec(
        &channels.opens,
        permits,
        connection,
        command,
        request,
        cancel,
        ExecReceipt {
            pending,
            sent: None,
            admission: None,
        },
    )
    .await
}

#[derive(Default)]
struct ExecReceipt<'a> {
    pending: Option<&'a Mutex<Option<watch::Receiver<bool>>>>,
    sent: Option<&'a AtomicBool>,
    /// The decision the command was admitted under: the command is queued
    /// only if it still holds, in the one step the fence makes of the two.
    admission: Option<&'a crate::ports::AdmissionFence>,
}

#[expect(clippy::too_many_arguments, reason = "one exec and what it reports")]
async fn run_command_noting(
    channels: &ExecChannels,
    class: OpenClass,
    connection: &Arc<dyn SshConnection>,
    command: &str,
    cap: usize,
    timeout: Duration,
    sent: &AtomicBool,
    admission: Option<&crate::ports::AdmissionFence>,
) -> Result<ExecOutput, ExecError> {
    let permits = channels.admit(class)?;
    run_admitted_exec(
        &channels.opens,
        permits,
        connection,
        command,
        &ExecRequest::new(Vec::new()).limited(cap, timeout),
        None,
        ExecReceipt {
            sent: Some(sent),
            pending: None,
            admission,
        },
    )
    .await
}

async fn open_exec(
    opens: &OpenSlots,
    permits: Arc<ExecPermits>,
    connection: &Arc<dyn SshConnection>,
) -> Result<UnsentExec, ExecError> {
    if !connection.is_open() {
        return Err(ExecError::Unreachable("the connection was lost".into()));
    }
    let class = if permits.passive.is_some() {
        OpenClass::Passive
    } else {
        OpenClass::Regular
    };
    let stream_connection = Arc::clone(connection);
    open_owned(
        opens,
        class,
        Arc::clone(connection),
        |conn, waiting| conn.open_session_while(waiting),
        move |channel| UnsentExec {
            channel: Some(channel),
            permits: Some(permits),
            connection: stream_connection,
        },
        |mut late| async move { late.close().await },
    )
    .await
    .map_err(|e| {
        if !connection.is_open() {
            return ExecError::Unreachable("the connection was lost".into());
        }
        match e {
            OpenFailure::Busy => ExecError::Unreachable(e.text()),
            OpenFailure::Failed(why) => ExecError::Spawn(why),
        }
    })
}

/// Whether `future` is ready on one poll that cannot wait.
fn ready_now(future: std::pin::Pin<&mut (impl Future<Output = ()> + ?Sized)>) -> bool {
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    future.poll(&mut context).is_ready()
}

async fn run_admitted_exec(
    opens: &OpenSlots,
    permits: Arc<ExecPermits>,
    connection: &Arc<dyn SshConnection>,
    command: &str,
    request: &ExecRequest,
    cancel: Option<watch::Receiver<bool>>,
    receipt: ExecReceipt<'_>,
) -> Result<ExecOutput, ExecError> {
    let deadline = Instant::now() + request.timeout;
    let open = open_exec(opens, permits, connection);
    let mut cancelled = Box::pin(exec_cancelled(cancel));
    let mut unsent = tokio::select! {
        biased;
        () = &mut cancelled => return Err(ExecError::Cancelled),
        channel = tokio::time::timeout_at(deadline, open) =>
            channel.map_err(|_| ExecError::TimedOut)??,
    };
    // The caller owns the opened channel before queueing exec. A timed-out
    // open can therefore never start a command in its detached cleanup task.
    let dispatched = if let Some(fence) = receipt.admission {
        // The decision and the queueing are one step (the fence), with
        // nothing awaited in it, so a cancel is read just before.
        let channel = unsent.channel.as_ref().expect("confirmed SSH channel");
        if ready_now(cancelled.as_mut()) {
            Err(ExecError::Cancelled)
        } else {
            match fence.enqueue(channel.exec(command.to_owned())) {
                Ok(Ok(())) => Ok(()),
                Ok(Err(error)) if connection.is_open() => Err(ExecError::Spawn(error.to_string())),
                Ok(Err(_)) => Err(ExecError::Unreachable("the connection was lost".into())),
                Err(crate::ports::Withheld::Stale) => Err(ExecError::ScopeChanged(
                    "the saved hosts were edited before the agent was started: nothing was started, start again"
                        .into(),
                )),
                Err(crate::ports::Withheld::Busy) => Err(ExecError::ScopeChanged(
                    "the connection could not take the command at once: nothing was started, start again"
                        .into(),
                )),
            }
        }
    } else {
        let channel = unsent.channel.as_ref().expect("confirmed SSH channel");
        tokio::select! {
            biased;
            () = &mut cancelled => Err(ExecError::Cancelled),
            sent = tokio::time::timeout_at(deadline, channel.exec(command.to_owned())) =>
                match sent {
                    Ok(Ok(())) => Ok(()),
                    Err(_) => Err(ExecError::TimedOut),
                    Ok(Err(error)) if connection.is_open() => Err(ExecError::Spawn(error.to_string())),
                    Ok(Err(_)) => Err(ExecError::Unreachable("the connection was lost".into())),
                },
        }
    };
    if let Err(error) = dispatched {
        if request.stdout_limit == OutputLimit::Drain
            && matches!(error, ExecError::Cancelled | ExecError::TimedOut)
        {
            let resolution = unsent.defer_close();
            if let Some(pending) = receipt.pending {
                *pending.lock().unwrap_or_else(PoisonError::into_inner) = Some(resolution);
            }
            return Err(ExecError::Unresolved(
                "remote command dispatch was not confirmed by peer".into(),
            ));
        }
        return Err(error);
    }
    if let Some(sent) = receipt.sent {
        sent.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    let mut stream = unsent.start(request.stdin.clone(), request.atomic_stdin);
    let read = read_exec(&mut stream.stream.events, &stream.stream.closed, request);
    let result = tokio::select! {
        biased;
        () = &mut cancelled => Err(ExecError::Cancelled),
        result = tokio::time::timeout_at(deadline, read) => result.unwrap_or(Err(ExecError::TimedOut)),
    };
    let interrupt = match &result {
        Ok(output) => output.stopped_at_cap,
        Err(error) => matches!(error, ExecError::Cancelled | ExecError::TimedOut),
    };
    let state = stream.close(interrupt, request.atomic_stdin).await;
    finish_admitted_exec(stream, request, result, state, interrupt, receipt.pending)
}

fn finish_admitted_exec(
    mut stream: ExecRun,
    request: &ExecRequest,
    result: Result<ExecOutput, ExecError>,
    state: ExecCloseState,
    interrupt: bool,
    pending: Option<&Mutex<Option<watch::Receiver<bool>>>>,
) -> Result<ExecOutput, ExecError> {
    if state.is_peer_closed() {
        drop(stream.permits.take());
    }
    if state == ExecCloseState::PeerClosedAfterInput
        && request.stdout_limit == OutputLimit::Drain
        && (interrupt
            || matches!(result, Err(ExecError::Unreachable(_)))
            || result.as_ref().is_ok_and(|output| output.code.is_none()))
    {
        if let Some(pending) = pending {
            *pending.lock().unwrap_or_else(PoisonError::into_inner) = Some(watch::channel(true).1);
        }
        return Err(ExecError::Unresolved(
            "remote command was interrupted after its complete input may have arrived".into(),
        ));
    }
    if state == ExecCloseState::Unresolved
        && (request.stdout_limit == OutputLimit::Drain
            || matches!(result, Err(ExecError::Cancelled | ExecError::TimedOut)))
    {
        if !interrupt {
            stream.stream.terminator.kill();
            stream.stream.events.close();
        }
        let resolution = stream.defer_release();
        if let Some(pending) = pending {
            *pending.lock().unwrap_or_else(PoisonError::into_inner) = Some(resolution);
        }
        return Err(ExecError::Unresolved(
            "remote command close was not confirmed by peer".into(),
        ));
    }
    result
}

async fn read_exec(
    events: &mut tokio::sync::mpsc::Receiver<ExecEvent>,
    closed: &watch::Receiver<ExecCloseState>,
    request: &ExecRequest,
) -> Result<ExecOutput, ExecError> {
    let mut output = ExecOutput {
        post_pin_error: None,
        code: None,
        stdout: Vec::new(),
        stderr: Vec::new(),
        truncated: false,
        stopped_at_cap: false,
    };
    while let Some(event) = events.recv().await {
        match event {
            ExecEvent::Stdout(chunk) => {
                let room = request.max_output.saturating_sub(output.stdout.len());
                output
                    .stdout
                    .extend_from_slice(&chunk[..chunk.len().min(room)]);
                if chunk.len() > room {
                    output.truncated = true;
                    if request.stdout_limit == OutputLimit::Stop
                        && *closed.borrow() == ExecCloseState::Open
                    {
                        output.stopped_at_cap = true;
                        return Ok(output);
                    }
                }
            }
            ExecEvent::Stderr(chunk) => {
                let room = request.max_stderr.saturating_sub(output.stderr.len());
                output
                    .stderr
                    .extend_from_slice(&chunk[..chunk.len().min(room)]);
            }
            ExecEvent::Exited { code } => {
                output.code = code.and_then(|c| i32::try_from(c).ok());
                return Ok(output);
            }
            ExecEvent::Rejected => {
                return Err(ExecError::Spawn("remote host refused exec request".into()));
            }
            ExecEvent::Lost => {
                return Err(ExecError::Unreachable("the connection was lost".into()));
            }
        }
    }
    Err(ExecError::Unreachable("the channel closed".into()))
}

struct SshBoundExec {
    connection: Arc<dyn SshConnection>,
    channels: ExecChannels,
    pending: Mutex<Option<watch::Receiver<bool>>>,
}

impl BoundHostExec for SshBoundExec {
    fn default_git_ignore(&self) -> BoxFuture<'_, Result<Option<String>, ExecError>> {
        Box::pin(async {
            let script = concat!(
                r#"if test -n "$XDG_CONFIG_HOME"; then printf '%s\000' "$XDG_CONFIG_HOME/git/ignore"; "#,
                r#"elif test "${HOME+x}" = x; then printf '%s\000' "$HOME/.config/git/ignore"; fi"#,
            );
            let mut request = path_probe(script.to_owned(), "");
            request.max_output = MAX_PINNED_FILE_BYTES;
            let output = self.run(request).await?;
            if output.code != Some(0) || output.truncated || !output.stderr.is_empty() {
                return Err(pin_changed());
            }
            if output.stdout.is_empty() {
                return Ok(None);
            }
            let path = output.stdout.strip_suffix(b"\0").ok_or_else(pin_changed)?;
            let path = std::str::from_utf8(path).map_err(|_| pin_changed())?;
            Ok(Some(path.to_owned()))
        })
    }

    fn pending_resolution(&self) -> Option<watch::Receiver<bool>> {
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn dir_identity<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<Option<DirIdentity>, ExecError>> {
        Box::pin(async move {
            let script = format!("p=$1; {REMOTE_DIRECTORY_ID}");
            let output = self.run(path_probe(script, path)).await?;
            let id = (output.code == Some(0) && !output.truncated)
                .then(|| {
                    std::str::from_utf8(&output.stdout)
                        .ok()?
                        .trim_end()
                        .split_once(':')
                })
                .flatten()
                .and_then(|(device, inode)| {
                    Some(DirIdentity {
                        device: device.parse().ok()?,
                        inode: inode.parse().ok()?,
                    })
                });
            id.map(Some).ok_or_else(|| {
                ExecError::ScopeChanged("repository directory is inaccessible".into())
            })
        })
    }

    fn inspect_file<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<Option<PinnedFile>, ExecError>> {
        Box::pin(async move {
            let script = format!(
                r#"p=$1; if {REMOTE_PATH_ABSENT}; then exit 1; fi; id=$({REMOTE_FILE_ID}) || exit 124; printf "%s\n" "$id"; head -c 65537 < "$p" || exit 124; test "$({REMOTE_FILE_ID})" = "$id" || exit 124"#
            );
            let mut request = path_probe(script, path);
            request.max_output = MAX_PINNED_FILE_BYTES + 128;
            let output = self.run(request).await?;
            if output.code == Some(1) && output.stdout.is_empty() {
                return Ok(None);
            }
            parse_pinned_file(&output).map(Some)
        })
    }

    fn path_absent<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<bool, ExecError>> {
        Box::pin(async move {
            let script = format!(
                "p=$1; if {REMOTE_PATH_ABSENT}; then printf absent; else printf present; fi"
            );
            let output = self.run(path_probe(script, path)).await?;
            Ok(output.code == Some(0) && output.stdout == b"absent")
        })
    }

    fn run_cancellable(
        &self,
        request: ExecRequest,
        cancel: Option<watch::Receiver<bool>>,
    ) -> BoxFuture<'_, Result<ExecOutput, ExecError>> {
        Box::pin(async move {
            if !self.connection.is_open() {
                return Err(ExecError::Unreachable("the connection was lost".into()));
            }
            let class = if request.live_only {
                OpenClass::Passive
            } else {
                OpenClass::Regular
            };
            // Keep admission through the post-exit check, including the gap
            // between closing the command's channel and opening the probe.
            let permits = self.channels.admit(class)?;
            let mut output = run_admitted_exec(
                &self.channels.opens,
                Arc::clone(&permits),
                &self.connection,
                &remote_command(&request)?,
                &request,
                cancel,
                ExecReceipt {
                    pending: Some(&self.pending),
                    sent: None,
                    admission: None,
                },
            )
            .await?;
            if (!request.pins.is_empty() || !request.dispatch_pins.is_empty())
                && output.code == Some(124)
                && output.stdout == PIN_FAILURE.as_bytes()
            {
                return Err(pin_changed());
            }
            if !request.pins.is_empty() {
                let mut verify =
                    ExecRequest::new(vec!["true".into()]).limited(128, request.timeout);
                verify.live_only = request.live_only;
                verify.dispatch_pins = request.pins;
                let rechecked = async {
                    let checked = run_admitted_exec(
                        &self.channels.opens,
                        permits,
                        &self.connection,
                        &remote_command(&verify)?,
                        &verify,
                        None,
                        ExecReceipt::default(),
                    )
                    .await?;
                    if checked.code == Some(0) {
                        Ok(())
                    } else {
                        Err(pin_changed())
                    }
                };
                output.post_pin_error = rechecked.await.err();
            }
            Ok(output)
        })
    }
}

const REMOTE_DIRECTORY_ID: &str = r#"test -d "$p" && { stat -L -c "%d:%i" -- "$p" 2>/dev/null || stat -L -f "%d:%i" -- "$p" 2>/dev/null; }"#;
const REMOTE_PATH_ABSENT: &str = r#"! test -e "$p" && ! test -L "$p""#;
const REMOTE_FILE_ID: &str = r#"test -f "$p" && ! test -L "$p" && { stat -c "%d:%i" -- "$p" 2>/dev/null || stat -f "%d:%i" -- "$p" 2>/dev/null; }"#;

fn pin_changed() -> ExecError {
    ExecError::ScopeChanged(
        "remote repository directory or attribute policy changed during operation".into(),
    )
}

fn parse_pinned_file(output: &ExecOutput) -> Result<PinnedFile, ExecError> {
    if output.code != Some(0) || output.truncated {
        return Err(pin_changed());
    }
    let mut parts = output.stdout.splitn(2, |byte| *byte == b'\n');
    let identity = parts.next().ok_or_else(pin_changed)?;
    let bytes = parts.next().ok_or_else(pin_changed)?;
    let (device, inode) = std::str::from_utf8(identity)
        .ok()
        .and_then(|text| text.split_once(':'))
        .ok_or_else(pin_changed)?;
    if bytes.len() > MAX_PINNED_FILE_BYTES {
        return Err(pin_changed());
    }
    Ok(PinnedFile {
        id: DirIdentity {
            device: device.parse().map_err(|_| pin_changed())?,
            inode: inode.parse().map_err(|_| pin_changed())?,
        },
        bytes: bytes.to_vec(),
    })
}

const PIN_FAILURE: &str = "tauminus: path pin failed";

fn path_probe(script: String, path: &str) -> ExecRequest {
    ExecRequest::new(vec![
        "sh".into(),
        "-c".into(),
        script,
        "sh".into(),
        path.to_owned(),
    ])
    .limited(
        128,
        Duration::from_millis(tauminus_domain::git_status::GIT_TIMEOUT_MS),
    )
    .with_stderr(128)
}

impl HostExec for SshHosts {
    fn run<'a>(
        &'a self,
        host: &'a HostRef,
        mut request: ExecRequest,
    ) -> BoxFuture<'a, Result<ExecOutput, ExecError>> {
        Box::pin(async move {
            let started = Instant::now();
            let bound = tokio::time::timeout(request.timeout, self.bind(host, request.live_only))
                .await
                .map_err(|_| ExecError::TimedOut)??;
            request.timeout = request.timeout.saturating_sub(started.elapsed());
            bound.run(request).await
        })
    }

    fn bind<'a>(
        &'a self,
        host: &'a HostRef,
        live_only: bool,
    ) -> BoxFuture<'a, Result<Arc<dyn BoundHostExec>, ExecError>> {
        Box::pin(async move {
            let (id, connection) = self
                .connection_with(host, live_only)
                .await
                .map_err(ExecError::Unreachable)?;
            let class = if live_only {
                OpenClass::Passive
            } else {
                OpenClass::Regular
            };
            // The quoting is POSIX. Windows SSH accounts can use any shell.
            if self
                .family_of(&id, &connection, class)
                .await
                .map_err(ExecError::Unreachable)?
                == OsFamily::Windows
            {
                return Err(ExecError::Spawn(
                    "commands on a Windows host are not supported yet".into(),
                ));
            }
            let channels = self.exec_channels(&id, &connection);
            let bound: Arc<dyn BoundHostExec> = Arc::new(SshBoundExec {
                connection,
                channels,
                pending: Mutex::default(),
            });
            Ok(bound)
        })
    }

    fn is_live<'a>(&'a self, host: &'a HostRef) -> BoxFuture<'a, Result<bool, ExecError>> {
        Box::pin(async move {
            Ok(self
                .connection_with(host, true)
                .await
                .is_ok_and(|(_, connection)| connection.is_open()))
        })
    }
}

/// The result line of the folder check in `stdout`: the last line that is
/// exactly one of the markers, whatever else the shell printed. A marker
/// inside a longer line is part of that line and does not count.
fn check_marker(stdout: &str) -> Option<&'static str> {
    stdout.lines().rev().find_map(|line| match line.trim() {
        CHECK_OK => Some(CHECK_OK),
        CHECK_NO_SEARCH => Some(CHECK_NO_SEARCH),
        CHECK_NO_READ => Some(CHECK_NO_READ),
        _ => None,
    })
}

/// The launchers of the install path, absolute: the system's own `sh` and `env`, never names that
/// an account's `PATH` resolves.
pub(crate) const SH_LAUNCHER: &str = "/bin/sh";
pub(crate) const ENV_LAUNCHER: &str = "/usr/bin/env";

/// `sh -c 'exec "$@" 2>/dev/null' sh env [-u NAME] [NAME=value] argv...`:
/// the login shell only has to read single-quoted words, and stderr (which
/// an exec channel merges into the output) is dropped. A removal rule
/// ending in `*` removes the bare prefix name; the remote environment is the
/// account's own, so this is not a defence against its owner.
///
/// A request with `trusted_launch` (the install path) has the absolute `/bin/sh` and `/usr/bin/env`
/// in place of `sh` and `env`. One with `forward_path` carries the account's `PATH` as the word
/// `TAUMINUS_OLDPATH="$PATH"`, which the login shell expands.
///
/// A word with a control character is refused: csh cannot quote a newline.
pub(crate) fn remote_command(request: &ExecRequest) -> Result<String, ExecError> {
    // Only the install path (the facts read, the steps and the stop check) asks for the absolute
    // launchers. Every other command keeps the names, as it always had.
    let (sh, env) = if request.trusted_launch {
        (SH_LAUNCHER, ENV_LAUNCHER)
    } else {
        ("sh", "env")
    };
    let mut words: Vec<String> = vec![env.to_owned()];
    let extended = request.max_stderr > 0
        || request.stdin.is_some()
        || request.git_snapshot.is_some()
        || request.git_index_transaction.is_some()
        || !request.pins.is_empty()
        || !request.dispatch_pins.is_empty();
    let scrub_git_config = extended && request.env_remove.iter().any(|name| name == "GIT_CONFIG*");
    let comparison = request
        .git_snapshot
        .as_ref()
        .is_some_and(|policy| policy.blob_comparison.is_some());
    let untracked = request
        .git_snapshot
        .as_ref()
        .is_some_and(|policy| policy.untracked_comparison);
    for name in &request.env_remove {
        if (untracked && matches!(name.as_str(), "GIT_INDEX_FILE" | "GIT_OBJECT_DIRECTORY"))
            || (scrub_git_config && name == "GIT_CONFIG*")
            || ((request.git_index_transaction.is_some() || comparison) && name == "GIT_INDEX_FILE")
        {
            continue;
        }
        words.push("-u".to_owned());
        words.push(name.trim_end_matches('*').to_owned());
    }
    for (name, value) in &request.env {
        if !(comparison && name == "GIT_INDEX_FILE"
            || untracked && matches!(name.as_str(), "GIT_INDEX_FILE" | "GIT_OBJECT_DIRECTORY"))
        {
            words.push(format!("{name}={value}"));
        }
    }
    words.extend(request.argv.iter().cloned());
    if extended {
        return extended_remote_command(words, scrub_git_config, request);
    }
    let forwarded = |w: &String| request.forward_path && w == crate::ports::FORWARD_PATH_WORD;
    if !words.iter().all(|w| forwarded(w) || shell_safe(w)) {
        return Err(ExecError::Spawn(
            "an argument holds a control character, which a login shell may misread".to_owned(),
        ));
    }
    // The one word the login shell expands is the account's `PATH`, in double quotes so that spaces
    // and glob characters survive; the expansion is data and is never read as shell text again.
    let quoted: Vec<String> = words
        .iter()
        .map(|w| {
            if forwarded(w) {
                "TAUMINUS_OLDPATH=\"$PATH\"".to_owned()
            } else {
                sh_quote(w)
            }
        })
        .collect();
    Ok(format!(
        "{sh} -c 'exec \"$@\" 2>/dev/null' sh {}",
        quoted.join(" ")
    ))
}

/// Use control-free argv words for the login shell. The inner POSIX shell
/// decodes each word in place, retaining trailing newlines before exec.
fn extended_remote_command(
    mut words: Vec<String>,
    scrub_git_config: bool,
    request: &ExecRequest,
) -> Result<String, ExecError> {
    use std::fmt::Write as _;
    let mut script = String::new();
    if request.max_stderr == 0 {
        script.push_str("exec 2>/dev/null; ");
    }
    if scrub_git_config {
        // Only shell identifiers can be unset. Git's configuration override
        // variables use this alphabet, including numbered key/value pairs.
        script.push_str(r#"names=$(awk "BEGIN { for (name in ENVIRON) if (name ~ /^GIT_CONFIG[A-Za-z0-9_]*$/) print name }") || exit 125; for name in $names; do unset "$name" || exit 125; done; "#);
    }
    script.push_str("for word do ");
    if request.forward_path {
        script.push_str(r#"case "$word" in TAUMINUS_OLDPATH=*) decoded=${word}_ ;; *) "#);
    }
    script.push_str(r#"decoded=$(printf "%b_" "$word") || exit 125; "#);
    if request.forward_path {
        script.push_str(";; esac; ");
    }
    script.push_str(r#"shift; set -- "$@" "${decoded%_}"; done; "#);
    let buffered = request.atomic_stdin && request.stdin.is_some();
    let snapshot = request.git_snapshot.as_ref();
    let transaction = request.git_index_transaction.as_ref();
    if buffered || snapshot.is_some() || transaction.is_some() {
        script.push_str(concat!(
            r#"tmpsrc=; payload=; sn=; ti=; index_lock=; head_lock=; ref_lock=; packed_lock=; ref_dirs=; cleanup() { "#,
            r#"if test -n "$tmpsrc"; then rm -f -- "$tmpsrc"; fi; "#,
            r#"if test -n "$payload"; then rm -f -- "$payload"; fi; "#,
            r#"if test -n "$sn"; then rm -rf -- "$sn"; fi; "#,
            r#"if test -n "$ti"; then rm -rf -- "$ti"; fi; "#,
            r#"for lock in "$packed_lock" "$ref_lock"; do if test -n "$lock"; then rm -f -- "$lock"; fi; done; "#,
            r#"printf '%s' "$ref_dirs" | while IFS= read -r dir; do rmdir -- "$dir" 2>/dev/null || :; done; "#,
            r#"for lock in "$head_lock" "$index_lock"; do if test -n "$lock"; then rm -f -- "$lock"; fi; done; "#,
            r#"}; trap cleanup EXIT; trap 'exit 125' HUP INT TERM; "#,
        ));
    }
    if buffered {
        append_atomic_input(
            &mut script,
            request.stdin.as_ref().map_or(0, Vec::len),
            transaction.is_some(),
        );
    }
    if !request.pins.is_empty()
        || !request.dispatch_pins.is_empty()
        || snapshot.is_some()
        || transaction.is_some()
    {
        let _ = write!(
            script,
            "scope_changed() {{ printf '%s' '{PIN_FAILURE}'; exit 124; }}; "
        );
    }
    let replacement_index = snapshot
        .map(|policy| policy.git_dir_argument(&words).ok_or_else(pin_changed))
        .transpose()?;
    let replacement_excludes = snapshot.and_then(|policy| policy.excludes_file_argument(&words));
    let replacement_attributes =
        snapshot.and_then(|policy| policy.attributes_file_argument(&words));
    let pin_count = request.pins.len() + request.dispatch_pins.len();
    if let Some(transaction) = transaction {
        if !buffered || snapshot.is_some() {
            return Err(ExecError::Spawn(
                "invalid Git index transaction request".into(),
            ));
        }
        append_remote_index_transaction(&mut script, &mut words, request, transaction)?;
    } else {
        append_remote_pins(
            &mut script,
            &mut words,
            request.pins.iter().chain(&request.dispatch_pins),
        )?;
        if snapshot.is_some() {
            append_remote_snapshot(
                &mut script,
                &mut words,
                request,
                pin_count,
                replacement_index.expect("Git directory argument"),
                replacement_excludes,
                replacement_attributes,
            )?;
        }
        match (snapshot.is_some(), buffered) {
            (true, true) => script.push_str(r#""$@" <&3 3<&-; exit $?"#),
            (true, false) => script.push_str(r#""$@"; exit $?"#),
            (false, true) => script.push_str(r#"exec "$@" <&3 3<&-"#),
            (false, false) => script.push_str(r#"exec "$@""#),
        }
    }
    encode_remote_command(&script, words, request)
}

fn encode_remote_command(
    script: &str,
    words: Vec<String>,
    request: &ExecRequest,
) -> Result<String, ExecError> {
    use std::fmt::Write as _;
    if words.iter().any(|word| word.contains('\0')) {
        return Err(ExecError::Spawn("an argument contains NUL".to_owned()));
    }
    let sh = if request.trusted_launch {
        SH_LAUNCHER
    } else {
        "sh"
    };
    let mut command = format!("{sh} -c {} sh", sh_quote(script));
    for word in words {
        if request.forward_path && word == crate::ports::FORWARD_PATH_WORD {
            command.push_str(r#" "TAUMINUS_OLDPATH=$PATH""#);
            continue;
        }
        command.push_str(" '");
        for byte in word.bytes() {
            let _ = write!(command, "\\0{byte:03o}");
        }
        command.push('\'');
    }
    Ok(command)
}

fn append_remote_index_transaction(
    script: &mut String,
    words: &mut Vec<String>,
    request: &ExecRequest,
    transaction: &crate::ports::GitIndexTransaction,
) -> Result<(), ExecError> {
    use std::fmt::Write as _;
    let reference = transaction.symbolic_ref.as_deref().unwrap_or_default();
    if !reference.is_empty()
        && (!reference.starts_with("refs/")
            || reference.chars().any(char::is_control)
            || reference
                .split('/')
                .any(|part| matches!(part, "" | "." | "..")))
    {
        return Err(pin_changed());
    }
    script.push_str("gd=$1; cdpath=$2; ref=$3; shift 3; gi=$gd/index; check_pins() { ");
    let env_words = words.len() - request.argv.len();
    let pins = request.pins.len() + request.dispatch_pins.len();
    append_remote_pins(
        script,
        words,
        request.pins.iter().chain(&request.dispatch_pins),
    )?;
    words.splice(
        0..0,
        [
            transaction.git_dir.clone(),
            transaction.common_dir.clone(),
            reference.to_owned(),
        ],
    );
    // Keep lock cleanup in the shell that acquired the lock. Git only takes
    // the temporary index lock, even when it is killed mid-update.
    script.push_str(concat!(
        r#":; }; check_pins "$@"; "#,
        r#"lock_git() { ! test -e "$1" && ! test -L "$1" && (set -C; : >"$1"); }; "#,
        r#"trap '' HUP INT TERM; lock_git "$gi.lock" || exit 125; index_lock=$gi.lock; "#,
        r#"lock_git "$gd/HEAD.lock" || exit 125; head_lock=$gd/HEAD.lock; "#,
        r#"if test -n "$ref"; then original=$(pwd -P) && cd -P -- "$cdpath" || scope_changed; "#,
        r#"base=$(pwd -P) || scope_changed; here=$base; rest=$ref; "#,
        r#"while test "${rest#*/}" != "$rest"; do part=./${rest%%/*}; rest=${rest#*/}; "#,
        r#"if ! test -e "$part" && ! test -L "$part"; then "#,
        r#"if mkdir -- "$part"; then ref_dirs=$(printf '%s\n%s_' "$here/${part#./}" "$ref_dirs"); ref_dirs=${ref_dirs%_}; fi; fi; "#,
        r#"! test -L "$part" && cd -P -- "$part" && test "$(pwd -P)" = "$here/${part#./}" || scope_changed; here=$here/${part#./}; done; "#,
        r#"lock_git "./$rest.lock" || exit 125; ref_lock=$here/$rest.lock; "#,
        r#"cd -P -- "$original" || scope_changed; lock_git "$base/packed-refs.lock" || exit 125; packed_lock=$base/packed-refs.lock; fi; "#,
        r#"trap 'exit 125' HUP INT TERM; check_pins "$@"; ti=$(mktemp -d "$gd/tm-index.XXXXXX") || exit 125; "#,
    ));
    append_git_file_copy(script);
    let _ = write!(
        script,
        r#"run_index() {{ shift {pins}; GIT_INDEX_FILE=$ti/index "$@" 3<&-; }}; "#
    );
    script.push_str(r#"copy_git_file "$gi" "$ti/index"; had_index=; if test -f "$ti/index"; then had_index=1; fi; "#);
    if let Some(removed) = request.mixed_index_removal_bytes() {
        let size = request.stdin.as_ref().expect("mixed index input").len() - removed;
        let _ = write!(
            script,
            concat!(
                r#"cat <&3 >"$ti/input" && head -c {removed} "$ti/input" >"$ti/remove" && "#,
                r#"tail -c {size} "$ti/input" >"$ti/restore" || exit 125; "#,
                r#"run_index "$@" <"$ti/remove" || exit $?; exec 3<"$ti/restore" || exit 125; "#,
            ),
            removed = removed,
            size = size
        );
    }
    let _ = write!(
        script,
        concat!(
            // Git's --index-info permits D/F replacements. Restore the same entries
            // first using --cacheinfo, which refuses such conflicts by default.
            // Pass the same env executable, removals, and overrides to the guard as
            // to update-index. Its positional parameters are individual argv words.
            r#"guard_index() {{ shift {pins}; total=$#; remaining={env_words}; for word do set -- "$@" "$word"; remaining=$((remaining-1)); test "$remaining" -gt 0 || break; done; shift "$total"; "#,
            r#""$@" xargs -0 -n 64 sh -c 'gd=$1; shift; count=$#; set -- "$@" git --git-dir "$gd" -c core.fsmonitor=false -c core.splitIndex=false -c core.hooksPath=/dev/null update-index --add; changed=; "#,
            "tab=$(printf \"\\t\"); ",
            r#"while test "$count" -gt 0; do record=$1; shift; count=$((count-1)); case "$record" in "0 "*) continue;; esac; header=${{record%%"$tab"*}}; path=${{record#*"$tab"}}; mode=${{header%% *}}; oid=${{header#* }}; set -- "$@" --cacheinfo "$mode,$oid,$path"; changed=1; done; test -z "$changed" || "$@"' sh "$gd" <&4; }}; "#,
            r#"GIT_INDEX_FILE=$ti/index guard_index "$@" || exit 125; exec 4<&-; "#,
            r#"run_index "$@" <&3 || exit $?; check_pins "$@"; "#,
            r#"if test -f "$ti/index" && ! test -L "$ti/index"; then "#,
            r#"! test -L "$gi" && {{ ! test -e "$gi" || test -f "$gi"; }} && mv -f -- "$ti/index" "$gi" || exit 125; "#,
            r#"else test -z "$had_index" && ! test -e "$gi" && ! test -L "$gi" || exit 125; fi; exit 0"#,
        ),
        pins = pins,
        env_words = env_words
    );
    Ok(())
}

fn append_atomic_input(script: &mut String, stdin_len: usize, replay_index: bool) {
    use std::fmt::Write as _;
    let _ = write!(
        script,
        concat!(
            r#"input_dir=$(cd -P -- "${{TMPDIR:-/tmp}}" && pwd -P) || exit 125; "#,
            r#"tmpsrc=$(mktemp "$input_dir/tm-in.XXXXXX") || exit 125; cat >"$tmpsrc" || exit 125; "#,
            r#"bytes=$(wc -c <"$tmpsrc") && test "$((bytes))" = "{}" && test "$(tail -c 1 "$tmpsrc")" = 1 || exit 125; "#,
            r#"payload=$(mktemp "$input_dir/tm-in.XXXXXX") && head -c {} <"$tmpsrc" >"$payload" || exit 125; "#,
            r#"bytes=$(wc -c <"$payload") && test "$((bytes))" = "{}" || exit 125; "#,
            r#"rm -f -- "$tmpsrc" || exit 125; tmpsrc=; "#,
            r#"exec 3<"$payload" || exit 125; "#,
        ),
        stdin_len + 1,
        stdin_len,
        stdin_len,
    );
    if replay_index {
        script.push_str(r#"exec 4<"$payload" || exit 125; "#);
    }
    script.push_str(r#"rm -f -- "$payload" || exit 125; payload=; "#);
}

fn append_remote_pins<'a>(
    script: &mut String,
    words: &mut Vec<String>,
    pins: impl Iterator<Item = &'a PathPin>,
) -> Result<(), ExecError> {
    use std::fmt::Write as _;
    for (index, pin) in pins.enumerate() {
        let (path, check) = match pin {
            PathPin::Dir { path, id } => (
                path,
                format!(
                    r#"test "$({REMOTE_DIRECTORY_ID})" = "{}:{}""#,
                    id.device, id.inode
                ),
            ),
            PathPin::Absent { path } => (path, REMOTE_PATH_ABSENT.to_owned()),
            PathPin::FileSnapshot { path, id, sha256 } => {
                if sha256.len() != 64 || !sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                    return Err(pin_changed());
                }
                (
                    path,
                    format!(
                        r#"test "$({REMOTE_FILE_ID})" = "{device}:{inode}" && head -c 0 </dev/null 2>/dev/null && (exec 3<"$p" && test "$({REMOTE_FILE_ID})" = "{device}:{inode}" && digest=$(head -c {read_limit} <&3 | {{ if command -v sha256sum >/dev/null; then sha256sum; elif command -v shasum >/dev/null; then shasum -a 256; else sha256 -q; fi; }} 2>/dev/null) && test "${{digest%% *}}" = "{sha256}") && test "$({REMOTE_FILE_ID})" = "{device}:{inode}""#,
                        device = id.device,
                        inode = id.inode,
                        read_limit = MAX_PINNED_FILE_BYTES + 1,
                    ),
                )
            }
        };
        words.insert(index, path.clone());
        let _ = write!(script, "p=$1; shift; {{ {check}; }} || scope_changed; ");
    }
    Ok(())
}

fn append_remote_snapshot(
    script: &mut String,
    words: &mut Vec<String>,
    request: &ExecRequest,
    offset: usize,
    replacement_index: usize,
    replacement_excludes: Option<usize>,
    replacement_attributes: Option<usize>,
) -> Result<(), ExecError> {
    use std::fmt::Write as _;
    let policy = request.git_snapshot.as_ref().ok_or_else(pin_changed)?;
    let env_count = words.len() - offset - request.argv.len();
    words.splice(
        offset..offset,
        [policy.git_dir.clone(), policy.common_dir.clone()],
    );
    script.push_str(concat!(
        r#"gd=$1; cdpath=$2; shift 2; sn=$(mktemp -d "${TMPDIR:-/tmp}/tm-git.XXXXXX") && chmod 700 "$sn" || exit 125; "#,
        r#"absolute_snapshot=$(cd -P -- "$sn" && pwd -P) || exit 125; sn=$absolute_snapshot; "#,
        r#"sc=$sn/common; sg=$sc; mkdir -p "$sc/info" || exit 125; "#,
        r#"if test "$gd" != "$cdpath"; then sg=$sn/git; mkdir "$sg" && printf '../common\n' >"$sg/commondir" || exit 125; fi; "#,
    ));
    let mut position = offset + 2;
    for (pin, dest, fallback) in [
        (&policy.config, "$sc/config", Some("")),
        (&policy.worktree_config, "$sg/config.worktree", None),
        (&policy.info_attributes, "$sc/info/attributes", Some("#")),
    ] {
        let path = remote_snapshot_policy(script, pin, dest, fallback)?;
        words.insert(position, path.to_owned());
        position += 1;
    }
    let mut replacements = String::new();
    for (pin, index, key, dest) in [
        (
            &policy.excludes_file,
            replacement_excludes,
            "core.excludesFile",
            "$sc/global-exclude",
        ),
        (
            &policy.attributes_file,
            replacement_attributes,
            "core.attributesFile",
            "$sc/global-attributes",
        ),
    ] {
        if let (Some(pin), Some(index)) = (pin, index) {
            let path = remote_snapshot_policy(script, pin, dest, Some(""))?;
            words.insert(position, path.to_owned());
            position += 1;
            let _ = write!(
                replacements,
                r#"if test "$index" = "{index}"; then word={key}={dest}; fi; "#
            );
        }
    }
    let _ = write!(
        script,
        r#"p=$gd/HEAD; head_id=$({REMOTE_FILE_ID}) || scope_changed; (exec 3<"$p" && test "$({REMOTE_FILE_ID})" = "$head_id" && head -c 4097 <&3 >"$sg/HEAD") && test "$({REMOTE_FILE_ID})" = "$head_id" || scope_changed; "#
    );
    script.push_str(concat!(
        r#"bytes=$(wc -c <"$sg/HEAD") && test "$((bytes))" -le 4096 && chmod 444 "$sg/HEAD" || scope_changed; "#,
        r#"link_entry() { if test -e "$1" || test -L "$1"; then ln -s -- "$1" "$2" || exit 125; fi; }; "#,
        r#"for name in objects refs modules; do link_entry "$cdpath/$name" "$sc/$name"; done; "#,
        r#"for name in rebase-merge rebase-apply; do link_entry "$gd/$name" "$sg/$name"; done; "#,
    ));
    append_git_file_copy(script);
    script.push_str(concat!(
        r#"snapshot_file() { copy_git_file "$1" "$2"; if test -f "$2"; then chmod 444 "$2" || exit 125; fi; }; "#,
        r#"for name in packed-refs shallow info/exclude; do snapshot_file "$cdpath/$name" "$sc/$name"; done; "#,
        r#"for name in gitdir MERGE_HEAD CHERRY_PICK_HEAD REVERT_HEAD REBASE_HEAD BISECT_LOG; do snapshot_file "$gd/$name" "$sg/$name"; done; "#,
    ));
    if policy.blob_comparison.is_none() && !policy.untracked_comparison {
        script.push_str(concat!(
            r#"snapshot_file "$gd/index" "$sg/index"; "#,
            r#"for entry in "$gd"/sharedindex.*; do snapshot_file "$entry" "$sg/${entry##*/}"; done; "#,
        ));
    }
    let comparison = policy
        .blob_comparison
        .as_ref()
        .map(|comparison| {
            let (command, record) = comparison
                .index_info(&request.argv)
                .ok_or_else(pin_changed)?;
            words.splice(
                position..position,
                [record, comparison.worktree_file.clone()],
            );
            script.push_str("record=$1; operand=$2; shift 2; ");
            Ok::<_, ExecError>(command)
        })
        .transpose()?;
    let _ = write!(
        script,
        r#"index=0; for word do if test "$index" = "{replacement_index}"; then word=$sg; fi; {replacements}shift; set -- "$@" "$word"; index=$((index + 1)); done; "#
    );
    if policy.untracked_comparison {
        append_untracked_comparison(script, request, env_count)?;
    }
    if let Some(command) = comparison {
        append_blob_comparison(script, env_count, command);
    }
    Ok(())
}

fn append_untracked_comparison(
    script: &mut String,
    request: &ExecRequest,
    env_count: usize,
) -> Result<(), ExecError> {
    use std::fmt::Write as _;
    let (command, separator) =
        crate::ports::GitReadSnapshot::untracked_setup(&request.argv).ok_or_else(pin_changed)?;
    let prefix = env_count + command;
    let operands = env_count + separator + 1;
    let _ = write!(
        script,
        concat!(
            r#"export GIT_INDEX_FILE="$sn/count-index" GIT_OBJECT_DIRECTORY="$sn/count-objects"; "#,
            r#"mkdir -p "$GIT_OBJECT_DIRECTORY/info" && printf '%s\n' '../common/objects' >"$GIT_OBJECT_DIRECTORY/info/alternates" || exit 125; "#,
            r#"seed_untracked() {{ i=0; for arg do shift; if test "$i" -lt {prefix} || test "$i" -ge {operands}; then set -- "$@" "$arg"; fi; "#,
            r#"i=$((i+1)); if test "$i" = {prefix}; then set -- "$@" add -N -f --; fi; done; "$@" 3<&-; }}; seed_untracked "$@" || exit 125; "#
        ),
        prefix = prefix,
        operands = operands
    );
    Ok(())
}

fn append_blob_comparison(script: &mut String, env_count: usize, command: usize) {
    use std::fmt::Write as _;
    let prefix = env_count + command;
    let _ = write!(
        script,
        concat!(
            r#"export GIT_INDEX_FILE="$sn/cmp-idx"; "#,
            r#"seed_index() {{ n={prefix}; for arg do if test "$n" = 0; then break; fi; "#,
            r#"shift; set -- "$@" "$arg"; n=$((n - 1)); done; shift "$(($# - {prefix}))"; "#,
            r#"printf '%s\000' "$record" | "$@" update-index -z --index-info >/dev/null; }}; "#,
            r#"seed_index "$@" || exit 125; "#,
            r#"p=$operand; parent=${{p%/*}}; test -n "$parent" || parent=/; "#,
            r#"while test ! -e "$parent" && ! test -L "$parent"; do parent=${{parent%/*}}; test -n "$parent" || parent=/; done; "#,
            r#"(cd -P -- "$parent" && test "$(pwd -P)" = "$parent") && "#,
            r#"{{ {{ {absent}; }} || {{ test -f "$p" && ! test -L "$p"; }}; }} || scope_changed; "#,
        ),
        prefix = prefix,
        absent = REMOTE_PATH_ABSENT,
    );
}

fn append_git_file_copy(script: &mut String) {
    use std::fmt::Write as _;
    let _ = write!(script, "remaining={MAX_GIT_INDEX_SNAPSHOT_BYTES}; ");
    let _ = write!(
        script,
        concat!(
            r#"copy_git_file() {{ p=$1; dst=$2; if {absent}; then return; fi; "#,
            r#"id=$({file_id}) || scope_changed; "#,
            r#"(exec 4<"$p" && test "$({file_id})" = "$id" && head -c "$((remaining + 1))" <&4 >"$dst") || scope_changed; "#,
            r#"bytes=$(wc -c <"$dst") && test "$((bytes))" -le "$remaining" && "#,
            r#"touch -r "$p" "$dst" && test "$({file_id})" = "$id" || scope_changed; "#,
            r#"remaining=$((remaining - bytes)); }}; "#,
        ),
        absent = REMOTE_PATH_ABSENT,
        file_id = REMOTE_FILE_ID
    );
}

fn remote_snapshot_policy<'a>(
    script: &mut String,
    pin: &'a PathPin,
    dest: &str,
    fallback: Option<&str>,
) -> Result<&'a str, ExecError> {
    use std::fmt::Write as _;
    script.push_str("p=$1; shift; ");
    match pin {
        PathPin::FileSnapshot { path, id, sha256 }
            if sha256.len() == 64 && sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) =>
        {
            let (device, inode) = (id.device, id.inode);
            let cap = MAX_PINNED_FILE_BYTES + 1;
            let _ = write!(
                script,
                r#"test "$({REMOTE_FILE_ID})" = "{device}:{inode}" && (exec 3<"$p" && test "$({REMOTE_FILE_ID})" = "{device}:{inode}" && head -c {cap} <&3 >"{dest}") && test "$({REMOTE_FILE_ID})" = "{device}:{inode}" || scope_changed; bytes=$(wc -c <"{dest}") && test "$((bytes))" -lt {cap} || scope_changed; digest=$({{ if command -v sha256sum >/dev/null; then sha256sum; elif command -v shasum >/dev/null; then shasum -a 256; else sha256 -q; fi; }} <"{dest}" 2>/dev/null) && test "${{digest%% *}}" = "{sha256}" && chmod 444 "{dest}" || scope_changed; "#
            );
            Ok(path)
        }
        PathPin::Absent { path } => {
            let _ = write!(script, "{{ {REMOTE_PATH_ABSENT}; }} || scope_changed; ");
            if let Some(fallback) = fallback {
                let _ = write!(
                    script,
                    r#"printf '%s\n' '{fallback}' >"{dest}" && chmod 444 "{dest}" || exit 125; "#
                );
            }
            Ok(path)
        }
        _ => Err(pin_changed()),
    }
}

impl HostFolders for SshHosts {
    fn family_live<'a>(
        &'a self,
        host: &'a HostRef,
    ) -> BoxFuture<'a, Result<OsFamily, FolderProblem>> {
        Box::pin(async move {
            let discover = async {
                let (id, connection) = self
                    .connection_with(host, true)
                    .await
                    .map_err(FolderProblem::Unreachable)?;
                self.family_of(&id, &connection, OpenClass::Regular)
                    .await
                    .map_err(FolderProblem::Unreachable)
            };
            tokio::time::timeout(PROBE_TIMEOUT, discover)
                .await
                .unwrap_or_else(|_| Err(FolderProblem::Unreachable("did not answer".to_owned())))
        })
    }

    fn family<'a>(&'a self, host: &'a HostRef) -> BoxFuture<'a, Result<OsFamily, FolderProblem>> {
        Box::pin(async move {
            let discover = async {
                let (id, connection) = self
                    .open_connection(host)
                    .await
                    .map_err(FolderProblem::Unreachable)?;
                self.family_of(&id, &connection, OpenClass::Regular)
                    .await
                    .map_err(FolderProblem::Unreachable)
            };
            tokio::time::timeout(PROBE_TIMEOUT, discover)
                .await
                .unwrap_or(Err(FolderProblem::TimedOut))
        })
    }

    fn probe<'a>(
        &'a self,
        host: &'a HostRef,
        path: &'a HostPath,
    ) -> BoxFuture<'a, Result<(), FolderProblem>> {
        Box::pin(async move {
            tokio::time::timeout(PROBE_TIMEOUT, self.check(host, path))
                .await
                .unwrap_or(Err(FolderProblem::TimedOut))
        })
    }

    fn home<'a>(&'a self, host: &'a HostRef) -> BoxFuture<'a, Result<HostPath, FolderProblem>> {
        Box::pin(async move {
            tokio::time::timeout(PROBE_TIMEOUT, self.home_of(host))
                .await
                .unwrap_or(Err(FolderProblem::TimedOut))
        })
    }

    fn list<'a>(
        &'a self,
        host: &'a HostRef,
        path: &'a HostPath,
    ) -> BoxFuture<'a, Result<FolderScan, FolderProblem>> {
        Box::pin(async move {
            tokio::time::timeout(PROBE_TIMEOUT, self.list_of(host, path))
                .await
                .unwrap_or(Err(FolderProblem::TimedOut))
        })
    }
}

/// Sends This computer to `local` and a saved host to `saved`.
pub struct Routed<L, S> {
    pub local: Arc<L>,
    pub saved: Arc<S>,
}

impl<L, S> std::fmt::Debug for Routed<L, S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Routed").finish_non_exhaustive()
    }
}

impl<L: HostExec, S: HostExec> HostExec for Routed<L, S> {
    fn run<'a>(
        &'a self,
        host: &'a HostRef,
        request: ExecRequest,
    ) -> BoxFuture<'a, Result<ExecOutput, ExecError>> {
        match host {
            HostRef::Local => self.local.run(host, request),
            HostRef::Saved(_) => self.saved.run(host, request),
        }
    }

    fn bind<'a>(
        &'a self,
        host: &'a HostRef,
        live_only: bool,
    ) -> BoxFuture<'a, Result<Arc<dyn BoundHostExec>, ExecError>> {
        match host {
            HostRef::Local => self.local.bind(host, live_only),
            HostRef::Saved(_) => self.saved.bind(host, live_only),
        }
    }

    fn is_live<'a>(&'a self, host: &'a HostRef) -> BoxFuture<'a, Result<bool, ExecError>> {
        match host {
            HostRef::Local => self.local.is_live(host),
            HostRef::Saved(_) => self.saved.is_live(host),
        }
    }

    fn run_streaming<'a>(
        &'a self,
        host: &'a HostRef,
        request: ExecRequest,
        sink: crate::ports::ExecSink<'a>,
    ) -> BoxFuture<'a, Result<ExecOutput, ExecError>> {
        match host {
            HostRef::Local => self.local.run_streaming(host, request, sink),
            HostRef::Saved(_) => self.saved.run_streaming(host, request, sink),
        }
    }

    fn run_stoppable<'a>(
        &'a self,
        host: &'a HostRef,
        request: ExecRequest,
        sink: crate::ports::ExecSink<'a>,
        stop: crate::ports::StopSignal,
        escalate: bool,
        dispatch: crate::ports::Dispatch,
    ) -> BoxFuture<'a, Result<crate::ports::Run, ExecError>> {
        match host {
            HostRef::Local => self
                .local
                .run_stoppable(host, request, sink, stop, escalate, dispatch),
            HostRef::Saved(_) => self
                .saved
                .run_stoppable(host, request, sink, stop, escalate, dispatch),
        }
    }
}

impl<L: HostFolders, S: HostFolders> HostFolders for Routed<L, S> {
    fn family_live<'a>(
        &'a self,
        host: &'a HostRef,
    ) -> BoxFuture<'a, Result<OsFamily, FolderProblem>> {
        match host {
            HostRef::Local => self.local.family_live(host),
            HostRef::Saved(_) => self.saved.family_live(host),
        }
    }
    fn family<'a>(&'a self, host: &'a HostRef) -> BoxFuture<'a, Result<OsFamily, FolderProblem>> {
        match host {
            HostRef::Local => self.local.family(host),
            HostRef::Saved(_) => self.saved.family(host),
        }
    }

    fn probe<'a>(
        &'a self,
        host: &'a HostRef,
        path: &'a HostPath,
    ) -> BoxFuture<'a, Result<(), FolderProblem>> {
        match host {
            HostRef::Local => self.local.probe(host, path),
            HostRef::Saved(_) => self.saved.probe(host, path),
        }
    }

    fn home<'a>(&'a self, host: &'a HostRef) -> BoxFuture<'a, Result<HostPath, FolderProblem>> {
        match host {
            HostRef::Local => self.local.home(host),
            HostRef::Saved(_) => self.saved.home(host),
        }
    }

    fn list<'a>(
        &'a self,
        host: &'a HostRef,
        path: &'a HostPath,
    ) -> BoxFuture<'a, Result<FolderScan, FolderProblem>> {
        match host {
            HostRef::Local => self.local.list(host, path),
            HostRef::Saved(_) => self.saved.list(host, path),
        }
    }
}

#[cfg(test)]
mod tests;

mod helper;
pub(crate) mod herdr_cli;
mod herdr_scan;
mod journal_scan;
mod tmux_scan;
pub(crate) use herdr_cli::{
    GATE_GO, HerdrAction, HerdrReply, HerdrRescan, HerdrStatus, SCREEN_WAITS, ScreenRead,
    herdr_attach_command, read_gate,
};
pub use tmux_scan::PlainStaging;
pub(crate) use tmux_scan::{AgentLink, AgentMarks};
pub(crate) use tmux_scan::{
    Attach, Guarded, attach_acknowledgement, attach_refusal, attach_start, check_create_request,
    client_tty_ok, verified_tmux_attach,
};
#[cfg(test)]
pub(crate) use tmux_scan::{FORMAT_PROCESS, LAUNCH_WRAPPER, agent_error};
pub(crate) use tmux_scan::{ServerVersion, read_server_version, server_version_request};

// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Supervision of a saved SSH host's shared transport.

use std::collections::HashMap;
use std::collections::hash_map::RandomState;
use std::future::{Future, pending, poll_fn};
use std::hash::BuildHasher as _;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::Poll;
use std::time::Duration;

use tauminus_domain::HostId;
use tauminus_domain::reconnect::{Failure, Ladder, Retry};
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio::time::{Instant, sleep, timeout};

use crate::connections::{BackgroundLoginError, Connections, Login};
use crate::ports::{BoxFuture, Clock as _, ConnectError, Prompter, SshConnection, SystemClock};

const FIRST_DATA: Duration = Duration::from_secs(60);
const SILENCE: Duration = Duration::from_secs(5);
const ANSWER: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkStatus {
    Idle,
    Connecting,
    Syncing,
    Connected,
    StateUnavailable {
        reason: String,
    },
    Reconnecting {
        attempt: u32,
        retry_at_ms: u64,
    },
    NeedsAttention {
        reason: String,
        retry_at_ms: Option<u64>,
    },
    Unreachable {
        since_ms: u64,
        reason: String,
    },
    Disabled,
}

#[derive(Debug)]
pub struct LinkFailure {
    pub kind: Failure,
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
            reason: error.to_string(),
        }
    }
}

impl From<BackgroundLoginError> for LinkFailure {
    fn from(error: BackgroundLoginError) -> Self {
        match error {
            BackgroundLoginError::Connect(error) => error.into(),
            BackgroundLoginError::PromptRequired => Self {
                kind: Failure::SignInRequired,
                reason: error.to_string(),
            },
        }
    }
}

/// The composition edge checks saved SSH protocol, current configuration,
/// credentials and authorization for every dial. Revisions invalidate
/// attempts and snapshots taken against older input.
pub trait LinkSource: Send + Sync + 'static {
    fn revisions(&self) -> watch::Receiver<u64>;

    /// Additional even revisions guard credentials and permission. Odd
    /// values mean an edit is still in progress.
    fn authorization_revisions(&self) -> Vec<watch::Receiver<u64>> {
        Vec::new()
    }
    fn login<'a>(&'a self, host: &'a HostId) -> BoxFuture<'a, Result<Login, LinkFailure>>;

    /// Reads and publishes fresh remote state over `connection`. An
    /// unavailable source returns its reason. This operation is read-only
    /// on the host and never replays earlier calls.
    fn refresh<'a>(
        &'a self,
        host: &'a HostId,
        connection: &'a dyn SshConnection,
    ) -> BoxFuture<'a, Result<(), String>>;
}

pub(crate) struct AuthorizationEdit<'a>(&'a watch::Sender<u64>);

impl<'a> AuthorizationEdit<'a> {
    pub(crate) fn begin(revision: &'a watch::Sender<u64>) -> Self {
        revision.send_modify(|value| *value = value.wrapping_add(1));
        Self(revision)
    }
}

impl Drop for AuthorizationEdit<'_> {
    fn drop(&mut self) {
        self.0.send_modify(|value| *value = value.wrapping_add(1));
    }
}

enum Command {
    Reconnect(Arc<dyn Prompter>),
    Cancel,
    Disable(bool),
}

struct Control {
    command: Command,
    handled: oneshot::Sender<()>,
}

struct Link {
    commands: mpsc::Sender<Control>,
    wake: Arc<Notify>,
    status: watch::Receiver<LinkStatus>,
    active: Arc<Mutex<bool>>,
    worker: tokio::task::JoinHandle<()>,
}

impl Drop for Link {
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
        }
    }

    pub fn status(&self, host: &HostId) -> watch::Receiver<LinkStatus> {
        self.entry(host, |link| link.status.clone())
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
        for link in links.values() {
            link.wake.notify_one();
        }
    }

    /// Retires a deleted host's worker and shared registry entry. Existing
    /// consumers keep their leases until their own operations end.
    pub fn remove(&self, host: &HostId) {
        let mut links = self.links.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(link) = links.remove(host) {
            // Serialize retirement with the worker's disconnect and mode
            // updates before allowing a replacement under the same ID.
            *link.active.lock().unwrap_or_else(PoisonError::into_inner) = false;
        }
        self.connections.retire_host(host);
    }

    fn command(&self, host: &HostId, command: Command) -> impl Future<Output = bool> + use<> {
        let commands = self.entry(host, |link| link.commands.clone());
        async move {
            let (handled, applied) = oneshot::channel();
            commands.send(Control { command, handled }).await.is_ok() && applied.await.is_ok()
        }
    }

    fn entry<T>(&self, host: &HostId, get: impl FnOnce(&Link) -> T) -> T {
        let mut links = self.links.lock().unwrap_or_else(PoisonError::into_inner);
        let link = links.entry(host.clone()).or_insert_with(|| {
            let (commands, receiver) = mpsc::channel(8);
            let (status, subscribed) = watch::channel(LinkStatus::Idle);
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
                started: Instant::now(),
                random: RandomState::new(),
                last_error: None,
            };
            let active = Arc::new(Mutex::new(true));
            let worker = tokio::spawn(worker.run(receiver, Arc::clone(&wake), Arc::clone(&active)));
            Link {
                commands,
                wake,
                status: subscribed,
                active,
                worker,
            }
        });
        get(link)
    }
}

enum Progress {
    Dialed(Result<Arc<dyn SshConnection>, LinkFailure>),
    Refreshed(Result<(), String>),
    Rechecked(Result<bool, LinkFailure>),
    Retry,
}

struct Worker {
    host: HostId,
    connections: Arc<Connections>,
    source: Arc<dyn LinkSource>,
    status: watch::Sender<LinkStatus>,
    work: BoxFuture<'static, Progress>,
    heartbeat: BoxFuture<'static, ()>,
    lease: Option<Arc<dyn SshConnection>>,
    probe: Arc<Notify>,
    ladder: Ladder,
    started: Instant,
    random: RandomState,
    last_error: Option<(u64, String)>,
}

impl Worker {
    async fn run(
        mut self,
        mut commands: mpsc::Receiver<Control>,
        wake: Arc<Notify>,
        active: Arc<Mutex<bool>>,
    ) {
        let mut revisions = self.source.revisions();
        loop {
            tokio::select! {
                biased;
                command = commands.recv() => match command {
                    Some(Control { command, handled }) => {
                        let active = active.lock().unwrap_or_else(PoisonError::into_inner);
                        if !*active { break; }
                        self.control(command, &revisions);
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
                    if let Some(lease) = &self.lease {
                        self.recheck(Arc::clone(lease));
                    } else if connecting {
                        self.begin(None, &revisions);
                    }
                },
                () = wake.notified() => {
                    let retry = matches!(*self.status.borrow(), LinkStatus::Reconnecting { .. });
                    if self.lease.is_some() {
                        self.probe.notify_one();
                    } else if retry {
                        self.begin(None, &revisions);
                    }
                },
                () = &mut self.heartbeat => {
                    let active = active.lock().unwrap_or_else(PoisonError::into_inner);
                    if !*active { break; }
                    self.stop(true);
                    self.failed(LinkFailure {
                        kind: Failure::Passing,
                        reason: "The SSH link stopped answering".into(),
                    });
                },
                progress = &mut self.work => match progress {
                    Progress::Dialed(Ok(lease)) => self.refresh(lease),
                    Progress::Dialed(Err(error)) => self.failed(error),
                    Progress::Refreshed(result) => {
                        self.work = Box::pin(pending());
                        self.status.send_replace(match result {
                            Ok(()) => LinkStatus::Connected,
                            Err(reason) => LinkStatus::StateUnavailable { reason },
                        });
                    },
                    Progress::Rechecked(Ok(true)) => {
                        let syncing = matches!(*self.status.borrow(), LinkStatus::Syncing);
                        self.work = Box::pin(pending());
                        if syncing && let Some(lease) = &self.lease {
                            self.refresh_state(Arc::clone(lease));
                        }
                    },
                    Progress::Rechecked(Ok(false)) | Progress::Retry => self.begin(None, &revisions),
                    Progress::Rechecked(Err(error)) => {
                        self.stop(false);
                        self.failed(error);
                    },
                },
            }
        }
    }

    fn control(&mut self, command: Command, revisions: &watch::Receiver<u64>) {
        let status = self.status.borrow().clone();
        match command {
            Command::Reconnect(prompter) if status != LinkStatus::Disabled => {
                self.begin(Some(prompter), revisions);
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

    fn begin(&mut self, prompter: Option<Arc<dyn Prompter>>, revisions: &watch::Receiver<u64>) {
        self.stop(false);
        self.status.send_replace(LinkStatus::Connecting);
        let source = Arc::clone(&self.source);
        let connections = Arc::clone(&self.connections);
        let host = self.host.clone();
        let revisions = revisions.clone();
        let revision = *revisions.borrow();
        let interactive = prompter.is_some();
        self.work = Box::pin(async move {
            let attempt = dial(
                &connections,
                source.as_ref(),
                &host,
                prompter,
                &revisions,
                revision,
            );
            let result = if interactive {
                attempt.await
            } else {
                timeout(FIRST_DATA, attempt).await.unwrap_or_else(|_| {
                    Err(LinkFailure {
                        kind: Failure::Passing,
                        reason: "The SSH link did not answer within 60 seconds".into(),
                    })
                })
            };
            Progress::Dialed(result)
        });
    }

    fn refresh(&mut self, lease: Arc<dyn SshConnection>) {
        if lease.link().is_none() {
            self.failed(LinkFailure {
                kind: Failure::UnsupportedPlatform,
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

    fn recheck(&mut self, lease: Arc<dyn SshConnection>) {
        let source = Arc::clone(&self.source);
        let connections = Arc::clone(&self.connections);
        let host = self.host.clone();
        self.work = Box::pin(async move {
            Progress::Rechecked(source.login(&host).await.map(|login| {
                connections
                    .live(&login)
                    .is_some_and(|current| Arc::ptr_eq(&lease, &current))
            }))
        });
    }

    fn refresh_state(&mut self, lease: Arc<dyn SshConnection>) {
        self.status.send_replace(LinkStatus::Syncing);
        let source = Arc::clone(&self.source);
        let host = self.host.clone();
        self.work = Box::pin(async move {
            Progress::Refreshed(
                timeout(FIRST_DATA, source.refresh(&host, lease.as_ref()))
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
        let since = self.last_error.as_ref().map_or(wall, |(since, _)| *since);
        self.last_error = Some((since, reason.clone()));
        let (status, retry) = match self.ladder.failed(now, error.kind, jitter) {
            Retry::Reconnecting { attempt, at_ms } => (
                LinkStatus::Reconnecting {
                    attempt,
                    retry_at_ms: wall.saturating_add(at_ms - now),
                },
                Some(at_ms),
            ),
            Retry::NeedsAttention { at_ms } => (
                LinkStatus::NeedsAttention {
                    reason,
                    retry_at_ms: at_ms.map(|at| wall.saturating_add(at - now)),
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
        let (since_ms, reason) = self
            .last_error
            .clone()
            .unwrap_or_else(|| (SystemClock.unix_ms(), fallback));
        self.status
            .send_replace(LinkStatus::Unreachable { since_ms, reason });
    }
}

async fn dial(
    connections: &Connections,
    source: &dyn LinkSource,
    host: &HostId,
    prompter: Option<Arc<dyn Prompter>>,
    revisions: &watch::Receiver<u64>,
    revision: u64,
) -> Result<Arc<dyn SshConnection>, LinkFailure> {
    let gate = connections.gate(host);
    let _one_login = gate.dialing.lock().await;
    let admitted = *gate.mode.borrow();
    if !admitted.is_multiple_of(2) {
        return Err(ConnectError::HostDisabled.into());
    }
    let authorization: Vec<_> = source
        .authorization_revisions()
        .into_iter()
        .map(|changes| {
            let initial = *changes.borrow();
            (changes, initial)
        })
        .collect();
    let authorization_guards = || {
        authorization
            .iter()
            .map(|(source, initial)| {
                let guard = source.borrow();
                (*guard == *initial && guard.is_multiple_of(2)).then_some(guard)
            })
            .collect::<Option<Vec<_>>>()
    };
    let login = source.login(host).await?.supervised();
    let changed = || LinkFailure {
        kind: Failure::Passing,
        reason: "Host configuration changed during sign-in".into(),
    };
    {
        let revision_guard = revisions.borrow();
        let authorization_guard = authorization_guards();
        let mode = gate.mode.borrow();
        if *revision_guard != revision || authorization_guard.is_none() || *mode != admitted {
            return Err(changed());
        }
        if let Some(lease) = connections.live(&login) {
            return Ok(lease);
        }
    }
    let mut watched = authorization.clone();
    watched.push((revisions.clone(), revision));
    watched.push((gate.mode.subscribe(), admitted));
    let attempt = async {
        match prompter {
            Some(prompter) => connections
                .connect(&login, prompter, Arc::clone(&login.credentials))
                .await
                .map_err(LinkFailure::from),
            None => connections
                .connect_background(&login)
                .await
                .map_err(LinkFailure::from),
        }
    };
    tokio::pin!(attempt);
    let lease = tokio::select! {
        biased;
        () = revision_changed(&watched) => return Err(changed()),
        result = poll_fn(|cx| {
            // An edit may begin between polls. Hold the revisions while
            // the connector initiates effects and release them on Pending.
            let revision_guard = revisions.borrow();
            let authorization_guard = authorization_guards();
            let mode = gate.mode.borrow();
            if *revision_guard != revision || authorization_guard.is_none() || *mode != admitted {
                return Poll::Ready(Err(changed()));
            }
            attempt.as_mut().poll(cx)
        }) => result?,
    };
    let checked = source.login(host).await;
    let same = checked.as_ref().is_ok_and(|rechecked| {
        login.identity == rechecked.identity
            && login.target == rechecked.target
            && login.credentials.same_sign_in(&rechecked.credentials)
    });
    let revision_guard = revisions.borrow();
    let authorization_guard = authorization_guards();
    if !same || *revision_guard != revision || authorization_guard.is_none() {
        if let Some(link) = lease.link() {
            link.disconnect();
        }
        return Err(checked.err().unwrap_or_else(changed));
    }
    connections.offer(&login, &lease, admitted)?;
    Ok(lease)
}

async fn revision_changed(watched: &[(watch::Receiver<u64>, u64)]) {
    let mut waits: Vec<_> = watched
        .iter()
        .cloned()
        .map(|(mut source, initial)| {
            Box::pin(async move {
                let _ = source.wait_for(|revision| *revision != initial).await;
            })
        })
        .collect();
    poll_fn(|cx| {
        if waits
            .iter_mut()
            .any(|wait| wait.as_mut().poll(cx).is_ready())
        {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;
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

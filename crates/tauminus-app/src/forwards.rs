// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Starts, applies and stops saved forwarding rules, and knows which run.
//!
//! Three facts are kept apart (ADR 0010). The saved rule lives in
//! `hosts.json`. The tunnel is the entry here: stopped (no entry),
//! starting, running, or failed with a cause. The service is what the last
//! probe of the destination found, and it resets to "not checked" whenever
//! the tunnel is not running.
//!
//! A start marks the rule starting before it logs in, so a second start
//! waits its turn by being refused, and a stop during the login wins: the
//! start finds its mark gone and drops what it made.
//!
//! A caller takes a [`Ticket`] before it reads the rule it will start. A
//! stop of that rule, or of its host, after the ticket was taken voids
//! it, even when nothing ran yet: so a rule read just before an edit
//! removed or changed it never starts as it was.
//!
//! A running tunnel holds the rule it started with. Editing the saved
//! rule changes nothing until [`Forwards::apply`], which is also the
//! restart of a rule with nothing pending.
//!
//! Shared state: the table of entries, the stop counters and each entry's
//! probe bookkeeping sit behind one `std::sync::Mutex` in [`Shared`]. It
//! is never held across an `.await`, so a login, a probe or a port lookup
//! never blocks `list` or `stop`.

use std::collections::{HashMap, HashSet};
use std::fmt::{self, Write as _};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tauminus_domain::{
    Bind, BindAddress, Forward, ForwardId, ForwardKind, ForwardRule, HostId, IdentityId, Label,
    PortConflict, PortOwner, ServiceState, SshTarget, clean_text, suggest_port,
};
use thiserror::Error;
use tokio::time::Instant;

use crate::connections::{Connections, LiveKey, Login};
use crate::ports::{
    BoxFuture, Clock, ConnectError, ForwardHandle, ForwardStatus, LocalPorts, Prompter,
    SystemClock, TunnelError,
};

#[derive(Debug, Error)]
pub enum StartError {
    #[error(transparent)]
    Connect(#[from] ConnectError),
    #[error(transparent)]
    Tunnel(TunnelError),
    /// The port is taken: who holds it, when known, and a free one nearby.
    #[error("{}", describe_conflict(.0))]
    PortInUse(PortConflict),
    /// This account may not listen at that address.
    #[error("no permission to listen on {0}")]
    BindPermission(String),
    /// The server would not listen for a remote rule.
    #[error("the server refused to listen on {0}")]
    ServerRefused(String),
    #[error("this rule is already starting")]
    Busy,
    #[error("the rule was stopped while it started")]
    Stopped,
}

impl StartError {
    fn failure(&self) -> Failure {
        match self {
            Self::PortInUse(conflict) => Failure::PortInUse(conflict.clone()),
            Self::BindPermission(address) => Failure::BindPermission(address.clone()),
            Self::ServerRefused(address) => Failure::ServerRefused(address.clone()),
            other => Failure::other(&other.to_string()),
        }
    }
}

/// Why a rule is not running, kept until its next start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// Another listener holds the port.
    PortInUse(PortConflict),
    /// No permission to bind here.
    BindPermission(String),
    /// The server refused the remote listener.
    ServerRefused(String),
    /// Anything else: the connection, a login that failed, a link that
    /// dropped.
    Other(String),
}

impl Failure {
    /// A cause with control and invisible characters removed, since it may
    /// come from the network or a process.
    pub fn other(reason: &str) -> Self {
        Self::Other(clean_text(reason, usize::MAX))
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PortInUse(conflict) => f.write_str(&describe_conflict(conflict)),
            Self::BindPermission(address) => write!(f, "no permission to listen on {address}"),
            Self::ServerRefused(address) => {
                write!(f, "the server refused to listen on {address}")
            }
            Self::Other(reason) => f.write_str(reason),
        }
    }
}

fn address_text(address: BindAddress) -> String {
    match address {
        BindAddress::Loopback => "loopback".to_owned(),
        BindAddress::Any => "every interface".to_owned(),
        BindAddress::Ip(ip) => ip.to_string(),
    }
}

/// The text of a busy port: the owner reads `unknown` when the OS did not
/// say.
fn describe_conflict(conflict: &PortConflict) -> String {
    let owner = match &conflict.owner {
        PortOwner::Unknown => "unknown".to_owned(),
        PortOwner::Process(name) => name.as_str().to_owned(),
        PortOwner::Rule { host, label } => format!(
            "rule {} on host {host}",
            clean_text(label.as_str(), usize::MAX)
        ),
    };
    let mut text = format!(
        "port {} on {} is in use (held by: {owner})",
        conflict.port,
        address_text(conflict.address)
    );
    if let Some(port) = conflict.suggestion {
        let _ = write!(text, "; port {port} is free");
    }
    text
}

/// How long a restart waits for the old listener to let go of its port.
const RELEASE: Duration = Duration::from_secs(2);
/// One service probe, from start to answer.
const PROBE_LIMIT: Duration = Duration::from_secs(5);
/// Probes a user or a preview asks for come at most this often per rule.
const PROBE_FLOOR: Duration = Duration::from_secs(2);
/// The owner lookup of one conflict.
const LOOKUP_LIMIT: Duration = Duration::from_secs(2);
/// A probe's cause is cut to this many characters.
const CAUSE_LIMIT: usize = 200;

/// Where a rule stands as a tunnel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Logging in or binding.
    Starting,
    Active,
    /// It could not start, or ended on its own. Stopped is the absence of
    /// a state.
    Failed,
}

/// What the view shows for one rule that ran since the app started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleState {
    pub host: HostId,
    pub rule: ForwardId,
    /// The port listening, while it runs.
    pub port: Option<u16>,
    /// This running listener still holds an authorized, open SSH transport.
    pub transport_connected: bool,
    /// Logging in or binding now.
    pub starting: bool,
    pub phase: Phase,
    pub status: ForwardStatus,
    /// Why it is not running, or why the last Apply could not start the
    /// new listener, which leaves the old one running.
    pub failure: Option<Failure>,
    /// What the destination did when last asked. Not part of the phase.
    pub service: ServiceState,
    /// The rule as it runs: the saved rule differs from it while an edit
    /// waits for Apply.
    pub running: Option<Forward>,
    /// An Apply is under way.
    pub applying: bool,
}

enum Entry {
    /// Logging in or binding; `start` is the attempt's number.
    Starting {
        start: u64,
    },
    Running(Box<Running>),
    /// It could not start; the reason is shown until the next try.
    Failed(Failure),
}

/// What a rule runs and where: an edit of the rule or of its host may
/// change either, and the next start then starts it again.
struct Running {
    opened: Opened,
    forward: Forward,
    /// The rule's name, for a conflict that names it. Follows an edit at
    /// once, since a name changes no traffic.
    label: Label,
    target: SshTarget,
    identity: Option<IdentityId>,
    /// Tells this run from the next one of the same rule.
    generation: u64,
    service: ServiceState,
    /// A probe is in flight.
    /// The attempt number of an Apply under way.
    applying: Option<u64>,
    /// Why the last Apply failed to start its new listener.
    apply_failure: Option<Failure>,
}

/// The exact SSH connection used to open the listener and its original authorization.
struct Opened {
    listener: ForwardHandle,
    transport: std::sync::Weak<dyn crate::ports::SshConnection>,
    login: Box<LiveKey>,
    epoch: u64,
}

impl Opened {
    /// A passive read of this listener's SSH connection, even before its close reaches the listener.
    fn connected(
        &self,
        connections: &Connections,
        reviewed: &[tokio::sync::watch::Receiver<u64>],
    ) -> bool {
        let current = self.login.for_status(reviewed);
        connections.check_authorized(&current, self.epoch).is_ok()
            && self.transport.upgrade().is_some_and(|ssh| ssh.is_open())
    }
}

impl Running {
    fn new(opened: Opened, rule: &ForwardRule, login: &Login, generation: u64) -> Self {
        Self {
            opened,
            forward: rule.forward.clone(),
            label: rule.label.clone(),
            target: login.target.clone(),
            identity: login.identity.clone(),
            generation,
            service: initial_service(&rule.forward),
            applying: None,
            apply_failure: None,
        }
    }
}

type Key = (HostId, ForwardId);

#[derive(Default)]
struct Table {
    entries: HashMap<Key, Entry>,
    next: u64,
    /// Bumped by each stop of a rule, and of a host. Absent is 0.
    rule_stops: HashMap<Key, u64>,
    host_stops: HashMap<HostId, u64>,
    /// Rules with a probe in flight. Kept per rule, not per run, so an
    /// Apply that replaces the run cannot start a second probe beside the
    /// first.
    probing: HashSet<Key>,
    /// When each rule was last probed, for the 2 s floor.
    last_probes: HashMap<Key, Instant>,
}

/// The host's stop count when a caller resolved it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostMark(u64);

/// What a caller knew when it read a rule; see the module docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ticket {
    host: u64,
    rule: u64,
}

impl Table {
    fn ticket(&self, key: &Key) -> Ticket {
        Ticket {
            host: self.host_stops.get(&key.0).copied().unwrap_or(0),
            rule: self.rule_stops.get(key).copied().unwrap_or(0),
        }
    }

    fn number(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    /// The listeners of the rules running now on this machine, other than
    /// `except`, with who holds each. O(n).
    fn held(&self, except: &Key) -> Vec<(Bind, HostId, Label)> {
        self.entries
            .iter()
            .filter(|(key, _)| *key != except)
            .filter_map(|((host, _), entry)| match entry {
                // A remote rule's port is on the server, not on this machine.
                Entry::Running(r)
                    if r.opened.listener.status().ended.is_none()
                        && r.forward.kind() != ForwardKind::Remote =>
                {
                    let bind = Bind {
                        address: r.forward.bind().address,
                        port: r.opened.listener.port(),
                    };
                    Some((bind, host.clone(), r.label.clone()))
                }
                _ => None,
            })
            .collect()
    }
}

struct Shared {
    table: Mutex<Table>,
    ports: Arc<dyn LocalPorts>,
    clock: Arc<dyn Clock>,
    /// Woken when a probe ends, for a run that had to wait for the probe
    /// of the run before it.
    idle: tokio::sync::Notify,
}

impl Shared {
    fn lock(&self) -> std::sync::MutexGuard<'_, Table> {
        self.table.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// One probe of the rule's destination, unless one is in flight, the
    /// rule is not running, or (with `floor`) the last probe was under
    /// [`PROBE_FLOOR`] ago. Then the answer already held is returned.
    /// `generation` ties a probe to the run that asked for it. Costs one
    /// channel open, or one connect, and nothing else.
    async fn probe(
        self: &Arc<Self>,
        key: &Key,
        generation: Option<u64>,
        floor: bool,
    ) -> Result<ServiceState, CheckError> {
        let job = {
            let mut table = self.lock();
            let in_flight = table.probing.contains(key);
            let last = table.last_probes.get(key).copied();
            let Some(Entry::Running(run)) = table.entries.get_mut(key) else {
                return Err(CheckError::NotRunning);
            };
            if generation.is_some_and(|g| g != run.generation)
                || run.opened.listener.status().ended.is_some()
            {
                return Err(CheckError::NotRunning);
            }
            let Some(destination) = run.forward.destination().cloned() else {
                run.service = ServiceState::NotApplicable;
                return Ok(run.service.clone());
            };
            let now = Instant::now();
            let too_soon = floor && last.is_some_and(|last| now.duration_since(last) < PROBE_FLOOR);
            if in_flight || too_soon {
                return Ok(run.service.clone());
            }
            let job = Job {
                generation: run.generation,
                kind: run.forward.kind(),
                destination,
                probe: run.opened.listener.probe(),
            };
            table.probing.insert(key.clone());
            table.last_probes.insert(key.clone(), now);
            job
        };
        let _busy = Busy {
            shared: Arc::clone(self),
            key: key.clone(),
        };
        let asked = tokio::time::timeout(PROBE_LIMIT, async {
            match job.kind {
                ForwardKind::Local => match &job.probe {
                    Some(probe) => probe.run().await,
                    None => Err("this connection cannot open a channel".to_owned()),
                },
                _ => self.ports.connect(&job.destination).await,
            }
        })
        .await;
        let at = self.clock.unix_ms();
        let state = match asked {
            Ok(Ok(())) => ServiceState::Answering { at },
            Ok(Err(cause)) => ServiceState::NotResponding {
                cause: clean_text(&cause, CAUSE_LIMIT),
                at,
            },
            Err(_) => ServiceState::NotResponding {
                cause: format!("no answer in {} s", PROBE_LIMIT.as_secs()),
                at,
            },
        };
        match self.lock().entries.get_mut(key) {
            Some(Entry::Running(run)) if run.generation == job.generation => {
                run.service = state.clone();
                Ok(state)
            }
            _ => Err(CheckError::NotRunning),
        }
    }
}

struct Job {
    generation: u64,
    kind: ForwardKind,
    destination: tauminus_domain::Destination,
    probe: Option<crate::ports::ServiceProbe>,
}

/// Clears a probe's in-flight mark when the probe ends or is dropped.
struct Busy {
    shared: Arc<Shared>,
    key: Key,
}

impl Drop for Busy {
    fn drop(&mut self) {
        self.shared.lock().probing.remove(&self.key);
        self.shared.idle.notify_waiters();
    }
}

/// Why a check did not run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum CheckError {
    #[error("the tunnel is not running")]
    NotRunning,
}

/// What a preview of a running local rule is built from.
#[derive(Debug)]
pub struct PreviewSource {
    pub starter: crate::preview::PreviewStarter,
    pub destination: tauminus_domain::Destination,
}

/// Why a rule has no preview source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum PreviewSourceError {
    /// Stopped, starting, failed, or its connection ended.
    #[error("the tunnel is not running")]
    NotRunning,
    /// A remote or dynamic rule.
    #[error("only a local rule has a preview")]
    NotLocal,
}

/// The rules of a host as saved now, read again before each start.
pub trait RuleSource: Send + Sync {
    /// The host's rules, or `None` to stop starting any more of them: the
    /// host is gone, or a sync changed what a connect acts on.
    fn rules(&self) -> BoxFuture<'_, Option<Vec<ForwardRule>>>;
}

pub struct Forwards {
    connections: Arc<Connections>,
    shared: Arc<Shared>,
}

impl fmt::Debug for Forwards {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Forwards").finish_non_exhaustive()
    }
}

/// How an Apply that listens first ended.
enum Swap {
    /// The rule was stopped meanwhile: what the attempt made is dropped.
    Gone(Option<Opened>),
    /// The new listener could not start; the old one still runs.
    Kept(StartError),
    /// The new listener runs; the old one, if any, is to stop.
    Done {
        old: Option<Box<Running>>,
        port: u16,
        generation: u64,
    },
}

/// What an Apply does.
enum Plan {
    /// Start the new listener beside the old one, then stop the old.
    Replace(u64),
    /// Stop the old one, if any, then start.
    Launch(u64, Launch),
}

/// How a start treats what ran before it.
enum Launch {
    /// A first start, or one over a rule that ended or failed.
    Fresh,
    /// A restart on the same bind: let go first, then listen again.
    InPlace(Box<Running>),
}

impl Forwards {
    pub fn new(connections: Arc<Connections>, ports: Arc<dyn LocalPorts>) -> Self {
        Self::with_clock(connections, ports, Arc::new(SystemClock))
    }

    pub fn with_clock(
        connections: Arc<Connections>,
        ports: Arc<dyn LocalPorts>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            connections,
            shared: Arc::new(Shared {
                table: Mutex::default(),
                ports,
                clock,
                idle: tokio::sync::Notify::new(),
            }),
        }
    }

    /// Take this before reading the rule to start. O(1).
    pub fn ticket(&self, host: &HostId, rule: &ForwardId) -> Ticket {
        self.lock().ticket(&(host.clone(), rule.clone()))
    }

    /// Where the host's stops stand now, for a caller that resolves the
    /// host before it knows which rules to start: a ticket taken later
    /// with [`Forwards::ticket_since`] is void if the host was stopped in
    /// between, as an edit that moved it does. O(1).
    pub fn host_mark(&self, host: &HostId) -> HostMark {
        HostMark(self.lock().host_stops.get(host).copied().unwrap_or(0))
    }

    /// A ticket for `rule` that also requires no stop of the host since
    /// `mark`. O(1).
    pub fn ticket_since(&self, host: &HostId, rule: &ForwardId, mark: HostMark) -> Ticket {
        let mut ticket = self.ticket(host, rule);
        ticket.host = mark.0;
        ticket
    }

    /// Starts `rule` on a connection to `login`'s host, reusing a live one.
    /// A rule already running keeps running, as it runs, and reports its
    /// port: an edit of the saved rule waits for [`Forwards::apply`]. One
    /// that ended, failed, or runs through an older login of its host
    /// starts again.
    pub async fn start(
        &self,
        login: &Login,
        rule: &ForwardRule,
        ticket: Ticket,
        prompter: Arc<dyn Prompter>,
    ) -> Result<u16, StartError> {
        let key = (login.host.clone(), rule.id.clone());
        let (start, launch) = {
            let mut table = self.lock();
            if table.ticket(&key) != ticket {
                return Err(StartError::Stopped);
            }
            match table.entries.get_mut(&key) {
                Some(Entry::Starting { .. }) => return Err(StartError::Busy),
                Some(Entry::Running(running))
                    if running.target == login.target
                        && running.identity == login.identity
                        && running.opened.listener.status().ended.is_none() =>
                {
                    running.label = rule.label.clone();
                    return Ok(running.opened.listener.port());
                }
                _ => {}
            }
            let start = table.number();
            let old = table.entries.insert(key.clone(), Entry::Starting { start });
            let launch = match old {
                Some(Entry::Running(running)) => Launch::InPlace(running),
                _ => Launch::Fresh,
            };
            (start, launch)
        };
        self.launch(login, rule, key, start, launch, prompter).await
    }

    /// Applies the saved `rule` to a running tunnel, and restarts one that
    /// has nothing pending.
    ///
    /// With the bind unchanged, the old listener lets go (up to 2 s)
    /// before the new one binds. With a new bind address or port, the new
    /// listener starts first and the old one stops after it is up; if the
    /// new one cannot start, the old keeps running and the failure is
    /// shown beside it. A rule that is starting refuses it. Not running:
    /// it starts as [`Forwards::start`] does.
    pub async fn apply(
        &self,
        login: &Login,
        rule: &ForwardRule,
        ticket: Ticket,
        prompter: Arc<dyn Prompter>,
    ) -> Result<u16, StartError> {
        let key = (login.host.clone(), rule.id.clone());
        let plan = {
            let mut table = self.lock();
            if table.ticket(&key) != ticket {
                return Err(StartError::Stopped);
            }
            let attempt = table.number();
            // The new listener goes first when it can coexist with the old
            // one: another port, or another specific address on the same
            // port. When the two collide (the same bind, or a wildcard
            // against an address on the same port) the old listener holds
            // what the new one needs, so that path lets go first.
            let replace = match table.entries.get_mut(&key) {
                Some(Entry::Starting { .. }) => return Err(StartError::Busy),
                Some(Entry::Running(run)) if run.applying.is_some() => {
                    return Err(StartError::Busy);
                }
                Some(Entry::Running(run))
                    if run.opened.listener.status().ended.is_none()
                        && !collides(&run.forward, run.opened.listener.port(), &rule.forward) =>
                {
                    run.applying = Some(attempt);
                    run.apply_failure = None;
                    true
                }
                _ => false,
            };
            if replace {
                Plan::Replace(attempt)
            } else {
                let old = table
                    .entries
                    .insert(key.clone(), Entry::Starting { start: attempt });
                Plan::Launch(
                    attempt,
                    match old {
                        Some(Entry::Running(run)) => Launch::InPlace(run),
                        _ => Launch::Fresh,
                    },
                )
            }
        };
        match plan {
            Plan::Replace(attempt) => self.replace(login, rule, key, attempt, prompter).await,
            Plan::Launch(start, launch) => {
                self.launch(login, rule, key, start, launch, prompter).await
            }
        }
    }

    /// The new listener first, then the old one goes. The entry stays
    /// running, marked as applying `attempt`, until the new listener is up.
    async fn replace(
        &self,
        login: &Login,
        rule: &ForwardRule,
        key: Key,
        attempt: u64,
        prompter: Arc<dyn Prompter>,
    ) -> Result<u16, StartError> {
        let started = self.open(login, &rule.forward, &key, prompter).await;
        match self.swap(login, rule, &key, attempt, started) {
            Swap::Gone(leftover) => {
                if let Some(handle) = leftover {
                    handle.listener.stop(RELEASE).await;
                }
                Err(StartError::Stopped)
            }
            Swap::Kept(error) => Err(error),
            Swap::Done {
                old,
                port,
                generation,
            } => {
                if let Some(old) = old {
                    old.opened.listener.stop(RELEASE).await;
                }
                self.probe_when_active(key, generation);
                Ok(port)
            }
        }
    }

    /// The table's side of an Apply that listens first: the new listener
    /// takes the entry if the attempt is still the one marked on it, else
    /// it is handed back to be dropped. Holds the lock, so it never waits.
    fn swap(
        &self,
        login: &Login,
        rule: &ForwardRule,
        key: &Key,
        attempt: u64,
        started: Result<Opened, StartError>,
    ) -> Swap {
        let mut table = self.lock();
        let ours = matches!(
            table.entries.get(key),
            Some(Entry::Running(r)) if r.applying == Some(attempt)
        );
        if !ours {
            return Swap::Gone(started.ok());
        }
        match started {
            Ok(handle) => {
                let port = handle.listener.port();
                let generation = table.number();
                let fresh = Entry::Running(Box::new(Running::new(handle, rule, login, generation)));
                let old = table.entries.insert(key.clone(), fresh);
                Swap::Done {
                    old: match old {
                        Some(Entry::Running(old)) => Some(old),
                        _ => None,
                    },
                    port,
                    generation,
                }
            }
            Err(error) => {
                if let Some(Entry::Running(running)) = table.entries.get_mut(key) {
                    running.applying = None;
                    running.apply_failure = Some(error.failure());
                }
                Swap::Kept(error)
            }
        }
    }

    /// Logs in (or reuses a live connection), starts the listener, and
    /// turns a refusal into the error the view can act on.
    async fn open(
        &self,
        login: &Login,
        forward: &Forward,
        key: &Key,
        prompter: Arc<dyn Prompter>,
    ) -> Result<Opened, StartError> {
        let epoch = self.connections.host_epoch(&login.host);
        let connection = self
            .connections
            .acquire_in_epoch(login, prompter, epoch)
            .await?;
        match connection.start_forward(forward).await {
            Ok(handle) => Ok(Opened {
                listener: handle,
                transport: Arc::downgrade(&connection),
                login: Box::new(LiveKey::of(login)),
                epoch,
            }),
            Err(error) => Err(self.explain(key, forward, error).await),
        }
    }

    /// The start's error, with a busy port's owner and a free port.
    async fn explain(&self, key: &Key, forward: &Forward, error: TunnelError) -> StartError {
        match error {
            // The holder of a remote rule's port is on the server, and port 0
            // takes whatever is free, so neither has a conflict to describe.
            TunnelError::PortInUse { address, .. }
                if forward.bind().port != 0 && forward.kind() != ForwardKind::Remote =>
            {
                // The address that failed, as the adapter names it, decides
                // which rule of this app is to blame.
                let rule = forward.bind();
                let failed = address
                    .parse::<std::net::SocketAddr>()
                    .map_or(rule, |at| Bind {
                        address: BindAddress::Ip(at.ip()),
                        port: at.port(),
                    });
                StartError::PortInUse(self.conflict(key, rule, failed).await)
            }
            TunnelError::BindPermission { address } => StartError::BindPermission(address),
            TunnelError::Denied(address) => StartError::ServerRefused(address),
            other => StartError::Tunnel(other),
        }
    }

    /// Who holds `bind`'s port and where a rule could go instead. One
    /// owner lookup, at most [`tauminus_domain::SUGGESTED_PORTS`] binds,
    /// and one pass over the table: no lookup repeats for a conflict, and
    /// none runs for a start that works.
    async fn conflict(&self, key: &Key, bind: Bind, failed: Bind) -> PortConflict {
        let held = self.lock().held(key);
        // Only a rule whose listener overlaps the address that failed is
        // named: one on another interface is not the cause.
        let holder = held.iter().find(|(at, ..)| at.overlaps(failed));
        let owner = if let Some((_, host, label)) = holder {
            PortOwner::Rule {
                host: host.clone(),
                label: label.clone(),
            }
        } else {
            // The failed address, so a listener on another interface of the
            // same port is not named.
            let asked = std::net::SocketAddr::new(failed.address.local_addresses()[0], failed.port);
            match tokio::time::timeout(
                LOOKUP_LIMIT,
                self.shared.ports.owner(asked.ip(), asked.port()),
            )
            .await
            {
                Ok(Some(name)) => PortOwner::Process(name),
                _ => PortOwner::Unknown,
            }
        };
        // Up to 50 binds: off the async executor.
        let ports = Arc::clone(&self.shared.ports);
        let (address, busy) = (bind.address, bind.port);
        let suggestion = tokio::task::spawn_blocking(move || {
            suggest_port(busy, |port| {
                let wanted = Bind { address, port };
                !held.iter().any(|(at, ..)| at.overlaps(wanted)) && ports.is_free(address, port)
            })
        })
        .await
        .unwrap_or(None);
        PortConflict {
            address: bind.address,
            port: bind.port,
            owner,
            suggestion,
        }
    }

    /// Runs the start whose entry the caller marked `Starting { start }`.
    async fn launch(
        &self,
        login: &Login,
        rule: &ForwardRule,
        key: Key,
        start: u64,
        launch: Launch,
        prompter: Arc<dyn Prompter>,
    ) -> Result<u16, StartError> {
        // An older run lets go of its port before the new one binds. If the
        // new one cannot bind, the old rule is listened for again.
        let mut previous = None;
        if let Launch::InPlace(old) = launch {
            // An identical bind that fails leaves the rule failed, with the
            // cause. A different bind that collided with the old one has
            // closed a tunnel for nothing, so the old rule is listened for
            // again.
            if old.opened.listener.status().ended.is_none()
                && old.forward.bind() != rule.forward.bind()
            {
                previous = Some(old.forward.clone());
            }
            old.opened.listener.stop(RELEASE).await;
            // A stop while it let go wins before any login starts.
            if !self.is_current(&key, start) {
                return Err(StartError::Stopped);
            }
        }
        let mut started = self
            .open(login, &rule.forward, &key, Arc::clone(&prompter))
            .await;
        // The new bind failed, so put the old listener back if it still can
        // be: the tunnel then runs as before, with the failure beside it.
        let mut restored = None;
        if let (Err(error), Some(forward)) = (&started, previous)
            && self.is_current(&key, start)
        {
            let before = ForwardRule {
                forward,
                ..rule.clone()
            };
            if let Ok(handle) = self.open(login, &before.forward, &key, prompter).await {
                restored = Some((error.failure(), before, handle));
            }
        }
        if let Some((failure, before, handle)) = restored {
            let error = std::mem::replace(&mut started, Err(StartError::Stopped)).err();
            return match self.reinstall(login, &before, &key, start, handle, failure) {
                Ok(generation) => {
                    self.probe_when_active(key, generation);
                    Err(error.unwrap_or(StartError::Stopped))
                }
                Err(handle) => {
                    handle.listener.stop(RELEASE).await;
                    Err(StartError::Stopped)
                }
            };
        }
        let leftover = {
            let mut table = self.lock();
            let ours = matches!(
                table.entries.get(&key),
                Some(Entry::Starting { start: current }) if *current == start
            );
            if ours {
                return match started {
                    Ok(handle) => {
                        let port = handle.listener.port();
                        let generation = table.number();
                        table.entries.insert(
                            key.clone(),
                            Entry::Running(Box::new(Running::new(handle, rule, login, generation))),
                        );
                        drop(table);
                        self.probe_when_active(key, generation);
                        Ok(port)
                    }
                    Err(error) => {
                        table.entries.insert(key, Entry::Failed(error.failure()));
                        Err(error)
                    }
                };
            }
            started.ok()
        };
        // Stopped meanwhile: what it made goes, and its port is free
        // before this returns.
        if let Some(handle) = leftover {
            handle.listener.stop(RELEASE).await;
        }
        Err(StartError::Stopped)
    }

    /// Puts the old listener back as the running entry, with the failed
    /// Apply beside it, if the start is still the one marked on the entry.
    /// Otherwise the handle comes back to be dropped. Never waits.
    fn reinstall(
        &self,
        login: &Login,
        before: &ForwardRule,
        key: &Key,
        start: u64,
        handle: Opened,
        failure: Failure,
    ) -> Result<u64, Opened> {
        let mut table = self.lock();
        if !matches!(
            table.entries.get(key),
            Some(Entry::Starting { start: current }) if *current == start
        ) {
            return Err(handle);
        }
        let generation = table.number();
        let mut run = Running::new(handle, before, login, generation);
        run.apply_failure = Some(failure);
        table
            .entries
            .insert(key.clone(), Entry::Running(Box::new(run)));
        Ok(generation)
    }

    /// The probe of the first case: the rule just became active. It runs
    /// on its own task so a destination that takes the full limit does not
    /// hold up the start's answer.
    fn probe_when_active(&self, key: Key, generation: u64) {
        let shared = Arc::clone(&self.shared);
        tokio::spawn(async move {
            // A probe of a run that an Apply replaced may still be in
            // flight: this run waits for it (one probe per rule), then asks.
            loop {
                let ended = shared.idle.notified();
                tokio::pin!(ended);
                ended.as_mut().enable();
                // The rule is no longer running (the link ended, or it was
                // stopped or replaced): nothing is left to wait for.
                if shared.probe(&key, Some(generation), false).await.is_err() {
                    return;
                }
                let unchecked = matches!(
                    shared.lock().entries.get(&key),
                    Some(Entry::Running(run))
                        if run.generation == generation
                            && run.service == ServiceState::NotChecked
                );
                if !unchecked {
                    return;
                }
                ended.await;
            }
        });
    }

    /// The probe of the second case: the user pressed Check. At most one
    /// probe per rule per 2 s; inside that, and while one is in flight,
    /// the answer already held comes back and nothing is sent.
    pub async fn check(&self, host: &HostId, rule: &ForwardId) -> Result<ServiceState, CheckError> {
        self.shared
            .probe(&(host.clone(), rule.clone()), None, true)
            .await
    }

    /// The probe of the third case: a preview could not reach the
    /// destination, so ask whether the service answers at all. The same
    /// limits as [`Forwards::check`].
    pub async fn preview_failed(
        &self,
        host: &HostId,
        rule: &ForwardId,
    ) -> Result<ServiceState, CheckError> {
        self.check(host, rule).await
    }

    /// Starts the host's rules marked to start with it, which is also how
    /// a rule comes back after the host's link returned: each rule is read
    /// again as saved now, after its ticket, so one removed, changed, or
    /// whose host moved while an earlier rule logged in starts as saved, or
    /// not at all. A rule without auto start is left as it is. The result
    /// has one line per rule tried.
    pub async fn restore(
        &self,
        login: &Login,
        mark: HostMark,
        prompter: Arc<dyn Prompter>,
        source: &dyn RuleSource,
    ) -> Vec<(ForwardId, Result<u16, StartError>)> {
        let mut results = Vec::new();
        let Some(rules) = source.rules().await else {
            return results;
        };
        for id in rules.into_iter().filter(|r| r.auto_start).map(|r| r.id) {
            let ticket = self.ticket_since(&login.host, &id, mark);
            let Some(saved) = source.rules().await else {
                break;
            };
            let Some(rule) = saved.into_iter().find(|r| r.id == id && r.auto_start) else {
                continue;
            };
            let started = self
                .start(login, &rule, ticket, Arc::clone(&prompter))
                .await;
            results.push((id, started));
        }
        results
    }

    /// Tells running rules their saved name, which takes effect at once.
    /// O(n + r).
    pub fn renamed(&self, host: &HostId, rules: &[ForwardRule]) {
        let mut table = self.lock();
        for ((h, id), entry) in &mut table.entries {
            if h != host {
                continue;
            }
            if let (Entry::Running(running), Some(rule)) =
                (entry, rules.iter().find(|r| r.id == *id))
            {
                running.label = rule.label.clone();
            }
        }
    }

    /// What a preview of this rule needs: the way to open a preview
    /// listener over the rule's connection, and the destination. Only a
    /// local rule that is Active has them. O(1).
    ///
    /// # Errors
    ///
    /// [`PreviewSourceError`].
    pub fn preview_source(
        &self,
        host: &HostId,
        rule: &ForwardId,
    ) -> Result<PreviewSource, PreviewSourceError> {
        let table = self.lock();
        let Some(Entry::Running(run)) = table.entries.get(&(host.clone(), rule.clone())) else {
            return Err(PreviewSourceError::NotRunning);
        };
        if run.opened.listener.status().ended.is_some() {
            return Err(PreviewSourceError::NotRunning);
        }
        let Forward::Local { to, .. } = &run.forward else {
            return Err(PreviewSourceError::NotLocal);
        };
        let starter = run
            .opened
            .listener
            .preview()
            .ok_or(PreviewSourceError::NotLocal)?;
        Ok(PreviewSource {
            starter,
            destination: to.clone(),
        })
    }

    /// Stops a rule, or the start under way, and forgets it. False when it
    /// was neither running nor starting.
    pub fn stop(&self, host: &HostId, rule: &ForwardId) -> bool {
        let key = (host.clone(), rule.clone());
        let mut table = self.lock();
        *table.rule_stops.entry(key.clone()).or_default() += 1;
        let removed = table.entries.remove(&key);
        matches!(removed, Some(Entry::Running(_) | Entry::Starting { .. }))
    }

    /// Stops every rule of `host`, as when the host is deleted. O(n).
    pub fn stop_host(&self, host: &HostId) {
        let mut table = self.lock();
        *table.host_stops.entry(host.clone()).or_default() += 1;
        table.entries.retain(|(h, _), _| h != host);
    }

    /// Every rule that runs, starts, ran, or failed, sorted by host then
    /// rule. O(n log n).
    pub fn list(&self) -> Vec<RuleState> {
        self.list_reviewed(|_, _| Some(&[]))
    }

    /// Hosts whose listeners may need fresh sync approval for a status read.
    pub fn running_hosts(&self) -> HashSet<HostId> {
        self.lock()
            .entries
            .iter()
            .filter(|(_, entry)| {
                matches!(entry, Entry::Running(r) if r.opened.listener.status().ended.is_none())
            })
            .map(|((host, _), _)| host.clone())
            .collect()
    }

    /// Lists existing listeners against a current sync approval for the exact
    /// host and identity. A held host has no approval. No action takes this key.
    pub fn list_reviewed<'a>(
        &self,
        review: impl Fn(&HostId, Option<&IdentityId>) -> Option<&'a [tokio::sync::watch::Receiver<u64>]>,
    ) -> Vec<RuleState> {
        let mut states: Vec<RuleState> = self
            .lock()
            .entries
            .iter()
            .map(|((host, rule), entry)| {
                let connected = matches!(entry, Entry::Running(run) if review(host, run.identity.as_ref())
                    .is_some_and(|checked| run.opened.connected(&self.connections, checked)));
                state_of(host, rule, entry, connected)
            })
            .collect();
        states.sort_by(|a, b| (&a.host, &a.rule).cmp(&(&b.host, &b.rule)));
        states
    }

    fn is_current(&self, key: &Key, start: u64) -> bool {
        matches!(
            self.lock().entries.get(key),
            Some(Entry::Starting { start: current }) if *current == start
        )
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Table> {
        self.shared.lock()
    }
}

/// Whether the new rule's listener would collide with the old one, which
/// then has to let go first. The old endpoint is what its listener really
/// holds (`port` is the assigned one for a rule saved with port 0). A
/// remote rule listens on the server and the others on this machine, so
/// they never collide with each other. A requested port 0 takes a free
/// port, so it collides with nothing. O(1).
fn collides(old: &Forward, port: u16, new: &Forward) -> bool {
    let server = |f: &Forward| f.kind() == ForwardKind::Remote;
    if server(old) != server(new) {
        return false;
    }
    let held = Bind {
        address: old.bind().address,
        port,
    };
    held.overlaps(new.bind())
}

/// A fixed destination waits for its first probe; a proxy has none.
fn initial_service(forward: &Forward) -> ServiceState {
    if forward.destination().is_some() {
        ServiceState::NotChecked
    } else {
        ServiceState::NotApplicable
    }
}

fn state_of(host: &HostId, rule: &ForwardId, entry: &Entry, connected: bool) -> RuleState {
    let base = |phase, port, status, failure, service, running, applying| RuleState {
        host: host.clone(),
        rule: rule.clone(),
        port,
        transport_connected: phase == Phase::Active && connected,
        starting: phase == Phase::Starting,
        phase,
        status,
        failure,
        service,
        running,
        applying,
    };
    match entry {
        Entry::Running(running) => {
            let status = running.opened.listener.status();
            match status.ended.clone() {
                // A tunnel that ended proves nothing about the service.
                Some(reason) => base(
                    Phase::Failed,
                    None,
                    status,
                    Some(Failure::other(&reason)),
                    reset(&running.service),
                    Some(running.forward.clone()),
                    false,
                ),
                None => base(
                    Phase::Active,
                    Some(running.opened.listener.port()),
                    status,
                    running.apply_failure.clone(),
                    running.service.clone(),
                    Some(running.forward.clone()),
                    running.applying.is_some(),
                ),
            }
        }
        Entry::Starting { .. } => base(
            Phase::Starting,
            None,
            ForwardStatus::default(),
            None,
            ServiceState::NotChecked,
            None,
            false,
        ),
        Entry::Failed(failure) => base(
            Phase::Failed,
            None,
            ForwardStatus {
                ended: Some(failure.to_string()),
                ..ForwardStatus::default()
            },
            Some(failure.clone()),
            ServiceState::NotChecked,
            None,
            false,
        ),
    }
}

/// Not checked, or not applicable for a proxy.
fn reset(service: &ServiceState) -> ServiceState {
    match service {
        ServiceState::NotApplicable => ServiceState::NotApplicable,
        _ => ServiceState::NotChecked,
    }
}

#[cfg(test)]
mod tests;

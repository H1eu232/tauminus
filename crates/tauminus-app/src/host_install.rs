// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Installing tmux on a host, only on the user's action (ADR 0043).
//!
//! Nothing here is reachable from preflight, a rescan, a reconnect or an agent: the only way in
//! is [`HostInstalls::plan`] followed by [`HostInstalls::run`], and both are called from the
//! two IPC commands a click starts. `plan` reads the host with one fixed read-only script and
//! offers a single-use approval. `run` claims it once, recomputes everything the approval
//! stood on, runs the commands one by one on a live link and checks the result with a fresh
//! probe. The installer's exit status alone never marks the runtime installed.
//!
//! Invariants, kept by [`tauminus_domain::host_install::Phase`] and the code below:
//!
//! 1. One install per host at a time. A slot has one phase, and a running slot refuses a plan.
//! 2. An approval is claimed once. A second claim, from any window, runs nothing.
//! 3. A result applies to its own run: an old plan, an old endpoint binding or a cancelled run
//!    leaves the slot as it is, and the inventory is written only through [`Preflight`], which
//!    refuses a binding the host no longer has.
//! 4. A failure, an interruption or a cancel never marks tmux installed, and no step erases the
//!    last known inventory: an inconclusive check keeps the old facts.
//! 5. Every reason shown is a closed code with a fixed message. The only free text is a
//!    sanitized, bounded tail of the log, shown collapsed.
//! 6. A guard that cannot be read denies. A host with the guard on asks for its typed name,
//!    checked here against the name the host book gives, never against the caller's claim.

mod commands;
pub mod dependencies;
mod facts;
mod log;
mod machine;
mod record;
mod run;
#[cfg(test)]
mod tests;

use crate::ports::{BoxFuture, Clock, ExecError, ExecOutput, HostExec};
use crate::preflight::Preflight;
use commands::{Step, StepRole, Tools, digest, display, request, tmux_steps_with};
use facts::{HostFacts, Privilege, Recovery, Tool, decide};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tauminus_domain::host_install::{
    Binding, Difference, Event, FailCause, InstallRuntime, Interruption, MANUAL_GENERIC,
    MANUAL_HERDR, Outcome, PackageManager, Phase, PlanId, Refusal,
};
use tauminus_domain::preflight::{CheckStatus, HostInventory};
use tauminus_domain::{HostRef, OsFamily, TmuxVersion};
use tokio::sync::watch;

pub use log::{BATCH_CAP, BATCH_EVERY_MS, LINE_CAP, LOG_CAP, LogBatcher, LogFlusher, VIEW_CAP};
pub use record::{InstallRuns, RunPhase, RunRecord, StoredOutcome, StoredRun};

/// The whole run, all commands together.
pub const RUN_DEADLINE: Duration = Duration::from_secs(600);
/// A plan older than this is never run.
pub const PLAN_TTL_MS: u64 = 5 * 60 * 1000;
/// The read of the host's guard.
pub const GUARD_TIMEOUT: Duration = Duration::from_secs(5);
/// What the view says while a stop could not be confirmed and nothing has been read since.
pub const UNCONFIRMED_NOTE: &str = "Tauminus could not confirm that the installer stopped. This host stays locked for installs until a check finds nothing of it running.";
/// A held slot whose last look found a step, or a package manager, still running.
pub const RUNNING_NOTE: &str = "A step of the install, or a package manager, is still running on the host. The host stays locked until it has ended. Tauminus keeps looking.";
/// A held slot whose last look could not see whether a step is running.
pub const UNSEEN_NOTE: &str = "A step may still be running: its process could not be seen on the host. The host stays locked. Check the host yourself, then check again.";
/// Added to what the dialog says changes when a packaged tmux is already on the host.
const REPAIR_NOTE: &str = "A packaged tmux is already on this host and this app has not checked it. The same command completes a package that an earlier install left half done.";
/// The read-only probe of the host.
const FACTS_TIMEOUT: Duration = Duration::from_secs(15);

/// A live link to a host, taken for one explicit action. It never logs in and never prompts.
#[derive(Clone)]
pub struct InstallLease {
    pub exec: Arc<dyn HostExec>,
    pub family: OsFamily,
    /// The binding of the login the link was made for; `None` for This computer.
    pub binding: Binding,
    /// `user@host:port` of that login, as the panel names it; empty for This computer.
    pub endpoint: String,
}

impl std::fmt::Debug for InstallLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InstallLease")
            .field("family", &self.family)
            .finish_non_exhaustive()
    }
}

pub trait InstallLeases: Send + Sync + 'static {
    /// `NoLiveLink` when the host is not Connected.
    fn lease<'a>(&'a self, host: &'a HostRef) -> BoxFuture<'a, Result<InstallLease, Refusal>>;
}

/// What the prod guard says of a host now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuardRead {
    /// The name shown to the user.
    pub label: String,
    /// The host name to type, when the guard is on for the host.
    pub confirm_name: Option<String>,
    pub revision: u64,
}

pub trait InstallGuard: Send + Sync + 'static {
    /// `Err` when the policy cannot be read. The caller denies.
    fn read<'a>(&'a self, host: &'a HostRef) -> BoxFuture<'a, Result<GuardRead, ()>>;
}

/// Where a run reports progress. Calls are short and never block.
pub trait InstallEvents: Send + Sync {
    fn step(&self, index: usize, total: usize, command: &str);
    /// Sanitized text, one line without its newline.
    fn log(&self, line: &str);
    /// The end of a step or of the run: whatever an implementation held back goes now.
    fn flush(&self) {}
}

/// A plan the dialog shows, and nothing else of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanView {
    pub update: bool,
    pub sessions: Vec<String>,
    pub id: String,
    pub host_label: String,
    pub runtime: InstallRuntime,
    /// The account the commands run as.
    pub account: String,
    pub permission: String,
    pub changes: String,
    /// The commands, verbatim, in order.
    pub commands: Vec<String>,
    /// The host name to type before the run, when the guard is on.
    pub confirm_name: Option<String>,
    pub expires_ms: u64,
}

/// Why a plan was not offered: a closed code and the instructions for a person to follow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    pub refusal: Refusal,
    pub manual: Option<String>,
}

/// The refusal for Herdr Core, with the manual way. It holds whatever the host has installed.
fn herdr_unsupported() -> Refused {
    Refused {
        refusal: Refusal::HerdrUnsupported,
        manual: Some(MANUAL_HERDR.to_owned()),
    }
}

/// A refusal compares with its code: the manual guidance does not decide which refusal it is.
impl PartialEq<Refusal> for Refused {
    fn eq(&self, other: &Refusal) -> bool {
        self.refusal == *other
    }
}

impl From<Refusal> for Refused {
    fn from(refusal: Refusal) -> Self {
        Self {
            refusal,
            manual: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhaseName {
    Idle,
    Offered,
    Running,
    /// A stop was asked and the installer is not yet known to be gone. The slot is held.
    Stopping,
    /// The stop could not be confirmed. The slot stays held until it is, or Tauminus restarts.
    Held,
    Ended,
}

/// How the last install of a host ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutcomeView {
    pub outcome: Outcome,
    pub message: String,
    pub retry: bool,
}

/// The slot of one host, for the view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusView {
    pub phase: PhaseName,
    pub plan: Option<PlanView>,
    /// The step running or last started, 1-based, with the number of steps.
    pub step: Option<(usize, usize)>,
    pub outcome: Option<OutcomeView>,
    /// True only after a verified success: the one state the host reads as ready.
    pub ready: bool,
    pub log: String,
    pub log_cut: bool,
    /// A fixed sentence for a held slot.
    pub note: Option<&'static str>,
    /// When the run of this slot started (unix ms): the time an interrupted run is shown with.
    pub since_ms: Option<u64>,
    /// While what is installed on the host is unknown, because a run was interrupted and no
    /// check has read the host since: when that run started. It does not depend on the result
    /// being shown, dismissed or replaced.
    pub unknown_since_ms: Option<u64>,
    /// Every interruption nobody has resolved, each with the endpoint it happened on and whether
    /// that is the endpoint the host points at now. Only an interruption on the current endpoint
    /// makes the host's installed state unknown.
    pub interrupted: Vec<InterruptedView>,
}

/// An install that was interrupted and whose host no check has read since.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterruptedView {
    /// `user@host:port` of the endpoint the run was on. Empty for This computer.
    pub endpoint: String,
    /// When that run started.
    pub since_ms: u64,
    /// The host points at this endpoint now.
    pub current: bool,
}

#[derive(Debug, Clone)]
struct InstallPlan {
    update: Option<dependencies::Update>,
    id: PlanId,
    repair: bool,
    label: String,
    runtime: InstallRuntime,
    manager: PackageManager,
    user: String,
    uid: u32,
    privilege: Privilege,
    steps: Vec<Step>,
    digest: String,
    guard: GuardRead,
    inventory_rev: String,
    binding: Binding,
    endpoint: String,
    /// The names and the canonical path of the manager, for the stop check after a restart.
    programs: String,
    /// What the stop check runs by: `sudo` when the plan does, and the helper programs.
    recovery: Recovery,
    built_ms: u64,
}

/// What a read of the host and its settings gives, before an id and a time are added.
struct Assessment {
    update: Option<dependencies::Update>,
    /// A packaged tmux is on the host that the inventory does not list.
    repair: bool,
    manager: PackageManager,
    /// The canonical path of the manager, as the plan runs it.
    program: String,
    user: String,
    uid: u32,
    privilege: Privilege,
    steps: Vec<Step>,
    digest: String,
    /// What the stop check runs by.
    recovery: Recovery,
    guard: GuardRead,
    inventory_rev: String,
}

struct Slot {
    checking: bool,
    phase: Phase,
    plan: Option<Arc<InstallPlan>>,
    log: Arc<Mutex<log::LogRing>>,
    step: Option<(usize, usize)>,
    /// Asks the running commands to stop.
    stop: Option<watch::Sender<bool>>,
    /// The result is being written: from here a cancel is refused, so a cancelled run never
    /// has its inventory stored and a stored one is never reported as cancelled.
    committing: bool,
    /// The run as written to the store before its first command, kept for the updates.
    record: Option<RunRecord>,
    /// The interruptions nobody has resolved yet, each with the row that carries it. They
    /// outlive the result being dismissed and a Retry. An entry leaves only with the closing of
    /// its row: by a check that qualifies for its binding, or when a run on the same binding
    /// takes it over in its first write.
    pending: Vec<Pending>,
    /// A command of the run in the slot may have been sent: the adapter took a step. A run that
    /// ended with this false dispatched nothing, so the host is exactly as unknown as it was.
    sent: bool,
    /// The endpoint of the run whose result the slot holds: the last run claimed, or the last one
    /// found at start. The result is that endpoint's, and is shown only for it.
    result_binding: Option<Binding>,
    /// What the last look at the held slot found, `None` before any.
    seen: Option<facts::Idle>,
}

/// An interruption that no check has resolved: the host is unknown on `binding` since `since_ms`.
/// It belongs to one row, `run`, and to one endpoint: a run on another binding does not inherit it
/// and a check of another endpoint does not end it.
#[derive(Debug, Clone)]
struct Pending {
    /// The run whose row carries the interruption now.
    run: String,
    binding: Binding,
    /// When the interruption started: the original time, however many retries carried it.
    since_ms: u64,
    why: Interruption,
    /// The check sequence (`Preflight::sampled`) when the installer was confirmed gone. Only a
    /// check that began sampling after it can end the interruption: an earlier one may have read
    /// tmux while the installer still ran. `u64::MAX` while the installer may still run (a run
    /// found at start), which no check reaches. Zero for a run found already gone at start.
    confirmed_at: u64,
    /// The row that carries it, as last written.
    record: RunRecord,
    /// The retry whose first write is in flight and will take the interruption over when it is
    /// acknowledged. Until then the interruption stays with `run`: a write that failed leaves it
    /// where it was, and a check that resolves it meanwhile closes `run`'s row and the retry's.
    handoff: Option<RunRecord>,
    /// A check resolved it and the close of its row is in the queue. The entry stays, and the
    /// host stays unknown, until the store acknowledges the close: a refused close puts it back
    /// to waiting, and the next qualifying check closes it again.
    closing: bool,
    /// The retry whose handoff the store acknowledged while this entry was being closed. The
    /// interruption is then carried by that retry's row, since the older row is already ended: a
    /// refused close puts the entry under it.
    acked: Option<RunRecord>,
    /// The queued write of that close, so that a write decided meanwhile for the row that may carry
    /// the interruption can wait on how it ended.
    closing_job: Option<u64>,
}

impl Pending {
    /// The row of `run` is, or may become, the one that carries this interruption: the row it is
    /// under, the retry whose handoff is in flight and the retry whose handoff was acknowledged
    /// while it was being closed. This decides which row a run may end.
    fn carries(&self, run: &str) -> bool {
        self.run == run
            || self.handoff.as_ref().is_some_and(|h| h.id == run)
            || self.acked.as_ref().is_some_and(|a| a.id == run)
    }
}

impl Slot {
    fn new() -> Self {
        Self {
            checking: false,
            phase: Phase::Idle,
            plan: None,
            log: Arc::default(),
            step: None,
            stop: None,
            committing: false,
            record: None,
            pending: Vec::new(),
            sent: false,
            result_binding: None,
            seen: None,
        }
    }
}

pub struct HostInstalls {
    scanner: Option<Arc<dyn crate::inventory::SessionScanner>>,
    leases: Arc<dyn InstallLeases>,
    guard: Arc<dyn InstallGuard>,
    preflight: Arc<Preflight>,
    clock: Arc<dyn Clock>,
    slots: Mutex<HashMap<HostRef, Slot>>,
    counter: std::sync::atomic::AtomicU64,
    runs: Arc<dyn InstallRuns>,
    /// The ordered queue to `runs`: every row is written in the order its transition ran.
    writer: machine::Writer,
    /// What the transition in progress decided to write if the close it waits on lands, taken by
    /// the queueing of its rows in the same critical section.
    alternative: Mutex<Option<(u64, StoredRun)>>,
    /// The record of earlier runs could not be read at start: no install starts.
    recovery_failed: std::sync::atomic::AtomicBool,
}

impl std::fmt::Debug for HostInstalls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostInstalls").finish_non_exhaustive()
    }
}

fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut text, byte| {
            write!(text, "{byte:02x}").expect("formatting a String cannot fail");
            text
        })
}

/// What the check of the runtimes group last read, as one digest. A rescan changes it, so a
/// plan built on an older check is refused at the claim.
fn inventory_revision(inventory: &HostInventory) -> String {
    let mut text = String::new();
    if let Some(probe) = inventory.probe("runtimes") {
        let _ = write!(text, "{:?}:{}", probe.status, probe.checked_ms);
        for fact in &probe.data {
            let _ = write!(
                text,
                "|{}:{}:{}",
                fact.name,
                fact.path,
                fact.version.as_deref().unwrap_or("")
            );
        }
    }
    hex(&Sha256::digest(text.as_bytes()))
}

fn has_tmux(inventory: &HostInventory) -> bool {
    inventory
        .probe("runtimes")
        .is_some_and(|p| p.data.iter().any(|d| d.name == "tmux"))
}

/// The fresh check's verdict on tmux.
#[derive(Debug, PartialEq, Eq)]
enum Verified {
    Current(String),
    TooOld(String),
    Missing,
    Unknown,
}

fn verdict(inventory: &HostInventory) -> Verified {
    let Some(probe) = inventory.probe("runtimes") else {
        return Verified::Unknown;
    };
    if !matches!(probe.status, CheckStatus::Found | CheckStatus::NotFound) {
        return Verified::Unknown;
    }
    let Some(tmux) = probe.data.iter().find(|d| d.name == "tmux") else {
        return Verified::Missing;
    };
    let version = tmux.version.as_deref().unwrap_or("").trim();
    let version = version.strip_prefix("tmux ").unwrap_or(version);
    match TmuxVersion::parse(version) {
        Some(parsed) if parsed >= TmuxVersion::MIN => Verified::Current(version.to_owned()),
        Some(_) => Verified::TooOld(version.to_owned()),
        None => Verified::Unknown,
    }
}

fn outcome_message(outcome: &Outcome) -> String {
    match outcome {
        Outcome::Succeeded { version } => format!("tmux {version} is installed and checked."),
        Outcome::ServerTooOld { version, server } => format!(
            "tmux {version} was installed. Existing sessions are still running on server {server}. Control mode requires server 3.2 or later."
        ),
        Outcome::TooOld { version } => format!(
            "tmux {version} was installed, which is older than 3.2. Tabs that use control mode stay off."
        ),
        Outcome::CheckFailed => {
            "The commands finished, but the check afterwards could not tell what the host has."
                .to_owned()
        }
        Outcome::Failed { cause, exit } => match exit {
            Some(code) => format!("{} Exit code {code}.", cause.message()),
            None => cause.message().to_owned(),
        },
        Outcome::Interrupted(why) => format!(
            "{} The host's state is unknown until the next check.",
            why.message()
        ),
        Outcome::Rejected(why) => format!("Nothing ran. {}", why.message()),
    }
}

impl HostInstalls {
    pub fn new(
        leases: Arc<dyn InstallLeases>,
        guard: Arc<dyn InstallGuard>,
        preflight: Arc<Preflight>,
        clock: Arc<dyn Clock>,
        runs: Arc<dyn InstallRuns>,
    ) -> Self {
        Self {
            scanner: None,
            leases,
            guard,
            preflight,
            clock,
            slots: Mutex::new(HashMap::new()),
            counter: std::sync::atomic::AtomicU64::new(0),
            runs,
            writer: machine::Writer::default(),
            alternative: Mutex::new(None),
            recovery_failed: std::sync::atomic::AtomicBool::new(false),
        }
    }

    #[must_use]
    pub fn with_session_scanner(
        mut self,
        scanner: Arc<dyn crate::inventory::SessionScanner>,
    ) -> Self {
        self.scanner = Some(scanner);
        self
    }

    /// A fresh, unguessable id: two `SipHash` outputs keyed by the process's random seed over a
    /// counter and the clock. The approval is single-use and local, so this is enough.
    fn new_id(&self) -> PlanId {
        use std::hash::{BuildHasher, Hasher};
        let n = self
            .counter
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut id = String::with_capacity(32);
        for half in 0..2u64 {
            let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
            hasher.write_u64(n);
            hasher.write_u64(half);
            hasher.write_u64(self.clock.unix_ms());
            let _ = write!(id, "{:016x}", hasher.finish());
        }
        PlanId::new(id)
    }

    /// Reads the host and its settings and chooses the commands. Changes nothing on the host.
    /// The same function builds a plan and checks it again at the claim.
    async fn assess(
        &self,
        host: &HostRef,
        runtime: InstallRuntime,
        lease: &InstallLease,
        updating: bool,
    ) -> Result<Assessment, Refused> {
        if runtime == InstallRuntime::HerdrCore {
            return Err(herdr_unsupported());
        }
        if lease.family == OsFamily::Windows {
            return Err(Refused {
                refusal: Refusal::NoMethod,
                manual: Some(MANUAL_GENERIC.to_owned()),
            });
        }
        let inventory = self
            .preflight
            .inventory_get(host)
            .await
            .map_err(|_| Refusal::ProbeFailed)?;
        if !inventory
            .probe("runtimes")
            .is_some_and(|p| matches!(p.status, CheckStatus::Found | CheckStatus::NotFound))
        {
            return Err(Refusal::NeedsCheck.into());
        }
        let facts = self
            .read_facts(host, lease)
            .await
            .map_err(|refusal| Refused {
                manual: (refusal == Refusal::NoMethod).then(|| MANUAL_GENERIC.to_owned()),
                refusal,
            })?;
        let refused = |refusal: Refusal| Refused {
            refusal,
            manual: refusal.shows_manual().then(|| {
                if updating {
                    dependencies::update_instructions(&facts).to_owned()
                } else {
                    facts::manual_for(&facts)
                        .unwrap_or(MANUAL_GENERIC)
                        .to_owned()
                }
            }),
        };
        let (manager, program, privilege) =
            decide(&facts, runtime, !updating && has_tmux(&inventory)).map_err(refused)?;
        // The inventory lists a tmux the live read no longer finds: the check is out of date.
        if !updating && has_tmux(&inventory) {
            return Err(Refusal::NeedsCheck.into());
        }
        // The programs that run as root are named by the canonical paths the read checked, and
        // those are the words the dialog shows and the plan runs.
        let tools = approved_tools(&facts, privilege)?;
        let update = if updating {
            Some(
                self.review_update(host, lease, &facts, &inventory, manager)
                    .await?,
            )
        } else {
            None
        };
        let steps = if let Some(update) = &update {
            commands::update_steps(manager, &program, &tools, &update.candidate)
        } else {
            tmux_steps_with(manager, &program, &tools)
        };
        // The check that tells whether an interrupted install still runs needs every program it
        // uses, found with a checked chain, and a way to run as root when the install does. A plan
        // whose recovery cannot run is never offered: the check is made now, as a no-op.
        let recovery = Recovery::from_facts(&facts, privilege)
            .ok_or_else(|| refused(Refusal::RecoveryUnavailable))?;
        if !self
            .recovery_runs(
                host,
                lease,
                &recovery,
                &facts::derived_programs(manager, &program),
            )
            .await
        {
            return Err(refused(Refusal::RecoveryUnavailable));
        }
        // The guard is read last, after every await of this read, so the plan and the claim
        // hold the policy of the latest moment this function knows. It is read again just
        // before each command is sent (`run::gate`).
        let guard = self.read_guard(host).await?;
        Ok(Assessment {
            repair: !updating && !facts.tmux.is_empty(),
            update,
            manager,
            program: program.clone(),
            user: facts.user,
            uid: facts.uid,
            privilege,
            digest: digest(&steps),
            recovery,
            steps,
            guard,
            inventory_rev: inventory_revision(&inventory),
        })
    }

    /// The guard as it is now. A guard that fails or does not answer in time denies.
    async fn read_guard(&self, host: &HostRef) -> Result<GuardRead, Refusal> {
        tokio::time::timeout(GUARD_TIMEOUT, self.guard.read(host))
            .await
            .map_err(|_| Refusal::GuardUnavailable)?
            .map_err(|()| Refusal::GuardUnavailable)
    }

    async fn read_facts(&self, host: &HostRef, lease: &InstallLease) -> Result<HostFacts, Refusal> {
        // The lease puts the script on the wire as one plain word, as for a preflight.
        let token = self.new_id().to_string();
        let mut probe = facts::probe_request(&token);
        probe.timeout = FACTS_TIMEOUT;
        let output: ExecOutput =
            match tokio::time::timeout(FACTS_TIMEOUT, lease.exec.run(host, probe)).await {
                Ok(Ok(output)) => output,
                Ok(Err(ExecError::Unreachable(_))) | Err(_) => return Err(Refusal::NoLiveLink),
                Ok(Err(_)) => return Err(Refusal::ProbeFailed),
            };
        // No `/usr/bin/env` or no `/bin/sh` (126, 127): the host is not one the read can serve.
        if matches!(output.code, Some(126 | 127)) {
            return Err(Refusal::NoMethod);
        }
        if output.truncated
            || output.stopped_at_cap
            || output.post_pin_error.is_some()
            || output.code != Some(0)
        {
            return Err(Refusal::ProbeFailed);
        }
        let parsed = facts::parse(&output.stdout, &token).ok_or(Refusal::ProbeFailed)?;
        Ok(parsed)
    }

    /// Reads the host and offers one approval that names the commands. Runs nothing that
    /// changes the host.
    pub async fn plan(&self, host: &HostRef, runtime: InstallRuntime) -> Result<PlanView, Refused> {
        self.offer(host, runtime, false).await
    }

    /// Reviews the package source, the available version and live sessions for a single update.
    pub async fn update_plan(
        &self,
        host: &HostRef,
        runtime: InstallRuntime,
    ) -> Result<PlanView, Refused> {
        self.offer(host, runtime, true).await
    }

    async fn offer(
        &self,
        host: &HostRef,
        runtime: InstallRuntime,
        updating: bool,
    ) -> Result<PlanView, Refused> {
        if runtime == InstallRuntime::HerdrCore {
            return Err(herdr_unsupported());
        }
        if self
            .recovery_failed
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(Refusal::RecordUnavailable.into());
        }
        if locked(&self.slots)
            .get(host)
            .is_some_and(|slot| slot.checking || slot.phase.holds_slot())
        {
            return Err(Refusal::InProgress.into());
        }
        let lease = self.leases.lease(host).await?;
        let assessed = self.assess(host, runtime, &lease, updating).await?;
        let plan = InstallPlan {
            id: self.new_id(),
            repair: assessed.repair,
            update: assessed.update,
            label: assessed.guard.label.clone(),
            runtime,
            manager: assessed.manager,
            user: assessed.user,
            uid: assessed.uid,
            privilege: assessed.privilege,
            steps: assessed.steps,
            digest: assessed.digest,
            guard: assessed.guard,
            inventory_rev: assessed.inventory_rev,
            binding: lease.binding.clone(),
            endpoint: lease.endpoint.clone(),
            programs: facts::derived_programs(assessed.manager, &assessed.program),
            recovery: assessed.recovery,
            built_ms: self.clock.unix_ms(),
        };
        let view = plan_view(&plan);
        let mut slots = locked(&self.slots);
        let slot = slots.entry(host.clone()).or_insert_with(Slot::new);
        if slot.checking {
            return Err(Refusal::InProgress.into());
        }
        slot.phase
            .apply(Event::Offer {
                plan: plan.id.clone(),
                binding: plan.binding.clone(),
            })
            .map_err(Refused::from)?;
        slot.plan = Some(Arc::new(plan));
        slot.log = Arc::default();
        slot.step = None;
        slot.stop = None;
        slot.committing = false;
        Ok(view)
    }

    /// The slot of a host as the view shows it, with the endpoint the host points at now: an
    /// interruption on another endpoint is named, and leaves the host's own state alone.
    pub async fn status_now(&self, host: &HostRef) -> StatusView {
        let current = self.preflight.current_binding(host).await;
        {
            let mut slots = locked(&self.slots);
            if let Some(slot) = slots.get_mut(host)
                && matches!(slot.phase, Phase::Offered { .. })
                && slot
                    .plan
                    .as_ref()
                    .is_some_and(|p| self.clock.unix_ms().saturating_sub(p.built_ms) > PLAN_TTL_MS)
            {
                slot.phase = Phase::Idle;
                slot.plan = None;
            }
        }
        self.status_for(host, current.as_ref(), None)
    }

    /// The status a run answers with: its own result is shown whatever the host points at now,
    /// because it is the reply to the person who started it.
    async fn status_after(&self, host: &HostRef, run: &PlanId) -> StatusView {
        let current = self.preflight.current_binding(host).await;
        self.status_for(host, current.as_ref(), Some(run))
    }

    /// The slot of a host as the view shows it, reading every interruption as being on the host's
    /// endpoint. [`Self::status_now`] tells them apart.
    #[must_use]
    pub fn status(&self, host: &HostRef) -> StatusView {
        self.status_for(host, None, None)
    }

    /// `current` is the binding the host resolves to now; `None` when it is not known, and then
    /// every interruption counts as being on it, the careful reading.
    fn status_for(
        &self,
        host: &HostRef,
        current: Option<&Binding>,
        own: Option<&PlanId>,
    ) -> StatusView {
        let slots = locked(&self.slots);
        let Some(slot) = slots.get(host) else {
            return StatusView {
                phase: PhaseName::Idle,
                plan: None,
                step: None,
                outcome: None,
                ready: false,
                log: String::new(),
                log_cut: false,
                note: None,
                since_ms: None,
                unknown_since_ms: None,
                interrupted: Vec::new(),
            };
        };
        // What the slot holds is one endpoint's: an offer, a run or a result. The host now
        // points at another, which has none of its own: it shows idle, and an interruption on
        // the first is named in `interrupted` and nowhere else. A run answers with its own
        // result whatever the host points at, because that is the reply to whoever started it.
        let theirs = match &slot.phase {
            Phase::Idle => None,
            Phase::Offered { binding, .. }
            | Phase::Running { binding, .. }
            | Phase::Stopping { binding, .. }
            | Phase::Unconfirmed { binding, .. } => Some(binding),
            Phase::Ended { plan, .. } => slot.result_binding.as_ref().filter(|_| own != Some(plan)),
        };
        if current.zip(theirs).is_some_and(|(now, mine)| now != mine) {
            return StatusView {
                phase: PhaseName::Idle,
                plan: None,
                step: None,
                outcome: None,
                ready: false,
                log: String::new(),
                log_cut: false,
                note: None,
                since_ms: unknown_since(slot, current),
                unknown_since_ms: unknown_since(slot, current),
                interrupted: interrupted(slot, current),
            };
        }
        let (log, log_cut) = locked(&slot.log).tail(VIEW_CAP);
        let (phase, outcome) = match &slot.phase {
            Phase::Idle => (PhaseName::Idle, None),
            Phase::Offered { .. } => (PhaseName::Offered, None),
            Phase::Running { .. } => (PhaseName::Running, None),
            Phase::Stopping { .. } => (PhaseName::Stopping, None),
            Phase::Unconfirmed { .. } => (PhaseName::Held, None),
            Phase::Ended { outcome, .. } => (
                PhaseName::Ended,
                Some(OutcomeView {
                    message: outcome_message(outcome),
                    retry: outcome.offers_retry(),
                    outcome: outcome.clone(),
                }),
            ),
        };
        StatusView {
            phase,
            plan: slot.plan.as_deref().map(plan_view),
            step: slot.step,
            outcome,
            // A verified success is not shown as ready while an interruption of this endpoint
            // is still pending, as when the close of one it inherited was refused.
            ready: slot.phase.is_ready() && unknown_since(slot, current).is_none(),
            log,
            log_cut,
            note: match slot.phase {
                Phase::Stopping { .. } => Some(Refusal::Stopping.message()),
                Phase::Unconfirmed { .. } => Some(match slot.seen {
                    Some(facts::Idle::Running) => RUNNING_NOTE,
                    Some(facts::Idle::Unseen) => UNSEEN_NOTE,
                    _ => UNCONFIRMED_NOTE,
                }),
                _ => None,
            },
            // The time of an interrupted run, while its host is still unknown: held, or gone and
            // waiting for a check.
            since_ms: unknown_since(slot, current).or_else(|| {
                slot.record
                    .as_ref()
                    .filter(|_| slot.phase.holds_slot())
                    .map(|r| r.started_ms)
            }),
            unknown_since_ms: unknown_since(slot, current),
            interrupted: interrupted(slot, current),
        }
    }

    /// Closes the result of an ended install.
    pub fn dismiss(&self, host: &HostRef) -> Result<(), Refusal> {
        let mut slots = locked(&self.slots);
        let slot = slots.get_mut(host).ok_or(Refusal::NotEnded)?;
        slot.phase.apply(Event::Dismiss)?;
        slot.plan = None;
        Ok(())
    }

    /// The host was deleted: its slot goes (a watcher of it ends on its own), and so do its rows,
    /// after everything queued before. Nothing of it is written again, because every write
    /// starts from a slot.
    pub async fn forget(&self, host: &HostRef) {
        locked(&self.slots).remove(host);
        let _ = machine::written(self.queue(Vec::new())).await;
        let _ = self.runs.delete_host(host).await;
    }

    /// Looks again, now, at a held slot: the same check the watcher makes every few seconds. A
    /// slot whose step is gone is released by it, and the view says what the look found.
    ///
    /// # Errors
    /// [`Refusal::NotHeld`] when no install is held on the host.
    pub async fn recheck(&self, host: &HostRef) -> Result<StatusView, Refusal> {
        let plan = match locked(&self.slots).get(host).map(|slot| &slot.phase) {
            Some(Phase::Unconfirmed { plan, .. }) => plan.clone(),
            _ => return Err(Refusal::NotHeld),
        };
        let held = self.stopped(host, &plan, None).ok_or(Refusal::NotHeld)?;
        if self.installer_gone(host, &held).await {
            self.watched_gone(host, &plan).await;
        }
        Ok(self.status_now(host).await)
    }

    /// Withdraw only the reviewed, unclaimed offer. A stale review cannot stop another
    /// window's newer plan or an update that has already started.
    pub fn postpone(&self, host: &HostRef, id: &str) -> Result<(), Refusal> {
        let mut slots = locked(&self.slots);
        let slot = slots.get_mut(host).ok_or(Refusal::PlanGone)?;
        if !matches!(&slot.phase, Phase::Offered { plan, .. } if plan.as_str() == id) {
            return Err(Refusal::PlanGone);
        }
        slot.phase.apply(Event::Cancel)?;
        slot.plan = None;
        Ok(())
    }

    /// Withdraws an offer, or asks a running install to stop. A stopping install holds the slot
    /// until the installer is confirmed gone, and ends interrupted: the package manager may have
    /// changed the host, so it is never reported as undone.
    pub fn cancel(&self, host: &HostRef) -> Result<(), Refusal> {
        let mut slots = locked(&self.slots);
        let slot = slots.get_mut(host).ok_or(Refusal::NothingToCancel)?;
        if slot.committing && slot.phase.is_running() {
            return Err(Refusal::Finishing);
        }
        let was_running = slot.phase.is_running();
        slot.phase.apply(Event::Cancel)?;
        if was_running {
            if let Some(stop) = &slot.stop {
                stop.send_replace(true);
            }
        } else {
            // A withdrawn offer leaves nothing to claim.
            slot.plan = None;
        }
        Ok(())
    }

    /// Takes the approval: typed name first (a wrong name burns nothing), then one atomic claim.
    fn claim(
        &self,
        host: &HostRef,
        plan_id: &str,
        typed: Option<&str>,
    ) -> Result<Claimed, Refusal> {
        let mut slots = locked(&self.slots);
        let slot = slots.get_mut(host).ok_or(Refusal::PlanGone)?;
        if slot.checking {
            return Err(Refusal::InProgress);
        }
        let plan = slot
            .plan
            .clone()
            .filter(|p| p.id.as_str() == plan_id)
            .ok_or(Refusal::PlanGone)?;
        if let Some(name) = &plan.guard.confirm_name
            && typed.map(str::trim) != Some(name.as_str())
        {
            return Err(Refusal::NameMismatch);
        }
        slot.phase.apply(Event::Claim {
            plan: plan.id.clone(),
            binding: plan.binding.clone(),
        })?;
        slot.log = Arc::default();
        slot.step = None;
        slot.committing = false;
        // The slot's record is the run's own, written at its first write. An earlier interruption
        // lives in `pending` with its own row, so a run that never starts touches nothing of it.
        slot.record = None;
        let (stop, watcher) = watch::channel(false);
        slot.stop = Some(stop);
        slot.result_binding = Some(plan.binding.clone());
        slot.seen = None;
        Ok(Claimed {
            plan,
            stopped: watcher,
            log: Arc::clone(&slot.log),
        })
    }
}

/// The requests a plan for `manager` sends to a host, with the text the dialog shows for each,
/// for the tests of the layers between this module and the wire.
#[cfg(test)]
pub(crate) fn sample_requests(
    manager: PackageManager,
    program: &str,
    sudo: bool,
) -> Vec<(String, crate::ports::ExecRequest)> {
    commands::tmux_steps(manager, program, sudo)
        .iter()
        .map(|step| {
            (
                display(step),
                request(step, RUN_DEADLINE, &"0".repeat(32), &Recovery::usual(sudo)),
            )
        })
        .collect()
}

/// The request of the read-only probe of the host.
#[cfg(test)]
pub(crate) fn facts_request() -> crate::ports::ExecRequest {
    crate::ports::ExecRequest::new(vec![
        "sh".to_owned(),
        "-c".to_owned(),
        facts::script(),
        "tauminus".to_owned(),
        "t0".to_owned(),
    ])
}

struct Claimed {
    plan: Arc<InstallPlan>,
    stopped: watch::Receiver<bool>,
    log: Arc<Mutex<log::LogRing>>,
}

/// Uses the canonical programs and privilege level verified on this host.
fn approved_tools(facts: &HostFacts, privilege: Privilege) -> Result<Tools, Refusal> {
    Ok(Tools {
        env: facts
            .env_path
            .clone()
            .map(Tool::plain)
            .ok_or(Refusal::UntrustedProgram)?,
        sudo: (privilege == Privilege::Sudo)
            .then(|| facts.sudo_path.clone().map(Tool::plain))
            .flatten(),
        truth: (privilege == Privilege::Sudo)
            .then(|| facts.true_path.clone().map(Tool::plain))
            .flatten(),
        path: facts.priv_path.clone().ok_or(Refusal::UntrustedProgram)?,
    })
}

/// Compares the single-use approval with the host at confirmation.
fn differs(plan: &InstallPlan, now: &Assessment) -> Option<Difference> {
    if plan.uid != now.uid || plan.user != now.user || plan.privilege != now.privilege {
        Some(Difference::Account)
    } else if plan.guard != now.guard {
        Some(Difference::GuardPolicy)
    } else if plan.inventory_rev != now.inventory_rev || plan.update != now.update {
        Some(Difference::Inventory)
    } else if plan.manager != now.manager {
        Some(Difference::Manager)
    } else if plan.digest != now.digest || plan.steps != now.steps {
        Some(Difference::Commands)
    } else if plan.repair != now.repair || plan.recovery != now.recovery {
        Some(Difference::Host)
    } else {
        None
    }
}

/// Since when the host is unknown: the earliest of the interruptions no check has resolved, and
/// the run whose installer a stop could not confirm gone. A run that is merely running is not
/// unknown.
fn unknown_since(slot: &Slot, current: Option<&Binding>) -> Option<u64> {
    interruptions(slot, current)
        .filter(|(_, on_current)| *on_current)
        .map(|(view, _)| view.since_ms)
        .min()
}

/// Every interruption in the slot, with whether it is on the endpoint the host points at: the
/// pending ones, and the run whose installer a stop could not confirm gone.
fn interruptions(
    slot: &Slot,
    current: Option<&Binding>,
) -> impl Iterator<Item = (InterruptedView, bool)> {
    let held = slot
        .record
        .iter()
        .filter(|_| {
            matches!(
                slot.phase,
                Phase::Stopping { .. } | Phase::Unconfirmed { .. }
            )
        })
        .filter(|r| !slot.pending.iter().any(|p| p.run == r.id))
        .map(|r| {
            (
                r.inherits_since_ms.unwrap_or(r.started_ms),
                &r.endpoint,
                &r.binding,
            )
        });
    slot.pending
        .iter()
        .map(|p| (p.since_ms, &p.record.endpoint, &p.binding))
        .chain(held)
        .map(move |(since_ms, endpoint, binding)| {
            let on_current = current.is_none_or(|c| c == binding);
            (
                InterruptedView {
                    endpoint: endpoint.clone(),
                    since_ms,
                    current: on_current,
                },
                on_current,
            )
        })
}

fn interrupted(slot: &Slot, current: Option<&Binding>) -> Vec<InterruptedView> {
    let mut all: Vec<_> = interruptions(slot, current).map(|(view, _)| view).collect();
    // By time, then by endpoint: the order does not depend on the order the entries were made.
    all.sort_by(|a, b| (a.since_ms, &a.endpoint).cmp(&(b.since_ms, &b.endpoint)));
    all
}

fn plan_view(plan: &InstallPlan) -> PlanView {
    let (account, permission) = match plan.privilege {
        Privilege::Root => (
            format!("{} (uid {})", plan.user, plan.uid),
            "Runs as root, the account the host logged in as.".to_owned(),
        ),
        Privilege::Sudo => (
            format!("{} (uid {})", plan.user, plan.uid),
            "Runs through sudo -n, which needs no password for this account.".to_owned(),
        ),
    };
    PlanView {
        update: plan.update.is_some(),
        sessions: plan
            .update
            .as_ref()
            .map_or_else(Vec::new, |u| u.sessions.clone()),
        id: plan.id.to_string(),
        host_label: plan.label.clone(),
        runtime: plan.runtime,
        account,
        permission,
        changes: {
            let mut changes = if let Some(update) = &plan.update {
                format!(
                    "{} will update tmux from package {} to {} and may install required dependencies. Running tmux sessions keep their existing server.",
                    plan.manager.program(),
                    update.installed,
                    update.candidate
                )
            } else {
                plan.manager.changes().to_owned()
            };
            if plan.repair {
                let _ = write!(changes, " {REPAIR_NOTE}");
            }
            changes
        },
        commands: plan.steps.iter().map(display).collect(),
        confirm_name: plan.guard.confirm_name.clone(),
        expires_ms: plan.built_ms + PLAN_TTL_MS,
    }
}

// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The durable record of a run (ADR 0042 amendment, ADR 0043 "The app stops mid-install").
//!
//! A row is written before the first command: host, the plan's argv and digest, the binding the
//! run was claimed under, whether it ran as root, the start time and the phase. It is updated
//! when the run is held (a stop that is not yet known to be complete) and when it ends. The row
//! holds no log text and never syncs.
//!
//! At the next start [`HostInstalls::recover`] reads every row that is not ended. Each becomes an
//! interrupted run in the slot of its host, with its original start time, and keeps that host's
//! install locked until a fresh check reads idle on the recorded binding. Until then the host
//! shows the interrupted run, not the cached state from before it. A record that cannot be read
//! locks every install, because one of them may still be running.

use super::run::Held;
use super::*;
use crate::preflight::CheckObserver;
use std::sync::Weak;

/// The facts of a run that a restart needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunRecord {
    pub id: String,
    pub host: HostRef,
    pub runtime: InstallRuntime,
    /// The effective user, as the dialog shows it.
    pub account: String,
    /// The ordered commands as the dialog shows them.
    pub argv: Vec<String>,
    pub digest: String,
    /// The endpoint identity the run was claimed under.
    pub binding: Binding,
    /// `user@host:port` of that endpoint, as the panel names it. Empty for This computer.
    pub endpoint: String,
    /// The names and the canonical path of the manager the plan ran, joined by `|`: what the stop
    /// check matches a process against beside the step token. Empty for a row written
    /// before this was kept, which falls back to the fixed names.
    pub programs: String,
    /// What the stop check runs by (`sudo` when the run used it, and `sh`, `ps`, `awk`, `id` and
    /// `sleep`, each an absolute path found with a checked chain), as the text of
    /// `Recovery::encode`. Empty for a row from before it was kept: the check then cannot run, and
    /// the slot stays held.
    pub recovery: String,
    /// The token of the step the run recorded as possibly running. It is in that step's command
    /// line, so a check, after a restart too, finds the step in the process list by it. Empty
    /// before any step was prepared.
    pub step_token: String,
    /// When the record of that step was acknowledged by the store, which is before the step is
    /// sent: the step is prepared, and a command may be running from here on.
    pub step_sent_ms: Option<u64>,
    /// When the step was seen to start: its marker arrived or the adapter took it. `None` with a
    /// `step_sent_ms` is a step prepared and not known to have been dispatched.
    pub dispatched_ms: Option<u64>,
    /// The installer ran as root or through `sudo`.
    pub root: bool,
    pub started_ms: u64,
    /// When the interruption this run inherited started: set when the run began while an earlier
    /// interrupted run still awaited a check of its host. The host is unknown since this time
    /// until a check that read the runtimes ends it, whichever row carries it.
    pub inherits_since_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunPhase {
    Running,
    /// Interrupted, the installer not yet known to be gone.
    Held,
    /// Interrupted, the installer gone, and no successful check of the host since: what is
    /// installed there is unknown. The row stays open, so a restart still says so, until a check
    /// that reads the runtimes succeeds.
    AwaitingCheck,
    Ended,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoredOutcome {
    Succeeded,
    Failed,
    Interrupted,
}

/// A run as the store keeps it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredRun {
    pub record: RunRecord,
    pub phase: RunPhase,
    pub outcome: Option<StoredOutcome>,
    /// When the run ended, or, for a run awaiting a check, when its installer was gone.
    pub ended_ms: Option<u64>,
    /// Why a run awaiting a check was interrupted.
    pub why: Option<Interruption>,
}

/// Where runs are kept. A write that fails is an `Err`: a run whose first write fails never starts.
pub trait InstallRuns: Send + Sync + 'static {
    /// Adds or replaces a run by id.
    fn put(&self, run: StoredRun) -> BoxFuture<'_, Result<(), ()>>;
    /// Adds or replaces several runs in one step: all of them or none. A new run's first write
    /// and the close of the interrupted run it supersedes go through here together.
    fn put_all(&self, runs: Vec<StoredRun>) -> BoxFuture<'_, Result<(), ()>>;
    /// Removes every run of `host`, ended or not: the host was deleted.
    fn delete_host(&self, host: &HostRef) -> BoxFuture<'_, Result<(), ()>>;
    /// Every run that is not ended, in the order they were first written (never by the clock). `Err` when the store cannot say.
    fn open(&self) -> BoxFuture<'_, Result<Vec<StoredRun>, ()>>;
}

/// What the store keeps of an outcome.
pub(super) fn stored_outcome(outcome: &Outcome) -> StoredOutcome {
    match outcome {
        Outcome::Succeeded { .. } | Outcome::TooOld { .. } | Outcome::ServerTooOld { .. } => {
            StoredOutcome::Succeeded
        }
        Outcome::Interrupted(_) => StoredOutcome::Interrupted,
        Outcome::CheckFailed | Outcome::Failed { .. } | Outcome::Rejected(_) => {
            StoredOutcome::Failed
        }
    }
}

/// What recovering one run that may still be going leaves to do.
struct Adopted {
    /// The write of its `held` row, when it was found `running`.
    ack: Option<machine::Ack>,
    /// What its watcher needs.
    watcher: (HostRef, PlanId, Held),
    /// An earlier run on the same host that this one displaced from the slot (a damaged record),
    /// with what a watcher of it needs.
    displaced: Option<(HostRef, String, Held)>,
}

impl HostInstalls {
    /// Writes the run before its first command. `false` when the store would not take it: the
    /// run then does not start.
    pub(super) async fn begin_record(&self, host: &HostRef, plan: &InstallPlan) -> bool {
        let record = RunRecord {
            id: plan.id.as_str().to_owned(),
            host: host.clone(),
            runtime: plan.runtime,
            account: format!("{} (uid {})", plan.user, plan.uid),
            argv: plan.steps.iter().map(display).collect(),
            digest: plan.digest.clone(),
            binding: plan.binding.clone(),
            endpoint: plan.endpoint.clone(),
            programs: plan.programs.clone(),
            recovery: plan.recovery.encode(),
            step_token: String::new(),
            step_sent_ms: None,
            dispatched_ms: None,
            // Every install runs as root or through `sudo`: the stop check must see root.
            root: true,
            started_ms: self.clock.unix_ms(),
            inherits_since_ms: None,
        };
        // A run inherits the interruption of its own endpoint only. On the same binding the new
        // row carries the original time and the older row is closed in the same write, so a stop
        // between the two neither loses the interruption (this run's row is open) nor revives a
        // closed one. On another binding nothing is inherited: that interruption stays pending on
        // its own row until a check of its own endpoint ends it.
        //
        // The write is a handoff, and the slot does not say the run owns the row until the store
        // has acknowledged it: the entry stays with the older run's row and names the retry. A
        // check that resolves it meanwhile closes the older row and updates the retry's, queued
        // behind the handoff and dropped by the writer if the handoff failed. A refused handoff
        // leaves everything as it was and the run does not start.
        let (record, ack) = {
            let mut slots = locked(&self.slots);
            let Some(slot) = slots.get_mut(host) else {
                return false;
            };
            let taken = slot
                .pending
                .iter_mut()
                .find(|p| p.binding == plan.binding && !p.closing);
            let mut record = record;
            let mut rows = Vec::new();
            if let Some(entry) = taken {
                record.inherits_since_ms = Some(entry.since_ms);
                entry.handoff = Some(record.clone());
                rows.push(machine::row(
                    record.clone(),
                    RunPhase::Running,
                    None,
                    None,
                    None,
                ));
                rows.push(machine::ended_row(
                    entry.record.clone(),
                    self.clock.unix_ms(),
                ));
            } else {
                rows.push(machine::row(
                    record.clone(),
                    RunPhase::Running,
                    None,
                    None,
                    None,
                ));
            }
            (record, self.queue_atomic(rows))
        };
        let acknowledged = machine::written(ack).await.is_ok();
        let mut slots = locked(&self.slots);
        let Some(slot) = slots.get_mut(host) else {
            return false;
        };
        let handed = slot
            .pending
            .iter_mut()
            .find(|p| p.handoff.as_ref().is_some_and(|h| h.id == record.id));
        if !acknowledged {
            // Nothing was written: the interruption stays with its own run and no claim is made.
            if let Some(entry) = handed {
                entry.handoff = None;
            }
            return false;
        }
        let mut record = record;
        match handed {
            // A check began closing the interruption while the handoff was in flight: it stays
            // with its own row, whose close is queued, and this run carries nothing.
            Some(entry) if entry.closing => {
                entry.handoff = None;
                entry.acked = Some(record.clone());
                record.inherits_since_ms = None;
            }
            Some(entry) => {
                entry.run.clone_from(&record.id);
                entry.record = record.clone();
                entry.handoff = None;
            }
            // A check resolved the interruption while the handoff was in flight, and queued the
            // update of this row that says so.
            None => record.inherits_since_ms = None,
        }
        slot.record = Some(record);
        slot.sent = false;
        true
    }

    /// Where an interruption's entry lives, as a function of its two in-flight writes:
    ///
    /// | handoff (retry's first write) | close (a check resolved it) | entry |
    /// |---|---|---|
    /// | none | acknowledged | gone |
    /// | none | refused | the original row |
    /// | in flight | acknowledged | gone, and the retry's row says it carries nothing |
    /// | in flight | refused | the original row (the retry's write is dropped if it failed) |
    /// | acknowledged before the close began | acknowledged | gone |
    /// | acknowledged before the close began | refused | the retry's row |
    /// | acknowledged while the close is in flight | acknowledged | gone |
    /// | acknowledged while the close is in flight | refused | the retry's row |
    /// | refused | either | the original row |
    ///
    /// An entry is never left under a row that is already ended.
    ///
    /// Ends every interruption that `inventory`, stored by a check that began at `started`,
    /// resolves: on the binding it was read on, after the installer was confirmed gone. Each entry
    /// leaves the slot in the same step that queues the write of its row, so a write decided
    /// earlier (the row that was just opened as awaiting) is ahead of the close in the queue and
    /// can never land after it. A row that is not the current run's is closed as ended; the
    /// current run's own row, if it carried the entry, stays open as what it is without the
    /// inheritance.
    async fn resolve(&self, host: &HostRef, inventory: &HostInventory, started: u64) {
        let (closing, ack) = {
            let mut slots = locked(&self.slots);
            let Some(slot) = slots.get_mut(host) else {
                return;
            };
            // An entry already being closed waits for its own write: this check adds nothing.
            let due: Vec<usize> = slot
                .pending
                .iter()
                .enumerate()
                .filter(|(_, p)| {
                    !p.closing && p.binding == inventory.host_binding && started > p.confirmed_at
                })
                .map(|(i, _)| i)
                .collect();
            let mut rows = Vec::new();
            let mut closing = Vec::new();
            let mut marked = Vec::new();
            for i in due {
                slot.pending[i].closing = true;
                marked.push(i);
                let entry = slot.pending[i].clone();
                closing.push((entry.run.clone(), entry.since_ms, entry.binding.clone()));
                let current = slot
                    .record
                    .as_ref()
                    .is_some_and(|record| record.id == entry.run);
                if current {
                    let phase = match slot.phase {
                        Phase::Running { .. } => RunPhase::Running,
                        Phase::Stopping { .. } | Phase::Unconfirmed { .. } => RunPhase::Held,
                        _ => RunPhase::Ended,
                    };
                    if let Some(record) = slot.record.as_mut() {
                        record.inherits_since_ms = None;
                        let ended = phase == RunPhase::Ended;
                        rows.push(machine::row(
                            record.clone(),
                            phase,
                            ended.then_some(StoredOutcome::Interrupted),
                            ended.then(|| self.clock.unix_ms()),
                            None,
                        ));
                    }
                } else {
                    // The retry's first write is in flight: its row is created carrying the
                    // interruption, so it is updated to say that it carries none. The writer
                    // drops that update if the first write failed.
                    if let Some(mut retry) = entry.handoff {
                        retry.inherits_since_ms = None;
                        rows.push(machine::row(retry, RunPhase::Running, None, None, None));
                    }
                    rows.push(machine::ended_row(entry.record, self.clock.unix_ms()));
                }
            }
            if rows.is_empty() {
                return;
            }
            let (job, ack) = self.queue_numbered(rows);
            for i in marked {
                slot.pending[i].closing_job = Some(job);
            }
            (closing, ack)
        };
        let closed = machine::written(ack).await.is_ok();
        // The entries leave the slot only now that the store has the close. A refused close puts
        // them back to waiting, so the next qualifying check closes them again.
        let mut slots = locked(&self.slots);
        if let Some(slot) = slots.get_mut(host) {
            Self::closed(slot, closing, closed);
        }
    }

    /// Applies how the close of some entries ended to the slot.
    fn closed(slot: &mut Slot, closing: Vec<(String, u64, Binding)>, closed: bool) {
        for (run, since_ms, binding) in closing {
            let Some(at) = slot.pending.iter().position(|p| p.run == run && p.closing) else {
                continue;
            };
            if closed {
                let carried = slot.pending[at].acked.as_ref().map(|a| a.id.clone());
                slot.pending.remove(at);
                // The result of that interruption said the host was unknown. A check has read
                // it since, so the slot no longer holds the result: the record of it stays in
                // its row, and the message comes only from what is still pending.
                // A newer interruption on the same row keeps the result: it is theirs.
                let newer = slot
                    .pending
                    .iter()
                    .any(|p| Some(p.run.as_str()) == carried.as_deref() || p.run == run);
                if !newer
                    && matches!(
                        &slot.phase,
                        Phase::Ended { plan, outcome: Outcome::Interrupted(_) }
                            if plan.as_str() == run || Some(plan.as_str()) == carried.as_deref()
                    )
                    && slot.result_binding.as_ref() == Some(&binding)
                {
                    slot.phase = Phase::Idle;
                    slot.plan = None;
                }
            } else {
                slot.pending[at].closing = false;
                slot.pending[at].closing_job = None;
                // The close failed. The entry goes under the row that carries the interruption
                // now: the retry's when its handoff was acknowledged (the older row is already
                // ended), else the entry's own.
                let carrier = slot.pending[at].acked.take();
                // The retry that carried it has since ended with an interruption of its own,
                // which shows this one's history: this entry is that one now.
                if let Some(retry) = &carrier
                    && slot.pending.iter().any(|p| p.run == retry.id)
                {
                    slot.pending.remove(at);
                } else if let Some(retry) = carrier {
                    slot.pending[at].run.clone_from(&retry.id);
                    slot.pending[at].record = retry.clone();
                    if let Some(record) = slot.record.as_mut().filter(|r| r.id == retry.id) {
                        record.inherits_since_ms = Some(since_ms);
                    }
                } else if let Some(record) = slot.record.as_mut().filter(|r| r.id == run) {
                    record.inherits_since_ms = Some(since_ms);
                }
            }
        }
    }

    /// Reads the runs a stop left open and holds each host's slot for them. Call it once at
    /// start, before any plan. A run found `running` is written back as `held`.
    ///
    /// The slot's phase belongs to the run whose installer may still be going (`running` or
    /// `held`), and each interruption that only awaits a check becomes a pending entry on its own
    /// binding. The two kinds are applied in two passes, so the result does not depend on the order
    /// the rows come in: an awaiting row never replaces a run that may still be going, whichever
    /// endpoint it is for. Among rows of the same kind the store's order (the order the runs were
    /// first written, never the wall clock) decides which one the slot shows.
    ///
    /// An unreadable record locks every install ([`Refusal::RecordUnavailable`]): a run may still
    /// be going and Tauminus cannot say where. O(open runs) reads and writes.
    pub async fn recover(self: &Arc<Self>) {
        let Ok(open) = self.runs.open().await else {
            self.recovery_failed
                .store(true, std::sync::atomic::Ordering::SeqCst);
            return;
        };
        let (awaiting, active): (Vec<_>, Vec<_>) = open
            .into_iter()
            .partition(|stored| stored.phase == RunPhase::AwaitingCheck);
        let mut acks = Vec::new();
        let mut watchers = Vec::new();
        let mut displaced = Vec::new();
        for stored in active {
            let adopted = self.adopt_active(stored);
            acks.extend(adopted.ack);
            watchers.push(adopted.watcher);
            displaced.extend(adopted.displaced);
        }
        for stored in awaiting {
            self.adopt_awaiting(stored);
        }
        for ack in acks {
            let _ = machine::written(ack).await;
        }
        for (host, run, held) in displaced {
            let installs = Arc::clone(self);
            tokio::spawn(async move { installs.watch_displaced(&host, &run, held).await });
        }
        for (host, plan, held) in watchers {
            let installs = Arc::clone(self);
            tokio::spawn(async move { installs.watch_held(&host, &plan, held).await });
        }
    }

    /// One run that may still be going becomes the phase of its host's slot. Returns the write
    /// of its `held` row, when it was found `running`, and what its watcher needs.
    fn adopt_active(&self, stored: StoredRun) -> Adopted {
        let record = stored.record;
        let host = record.host.clone();
        let plan = PlanId::new(record.id.clone());
        let held = Held {
            binding: record.binding.clone(),
            root: record.root,
            programs: record.programs.clone(),
            recovery: Recovery::decode(&record.recovery),
            // The step the record kept as possibly running: found by its token, sent or not.
            token: record.step_token.clone(),
        };
        let mut slots = locked(&self.slots);
        let slot = slots.entry(host.clone()).or_insert_with(Slot::new);
        // A host with two runs that may still go is damage: the later one shows, and the earlier
        // one stays pending on its own row.
        let mut displaced = None;
        if let (Phase::Unconfirmed { .. }, Some(shown)) = (&slot.phase, slot.record.clone())
            && !slot.pending.iter().any(|p| p.run == shown.id)
        {
            displaced = Some((
                host.clone(),
                shown.id.clone(),
                Held {
                    binding: shown.binding.clone(),
                    root: shown.root,
                    programs: shown.programs.clone(),
                    recovery: Recovery::decode(&shown.recovery),
                    token: shown.step_token.clone(),
                },
            ));
            slot.pending.push(Pending {
                run: shown.id.clone(),
                binding: shown.binding.clone(),
                since_ms: shown.inherits_since_ms.unwrap_or(shown.started_ms),
                why: Interruption::AppClosed,
                confirmed_at: u64::MAX,
                record: shown,
                handoff: None,
                closing: false,
                acked: None,
                closing_job: None,
            });
        }
        slot.phase = Phase::Unconfirmed {
            plan: plan.clone(),
            binding: record.binding.clone(),
            why: Interruption::AppClosed,
        };
        slot.plan = None;
        slot.record = Some(record.clone());
        slot.result_binding = Some(record.binding.clone());
        slot.sent = true;
        // A retry that inherited an interruption carries it on: the host stays unknown since the
        // original time, and no check can end it before the installer is confirmed gone.
        slot.pending.retain(|p| p.run != record.id);
        if let Some(since_ms) = record.inherits_since_ms {
            slot.pending.push(Pending {
                run: record.id.clone(),
                binding: record.binding.clone(),
                since_ms,
                why: Interruption::AppClosed,
                confirmed_at: u64::MAX,
                record: record.clone(),
                handoff: None,
                closing: false,
                acked: None,
                closing_job: None,
            });
        }
        slot.step = None;
        slot.stop = None;
        slot.committing = false;
        let ack = (stored.phase == RunPhase::Running)
            .then(|| self.queue(vec![machine::row(record, RunPhase::Held, None, None, None)]));
        Adopted {
            ack,
            watcher: (host, plan, held),
            displaced,
        }
    }

    /// One interruption that only awaits a check becomes a pending entry on its own binding. The
    /// host shows the interrupted run with its original time until a check succeeds, but only a
    /// slot that holds no run shows it: one that holds a run keeps that run.
    fn adopt_awaiting(&self, stored: StoredRun) {
        let record = stored.record;
        let why = stored.why.unwrap_or(Interruption::AppClosed);
        let mut slots = locked(&self.slots);
        let slot = slots.entry(record.host.clone()).or_insert_with(Slot::new);
        if !slot.phase.holds_slot() {
            slot.result_binding = Some(record.binding.clone());
            slot.phase = Phase::Ended {
                plan: PlanId::new(record.id.clone()),
                outcome: Outcome::Interrupted(why),
            };
            slot.plan = None;
            slot.record = None;
            slot.step = None;
            slot.stop = None;
            slot.committing = false;
        }
        // Found already gone: every check of this process begins after that.
        slot.pending.retain(|p| p.run != record.id);
        slot.pending.push(Pending {
            run: record.id.clone(),
            binding: record.binding.clone(),
            since_ms: record.inherits_since_ms.unwrap_or(record.started_ms),
            why,
            confirmed_at: 0,
            record,
            handoff: None,
            closing: false,
            acked: None,
            closing_job: None,
        });
    }

    /// Makes this the observer of the checks of the host: a successful check of the runtimes
    /// closes the row of a run that awaited one.
    pub fn observe_checks(self: &Arc<Self>) {
        self.preflight
            .observe(Arc::downgrade(self) as Weak<dyn CheckObserver>);
    }
}

impl CheckObserver for HostInstalls {
    /// A check stored `inventory` for `host`. It ends the unknown state of an interrupted run
    /// when it read the runtimes on the endpoint the run was claimed under AND began sampling
    /// after the installer was confirmed gone. A failed or partial check, another endpoint, a
    /// check that began earlier and one that sampled while the installer still ran do not.
    fn checked<'a>(
        &'a self,
        host: &'a HostRef,
        inventory: &'a HostInventory,
        started: u64,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let read = inventory
                .probe("runtimes")
                .is_some_and(|p| matches!(p.status, CheckStatus::Found | CheckStatus::NotFound));
            if read {
                self.resolve(host, inventory, started).await;
            }
        })
    }
}

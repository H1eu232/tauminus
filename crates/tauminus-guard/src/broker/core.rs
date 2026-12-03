// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The broker's rules with no I/O and no clock of its own: every input
//! carries the time, every effect is an [`Output`] the runtime carries out.
//! ADR 0045 sections "Messages from the desktop to the broker", "The
//! broker's evaluation", "Held calls", "Deadlines" and "Limits".
//!
//! Invariants:
//! - A call allows only on a verdict of the current snapshot with no
//!   finding, or on an `answer` with its id and the current revision.
//! - Every other end of a call denies it, and a call ends once.
//! - At most 16 calls are held and at most 4 per agent are queued or
//!   evaluated; one evaluation runs at a time.
//!
//! Every input costs O(1) amortized plus O(c) for c ≤ 32 open calls on a
//! policy change, an unregister or a tick.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tauminus_domain::{CheckFailure, Decision, Policy, PolicyRevision, Verdict, agent_decision};

use crate::reason::Reason;
use crate::spool::Batch;
use crate::wire::{
    CallFields, Choice, FromDesktop, Key, Outcome, PROTOCOL, Reply, Request, ToDesktop, WireFinding,
};

/// No frame from the desktop for this long ends the broker.
pub(crate) const LOSS: Duration = Duration::from_secs(15);
/// From the request read to the verdict sent or the `held` frame written.
/// How long a comparison of the helper binary may run before the broker
/// ends: a stalled folder must not leave the broker vouching for a binary it
/// cannot read.
pub(crate) const HELPER_CHECK: Duration = Duration::from_secs(5);
pub(crate) const EVALUATION: Duration = Duration::from_secs(3);
/// From the `held` frame written to the answer.
pub(crate) const HOLD: Duration = Duration::from_secs(300);
pub(crate) const MAX_HELD: usize = 16;
pub(crate) const MAX_PER_AGENT: usize = 4;
pub(crate) const MAX_AGENTS: usize = 256;
/// Heartbeats between two drains of the spool: every 60 s at one per 5 s.
pub(crate) const DRAIN_EVERY: u64 = 12;

/// One accepted connection.
pub(crate) type ConnId = u64;

/// Why the broker ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Exit {
    /// End of file on stdin: the desktop closed the channel.
    EndOfInput,
    /// A failure with an `error` code, sent before the broker exits.
    Error(&'static str),
}

#[derive(Debug)]
pub(crate) enum Output {
    Desktop(ToDesktop),
    /// The verdict for a connection, which then closes.
    Reply(ConnId, Reply),
    /// Run `Policy::check` on the worker and report with
    /// [`Core::evaluated`].
    Evaluate {
        id: u64,
        policy: Arc<Policy>,
        command: Arc<str>,
    },
    /// Take the broker's lock and bind; report with [`Core::bound`].
    StartLock,
    /// Read the next spool batch; report with [`Core::drained`].
    Drain,
    /// Remove acknowledged records; report with [`Core::acknowledged`].
    Acknowledge {
        epoch: Key,
        upto: u64,
    },
    /// Compare the helper binary with the one the broker started from.
    CheckHelper,
    Exit(Exit),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// Refused before it was queued.
    New,
    Queued,
    Evaluating,
    Held {
        since: Instant,
    },
}

#[derive(Debug)]
struct Call {
    conn: ConnId,
    agent: Key,
    session: Option<Key>,
    cwd: Arc<str>,
    command: Arc<str>,
    read_at: Instant,
    state: State,
    /// The revision of the snapshot its verdict used, 0 before one.
    revision: u64,
    findings: Vec<WireFinding>,
}

#[derive(Debug)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent flags of one state machine"
)]
pub(crate) struct Core {
    /// The `hello` answer, sent once.
    hello: Option<ToDesktop>,
    bound: bool,
    snapshot: Option<Arc<Policy>>,
    /// The snapshot's revision, 0 before the first `policy` frame.
    revision: u64,
    agents: HashMap<Key, Option<Key>>,
    calls: HashMap<u64, Call>,
    by_conn: HashMap<ConnId, u64>,
    /// Queued calls per agent, and the agents with a queued call in round
    /// robin order.
    queues: HashMap<Key, VecDeque<u64>>,
    order: VecDeque<Key>,
    /// Calls queued or evaluated per agent.
    busy: HashMap<Key, usize>,
    worker_busy: bool,
    held: usize,
    next_id: u64,
    last_frame: Instant,
    /// When the comparison of the helper binary that is still running was
    /// asked for.
    helper_pending: Option<Instant>,
    heartbeats: u64,
    draining: bool,
    /// The `spooled` frame that waits for its `spool-ack`.
    spool_sent: Option<(Key, u64)>,
    exited: bool,
    out: Vec<Output>,
}

impl Core {
    /// A broker started at `now` that answers the desktop's `hello` with
    /// `hello`.
    pub(crate) fn new(now: Instant, hello: ToDesktop) -> Self {
        Self {
            hello: Some(hello),
            bound: false,
            snapshot: None,
            revision: 0,
            agents: HashMap::new(),
            calls: HashMap::new(),
            by_conn: HashMap::new(),
            queues: HashMap::new(),
            order: VecDeque::new(),
            busy: HashMap::new(),
            worker_busy: false,
            held: 0,
            next_id: 1,
            last_frame: now,
            helper_pending: None,
            heartbeats: 0,
            draining: false,
            spool_sent: None,
            exited: false,
            out: Vec::new(),
        }
    }

    pub(crate) fn take(&mut self) -> Vec<Output> {
        std::mem::take(&mut self.out)
    }

    pub(crate) fn exited(&self) -> bool {
        self.exited
    }

    /// The earliest time [`Core::tick`] has something to do.
    pub(crate) fn next_deadline(&self) -> Instant {
        let calls = self.calls.values().map(|call| match call.state {
            State::New | State::Queued | State::Evaluating => call.read_at + EVALUATION,
            State::Held { since } => since + HOLD,
        });
        let helper = self.helper_pending.map(|since| since + HELPER_CHECK);
        calls
            .chain(helper)
            .fold(self.last_frame + LOSS, Instant::min)
    }

    /// A frame from the desktop, read at `now`.
    pub(crate) fn desktop(&mut self, now: Instant, frame: FromDesktop) {
        // A frame read after the loss deadline, before the timer woke, does
        // not revive the broker.
        self.tick(now);
        if self.exited {
            return;
        }
        self.last_frame = now;
        if let Some(hello) = self.hello.take() {
            match frame {
                FromDesktop::Hello { protocol } if protocol.0 == PROTOCOL => {
                    self.out.push(Output::Desktop(hello));
                    self.out.push(Output::StartLock);
                }
                _ => self.exit(Exit::Error("protocol-error")),
            }
            return;
        }
        match frame {
            FromDesktop::Hello { .. } => self.exit(Exit::Error("protocol-error")),
            FromDesktop::Policy {
                revision,
                active,
                allow,
                deny,
            } => match crate::wire::policy(revision, active, &allow, &deny) {
                Some(policy) if revision.0 > self.revision => self.apply(policy),
                _ => self.exit(Exit::Error("protocol-error")),
            },
            FromDesktop::Heartbeat { seq, revision } => {
                if revision.0 != self.revision {
                    self.exit(Exit::Error("protocol-error"));
                    return;
                }
                self.out
                    .push(Output::Desktop(ToDesktop::Heartbeat { seq: seq.0 }));
                self.ask_helper_check(now);
                self.heartbeats += 1;
                if self.heartbeats.is_multiple_of(DRAIN_EVERY) {
                    self.drain();
                }
            }
            FromDesktop::Register {
                agent,
                session,
                _name: _,
            } => {
                if !self.agents.contains_key(&agent) && self.agents.len() >= MAX_AGENTS {
                    self.out.push(Output::Desktop(ToDesktop::RegisterRefused {
                        agent,
                        reason: "too-many-agents",
                    }));
                } else {
                    self.agents.insert(agent.clone(), session);
                    self.out
                        .push(Output::Desktop(ToDesktop::Registered { agent }));
                }
            }
            FromDesktop::Unregister { agent } => {
                self.agents.remove(&agent);
                let ids: Vec<u64> = self
                    .calls
                    .iter()
                    .filter(|(_, call)| call.agent == agent)
                    .map(|(id, _)| *id)
                    .collect();
                for id in ids {
                    self.deny(id, Reason::AgentEnded);
                }
                self.dispatch();
            }
            FromDesktop::Answer {
                id,
                revision,
                decision,
            } => {
                let held = self
                    .calls
                    .get(&id.0)
                    .is_some_and(|call| matches!(call.state, State::Held { .. }));
                if !held {
                    // The call may have ended already.
                    return;
                }
                match decision {
                    _ if revision.0 != self.revision => self.deny(id.0, Reason::PolicyChanged),
                    Choice::Allow => self.allow(id.0),
                    Choice::Deny => self.deny(id.0, Reason::DeniedByUser),
                }
            }
            FromDesktop::SpoolAck { epoch, upto } => {
                if self.spool_sent.as_ref() != Some(&(epoch.clone(), upto.0)) {
                    self.exit(Exit::Error("protocol-error"));
                    return;
                }
                self.spool_sent = None;
                self.draining = true;
                self.out.push(Output::Acknowledge {
                    epoch,
                    upto: upto.0,
                });
            }
        }
    }

    /// A new snapshot. Held calls end with `policy-changed`: an approval
    /// of one revision never covers another (27-R5).
    fn apply(&mut self, policy: Policy) {
        self.revision = policy.revision.get();
        self.snapshot = Some(Arc::new(policy));
        self.out.push(Output::Desktop(ToDesktop::Applied {
            revision: self.revision,
        }));
        let held: Vec<u64> = self
            .calls
            .iter()
            .filter(|(_, call)| matches!(call.state, State::Held { .. }))
            .map(|(id, _)| *id)
            .collect();
        for id in held {
            self.deny(id, Reason::PolicyChanged);
        }
    }

    /// The broker holds its lock and has bound `socket`.
    pub(crate) fn bound(&mut self, socket: String) {
        if self.exited {
            return;
        }
        self.bound = true;
        self.out.push(Output::Desktop(ToDesktop::Bound { socket }));
        self.drain();
    }

    fn drain(&mut self) {
        if self.bound && !self.draining && self.spool_sent.is_none() {
            self.draining = true;
            self.out.push(Output::Drain);
        }
    }

    /// The result of [`Output::Drain`].
    pub(crate) fn drained(&mut self, batch: Option<Batch>) {
        self.draining = false;
        if self.exited {
            return;
        }
        if let Some(batch) = batch {
            self.spool_sent = Some((batch.epoch.clone(), batch.upto));
            self.out.push(Output::Desktop(ToDesktop::Spooled {
                epoch: batch.epoch,
                records: batch.records,
                dropped: batch.dropped,
                upto: batch.upto,
            }));
        }
    }

    /// The result of [`Output::Acknowledge`]: `Some(true)` when records
    /// remain, `None` when the lock was not taken.
    pub(crate) fn acknowledged(&mut self, remaining: Option<bool>) {
        self.draining = false;
        if remaining == Some(true) {
            self.drain();
        }
    }

    /// A request read at `read_at`, handled at `now`. Deadlines that passed
    /// by `now` run first, so no probe or call is answered after the loss
    /// deadline.
    pub(crate) fn request(
        &mut self,
        now: Instant,
        read_at: Instant,
        conn: ConnId,
        request: Request,
    ) {
        self.tick(now);
        if self.exited {
            return;
        }
        match request {
            Request::Probe {
                protocol,
                agent,
                session,
            } => {
                let reply = if protocol.0 != PROTOCOL {
                    Reply::deny(Reason::ProtocolMismatch)
                } else if self.agents.get(&agent) == Some(&session) {
                    self.out.push(Output::Desktop(ToDesktop::Probe { agent }));
                    Reply::allow()
                } else {
                    Reply::deny(Reason::UnknownAgent)
                };
                self.out.push(Output::Reply(conn, reply));
            }
            Request::Check {
                protocol,
                agent,
                session,
                cwd,
                command,
            } => {
                let id = self.next_id;
                self.next_id += 1;
                let registered = self.agents.get(&agent) == Some(&session);
                self.calls.insert(
                    id,
                    Call {
                        conn,
                        agent: agent.clone(),
                        session,
                        cwd: cwd.into_string().into(),
                        command: command.into_string().into(),
                        read_at,
                        state: State::New,
                        revision: self.revision,
                        findings: Vec::new(),
                    },
                );
                self.by_conn.insert(conn, id);
                let refusal = if protocol.0 != PROTOCOL {
                    Some(Reason::ProtocolMismatch)
                } else if !registered {
                    Some(Reason::UnknownAgent)
                } else if self.snapshot.is_none() {
                    Some(Reason::PolicyUnavailable)
                } else if self.busy.get(&agent).copied().unwrap_or(0) >= MAX_PER_AGENT {
                    Some(Reason::AgentBusy)
                } else {
                    None
                };
                if let Some(reason) = refusal {
                    self.deny(id, reason);
                    return;
                }
                if let Some(call) = self.calls.get_mut(&id) {
                    call.state = State::Queued;
                }
                *self.busy.entry(agent.clone()).or_insert(0) += 1;
                let queue = self.queues.entry(agent.clone()).or_default();
                if queue.is_empty() {
                    self.order.push_back(agent);
                }
                queue.push_back(id);
                self.dispatch();
            }
        }
    }

    /// The check's connection closed before its verdict, seen at `now`.
    /// Deadlines run first, so a call whose own deadline had passed ends
    /// with that reason and not with `client-gone`.
    pub(crate) fn closed(&mut self, now: Instant, conn: ConnId) {
        self.tick(now);
        if let Some(&id) = self.by_conn.get(&conn) {
            self.deny(id, Reason::ClientGone);
            self.dispatch();
        }
    }

    /// One comparison of the helper binary at a time: a heartbeat asks for
    /// the next one when the last has finished.
    fn ask_helper_check(&mut self, now: Instant) {
        if self.helper_pending.is_none() {
            self.helper_pending = Some(now);
            self.out.push(Output::CheckHelper);
        }
    }

    /// The comparison of the helper binary finished and found it unchanged,
    /// and the report was handled at `now`. Deadlines run first: a report
    /// that comes at or after the comparison's own deadline, before the
    /// timer ran, still ends the broker.
    pub(crate) fn helper_checked(&mut self, now: Instant) {
        self.tick(now);
        self.helper_pending = None;
    }

    /// The worker's result for call `id`, made with snapshot `revision`.
    pub(crate) fn evaluated(
        &mut self,
        now: Instant,
        id: u64,
        revision: u64,
        result: Result<&Verdict, CheckFailure>,
    ) {
        self.worker_busy = false;
        // Deadlines that passed by `now` run first: a result at or after the
        // evaluation or loss deadline finds its call ended, so it cannot
        // allow it.
        self.tick(now);
        if self.exited {
            return;
        }
        let Some(call) = self.calls.get_mut(&id) else {
            self.dispatch();
            return;
        };
        if call.state != State::Evaluating {
            self.dispatch();
            return;
        }
        if revision != self.revision {
            // A `policy` frame came first: check again against the new
            // snapshot, inside the same deadline.
            call.state = State::Queued;
            let agent = call.agent.clone();
            let queue = self.queues.entry(agent.clone()).or_default();
            if queue.is_empty() {
                self.order.push_front(agent);
            }
            queue.push_front(id);
            self.dispatch();
            return;
        }
        call.revision = revision;
        if let Ok(verdict) = result {
            call.findings = verdict
                .findings
                .iter()
                .map(|finding| WireFinding {
                    rule: finding.rule.id(),
                    command: finding.command.clone(),
                })
                .collect();
        }
        let current = PolicyRevision::new(self.revision).unwrap_or(PolicyRevision::FIRST);
        let decision = agent_decision(result, current);
        match decision {
            Decision::Allow => self.allow(id),
            Decision::Deny(reason) => self.deny(id, reason.into()),
            Decision::Ask(_) if self.held >= MAX_HELD => self.deny(id, Reason::TooManyHeld),
            Decision::Ask(_) => self.hold(now, id),
        }
        self.dispatch();
    }

    fn hold(&mut self, now: Instant, id: u64) {
        let Some(call) = self.calls.get_mut(&id) else {
            return;
        };
        call.state = State::Held { since: now };
        let agent = call.agent.clone();
        let fields = fields(id, call);
        self.release(&agent);
        self.held += 1;
        self.out.push(Output::Desktop(ToDesktop::Held(fields)));
    }

    /// Ends deadlines that passed by `now`. O(c) for c ≤ 32 open calls.
    pub(crate) fn tick(&mut self, now: Instant) {
        if self.exited {
            return;
        }
        if now.saturating_duration_since(self.last_frame) >= LOSS {
            self.exit(Exit::Error("heartbeat-lost"));
            return;
        }
        if let Some(since) = self.helper_pending
            && now.saturating_duration_since(since) >= HELPER_CHECK
        {
            self.exit(Exit::Error("helper-changed"));
            return;
        }
        let expired: Vec<(u64, Reason)> = self
            .calls
            .iter()
            .filter_map(|(id, call)| match call.state {
                State::New | State::Queued | State::Evaluating
                    if now.saturating_duration_since(call.read_at) >= EVALUATION =>
                {
                    Some((*id, Reason::CheckTimeout))
                }
                State::Held { since } if now.saturating_duration_since(since) >= HOLD => {
                    Some((*id, Reason::NoAnswer))
                }
                _ => None,
            })
            .collect();
        for (id, reason) in expired {
            self.deny(id, reason);
        }
        self.dispatch();
    }

    /// Ends the broker. Held calls get no verdict: the process exits, their
    /// checks see the connection close and deny `no-verdict`, which they
    /// spool, since no `call` record can reach the desktop any more.
    pub(crate) fn exit(&mut self, exit: Exit) {
        if !self.exited {
            self.exited = true;
            self.out.push(Output::Exit(exit));
        }
    }

    /// Starts the next queued call when the worker is free, taking agents
    /// in turn. O(1) amortized.
    fn dispatch(&mut self) {
        if self.worker_busy || self.exited {
            return;
        }
        let Some(policy) = self.snapshot.clone() else {
            return;
        };
        while let Some(agent) = self.order.pop_front() {
            let Some(queue) = self.queues.get_mut(&agent) else {
                continue;
            };
            let Some(id) = queue.pop_front() else {
                self.queues.remove(&agent);
                continue;
            };
            if queue.is_empty() {
                self.queues.remove(&agent);
            } else {
                self.order.push_back(agent);
            }
            let Some(call) = self.calls.get_mut(&id) else {
                continue;
            };
            call.state = State::Evaluating;
            self.worker_busy = true;
            self.out.push(Output::Evaluate {
                id,
                policy,
                command: Arc::clone(&call.command),
            });
            return;
        }
    }

    fn allow(&mut self, id: u64) {
        self.end(id, None);
    }

    fn deny(&mut self, id: u64, reason: Reason) {
        self.end(id, Some(reason));
    }

    /// Ends call `id`: allows it when `reason` is `None`, denies it
    /// otherwise. Sends the `cancelled` frame for a held call that was not
    /// allowed, the `call` record, then the verdict unless its client is
    /// gone.
    fn end(&mut self, id: u64, reason: Option<Reason>) {
        let Some(call) = self.calls.remove(&id) else {
            return;
        };
        self.by_conn.remove(&call.conn);
        match call.state {
            State::New => {}
            State::Queued => {
                self.unqueue(&call.agent, id);
                self.release(&call.agent);
            }
            State::Evaluating => self.release(&call.agent),
            State::Held { .. } => self.held -= 1,
        }
        let was_held = matches!(call.state, State::Held { .. });
        if was_held && let Some(reason) = reason {
            self.out.push(Output::Desktop(ToDesktop::Cancelled {
                id,
                reason: reason.id(),
            }));
        }
        // The record goes out before the verdict, so the runtime can turn
        // an allow into a deny when the record could not be queued.
        self.out.push(Output::Desktop(ToDesktop::Call {
            call: fields(id, &call),
            outcome: if reason.is_none() {
                Outcome::Allowed
            } else {
                Outcome::Denied
            },
            reason: reason.map_or("", Reason::id),
        }));
        if reason != Some(Reason::ClientGone) {
            let reply = reason.map_or_else(Reply::allow, Reply::deny);
            self.out.push(Output::Reply(call.conn, reply));
        }
    }

    fn unqueue(&mut self, agent: &Key, id: u64) {
        if let Some(queue) = self.queues.get_mut(agent) {
            queue.retain(|queued| *queued != id);
            if queue.is_empty() {
                self.queues.remove(agent);
                self.order.retain(|other| other != agent);
            }
        }
    }

    fn release(&mut self, agent: &Key) {
        if let Some(count) = self.busy.get_mut(agent) {
            *count -= 1;
            if *count == 0 {
                self.busy.remove(agent);
            }
        }
    }
}

fn fields(id: u64, call: &Call) -> CallFields {
    CallFields {
        id,
        revision: call.revision,
        agent: call.agent.clone(),
        session: call.session.clone(),
        cwd: call.cwd.to_string(),
        command: call.command.to_string(),
        findings: call.findings.clone(),
    }
}

#[cfg(test)]
mod tests;

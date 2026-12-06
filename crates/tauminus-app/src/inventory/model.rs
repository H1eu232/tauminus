// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! What a scan finds and what the inventory keeps of it (spec 6.1, ADR 0044).
//!
//! Invariants of [`HostSessions`], each tested in `tests.rs`:
//!
//! 1. A successful merge ([`HostSessions::apply_success`]) leaves exactly the
//!    sessions the scan listed. A session of the previous list that the scan
//!    lists again keeps its key and its place in the list and takes the new
//!    name, windows and panes (a rename updates in place). Keys the scan lists
//!    for the first time go last, in scan order. A key the scan no longer
//!    lists is dropped: the host said it is gone.
//!
//!    A merge replaces the sessions of the runtimes its read covers and no
//!    others. The exec scan covers every runtime but Herdr, and a Herdr read
//!    ([`HostSessions::apply_runtime`]) covers Herdr only, so neither read
//!    drops what the other found.
//!
//!    A Herdr read that fails ([`HostSessions::apply_runtime_failure`])
//!    keeps the Herdr sessions and marks the Herdr fact unconfirmed: what was
//!    read before is still listed, and never reads as running.
//! 2. A failed scan ([`HostSessions::apply_failure`]) changes the failure and
//!    nothing else: the sessions, the runtimes, the skipped count and the
//!    time of the last good scan stay as they were.
//! 3. A reason is one of [`Reason`], a closed set with fixed messages. Nothing
//!    a host printed becomes part of one.
//! 4. [`HostSessions::sessions`] never holds two records with one key.
//!
//! Cost: a merge is O(P + S) for P previous and S scanned sessions, with one
//! hash map keyed by [`SessionKey`].

use std::collections::HashMap;
use std::fmt;

use tauminus_domain::{DiscoveredSession, RuntimeKind, SessionKey};

/// Bytes of one scan's output, enforced while it is read (ADR 0044).
pub const MAX_OUTPUT: usize = 8 * 1024 * 1024;
/// Lines of one scan's output.
pub const MAX_LINES: usize = 20_000;
/// Characters of a session or window name that are kept.
pub const MAX_NAME_CHARS: usize = 128;
/// Panes kept for one window.
pub const MAX_PANES_PER_WINDOW: usize = 64;

/// Why a scan did not produce a list. The closed set: each code has one fixed
/// message and nothing a host or a program wrote is part of either.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Reason {
    Unreachable,
    NotConnected,
    ConnectFailed,
    TimedOut,
    NotStarted,
    /// More than [`MAX_OUTPUT`] bytes or [`MAX_LINES`] lines.
    Overflow,
    /// The output did not have the shape of a scan, or contradicted itself.
    BadOutput,
    /// The scan or tmux exited with an error that is not "no server".
    RuntimeFailed,
    Unsupported,
    /// The list was valid but does not fit in what is stored.
    TooLarge,
}

impl Reason {
    /// Every code, for the tests of the closed set.
    pub const ALL: [Self; 10] = [
        Self::Unreachable,
        Self::NotConnected,
        Self::ConnectFailed,
        Self::TimedOut,
        Self::NotStarted,
        Self::Overflow,
        Self::BadOutput,
        Self::RuntimeFailed,
        Self::Unsupported,
        Self::TooLarge,
    ];

    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Unreachable => "unreachable",
            Self::NotConnected => "not-connected",
            Self::ConnectFailed => "connect-failed",
            Self::TimedOut => "timed-out",
            Self::NotStarted => "not-started",
            Self::Overflow => "overflow",
            Self::BadOutput => "bad-output",
            Self::RuntimeFailed => "runtime-failed",
            Self::Unsupported => "unsupported",
            Self::TooLarge => "too-large",
        }
    }

    #[must_use]
    pub fn from_code(code: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|reason| reason.code() == code)
    }

    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::Unreachable => "The host could not be reached",
            Self::NotConnected => "Not connected",
            Self::ConnectFailed => "The connection could not be opened",
            Self::TimedOut => "The host did not answer within 15 s",
            Self::NotStarted => "The scan could not be started on the host",
            Self::Overflow => "The session list is larger than 8 MiB or 20 000 lines",
            Self::BadOutput => "The host answered in a form that could not be read",
            Self::RuntimeFailed => "tmux exited with an error",
            Self::Unsupported => "Scanning sessions is not supported on this host",
            Self::TooLarge => "The session list is too large to keep",
        }
    }
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

/// What the scan saw of one runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeState {
    Running,
    /// Installed, no server. Not an error and not a failed scan.
    NotRunning,
    Absent,
    /// Running, with a protocol or version outside the supported range
    /// (ADR 0044). The fact's `version` says which.
    NeedsUpdate,
    /// Its last read failed: the sessions kept are from an earlier read, and
    /// nothing says they still run. Never shown as running.
    Unconfirmed,
}

impl RuntimeState {
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::NotRunning => "not-running",
            Self::Absent => "absent",
            Self::NeedsUpdate => "needs-update",
            Self::Unconfirmed => "unconfirmed",
        }
    }

    #[must_use]
    pub fn from_code(code: &str) -> Option<Self> {
        [
            Self::Running,
            Self::NotRunning,
            Self::Absent,
            Self::NeedsUpdate,
            Self::Unconfirmed,
        ]
        .into_iter()
        .find(|state| state.code() == code)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeFact {
    pub kind: RuntimeKind,
    pub state: RuntimeState,
    /// A version token such as `3.4`, after the shape filter of the adapter.
    pub version: Option<String>,
    /// When this runtime was last read, failed reads included: the time of
    /// this fact, which may be newer than the exec scan's when the exec scan
    /// failed beside a Herdr read. `None` until a scan records it, and in
    /// rows written before it.
    pub observed_ms: Option<i64>,
    /// Whether this observation accounted for every session identity of this runtime.
    pub session_list_complete: Option<bool>,
}

/// One pane, with the directory it started in and the one it is in now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneRecord {
    /// Index of the window the pane is in.
    pub window: u32,
    /// The runtime's id of the pane, such as `%3`.
    pub id: String,
    pub pid: u32,
    pub dead: bool,
    pub start_dir: Option<String>,
    pub current_dir: Option<String>,
}

/// A session as the inventory keeps it: what placement needs
/// ([`DiscoveredSession`]) and what verification and display need.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRecord {
    pub session: DiscoveredSession,
    /// `#{session_created}`, the second fact beside the key (ADR 0044).
    pub witness: u64,
    /// Clients attached to the session when it was scanned.
    pub attached: u32,
    pub panes: Vec<PaneRecord>,
    /// The Herdr space of a Herdr terminal, from its `herdr.space` label.
    pub space: Option<String>,
    /// The runtime listed the session and nothing else about it could be
    /// read. It is listed so it can still be attached by hand (6.4-R5).
    pub metadata_unavailable: bool,
}

/// What one scan produced.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ScanFacts {
    pub runtimes: Vec<RuntimeFact>,
    pub sessions: Vec<SessionRecord>,
    /// Lines or fields the parser could not read and left out.
    pub skipped: u32,
}

/// How the last scan failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Failure {
    pub reason: Reason,
    pub at_ms: i64,
}

/// Everything the inventory knows of one host's sessions.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HostSessions {
    /// The login the facts were observed under. Facts for another binding are
    /// never returned.
    pub binding: Option<String>,
    /// When the last successful scan ended.
    pub scanned_ms: Option<i64>,
    pub runtimes: Vec<RuntimeFact>,
    pub sessions: Vec<SessionRecord>,
    pub skipped: u32,
    pub failure: Option<Failure>,
}

impl HostSessions {
    #[must_use]
    pub fn empty(binding: Option<String>) -> Self {
        Self {
            binding,
            ..Self::default()
        }
    }

    /// Replaces the lists of every runtime but Herdr with the exec scan's,
    /// keeping the place of each key that was there before. Returns how many
    /// keys are new. Invariant 1.
    ///
    /// A key that `facts` lists twice keeps its last record, so invariant 4
    /// holds for any input; the adapter refuses such a listing before.
    pub fn apply_success(&mut self, facts: ScanFacts, now_ms: i64) -> u32 {
        let exec = |kind: RuntimeKind| kind != RuntimeKind::Herdr;
        let new = self.replace(exec, facts.sessions);
        let mut runtimes: Vec<RuntimeFact> = facts
            .runtimes
            .into_iter()
            .filter(|r| exec(r.kind))
            .map(|r| RuntimeFact {
                observed_ms: Some(now_ms),
                ..r
            })
            .collect();
        runtimes.extend(self.runtimes.drain(..).filter(|r| !exec(r.kind)));
        self.runtimes = runtimes;
        self.skipped = facts.skipped;
        self.scanned_ms = Some(now_ms);
        self.failure = None;
        new
    }

    /// Records what one runtime's own read saw: its fact replaces the one of
    /// its kind, and `sessions`, when the read listed them, replace that
    /// kind's sessions as [`Self::apply_success`] does (invariant 1). `None`
    /// keeps the sessions: a core that needs an update is not asked for its
    /// terminals, and they are not gone. The scan time, skipped count and
    /// failure of the exec scan are left alone; the fact is dated `now_ms`.
    /// Returns how many keys are new.
    pub fn apply_runtime(
        &mut self,
        fact: RuntimeFact,
        sessions: Option<Vec<SessionRecord>>,
        now_ms: i64,
    ) -> u32 {
        let fact = RuntimeFact {
            observed_ms: Some(now_ms),
            ..fact
        };
        let kind = fact.kind;
        let new = sessions.map_or(0, |sessions| self.replace(|k| k == kind, sessions));
        match self.runtimes.iter_mut().find(|r| r.kind == kind) {
            Some(slot) => *slot = fact,
            None => self.runtimes.push(fact),
        }
        new
    }

    /// Records that one runtime's own read failed: its sessions stay as the
    /// last read left them, and its fact says it is unconfirmed, with the last
    /// version read, so nothing reads it as running any more. The exec scan's
    /// time and failure are left alone; the fact is dated `now_ms`. O(R).
    pub fn apply_runtime_failure(&mut self, kind: RuntimeKind, now_ms: i64) {
        match self.runtimes.iter_mut().find(|r| r.kind == kind) {
            Some(slot) => {
                slot.state = RuntimeState::Unconfirmed;
                slot.session_list_complete = None;
                slot.observed_ms = Some(now_ms);
            }
            None => self.runtimes.push(RuntimeFact {
                kind,
                state: RuntimeState::Unconfirmed,
                version: None,
                observed_ms: Some(now_ms),
                session_list_complete: None,
            }),
        }
    }

    /// Replaces the sessions whose runtime `covers` takes with `sessions`,
    /// keeping the place of each key that was there before; sessions of other
    /// runtimes stay where they are. A record `covers` does not take is left
    /// out. Returns how many keys are new. O(P + S).
    fn replace(
        &mut self,
        covers: impl Fn(RuntimeKind) -> bool,
        sessions: Vec<SessionRecord>,
    ) -> u32 {
        let mut fresh: HashMap<SessionKey, SessionRecord> = HashMap::with_capacity(sessions.len());
        let mut order: Vec<SessionKey> = Vec::with_capacity(sessions.len());
        for record in sessions {
            if !covers(record.session.key.kind()) {
                continue;
            }
            let key = record.session.key.clone();
            if fresh.insert(key.clone(), record).is_none() {
                order.push(key);
            }
        }
        let mut next = Vec::with_capacity(self.sessions.len().max(order.len()));
        for old in self.sessions.drain(..) {
            if !covers(old.session.key.kind()) {
                next.push(old);
            } else if let Some(record) = fresh.remove(&old.session.key) {
                next.push(record);
            }
        }
        let mut new = 0;
        for key in order {
            if let Some(record) = fresh.remove(&key) {
                next.push(record);
                new += 1;
            }
        }
        self.sessions = next;
        u32::try_from(new).unwrap_or(u32::MAX)
    }

    /// Records a failed scan and changes nothing else. Invariant 2.
    pub fn apply_failure(&mut self, reason: Reason, now_ms: i64) {
        self.failure = Some(Failure {
            reason,
            at_ms: now_ms,
        });
    }
}

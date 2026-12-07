// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The agent sessions on every host and the send gate (spec 9.1, 9.2,
//! ADR 0037, ADR 0038).
//!
//! [`AgentSessions`] keeps one record per [`SessionKey`]: two sessions of one
//! agent in one project are two keys, so two records, and nothing merges
//! them (9.1-R3). A record holds the applied [`AgentState`], the launch key
//! the journal names it by, and the agent CLI's conversation reference
//! beside it, which is never used to find a record (1-R15).
//!
//! # Evidence
//!
//! Three sources feed the same record: the host's hook journal
//! ([`AgentSessions::journal`], by launch key), the stream tap of an attached
//! pane ([`AgentSessions::pane`], by stream) and the process check
//! ([`AgentSessions::process`], by session key). Each goes through
//! [`AgentState::apply`], which ranks them. The screen runs while a pane is
//! attached, and the process check ([`AgentSessions::follow_processes`]) runs
//! for every host with a record, while its link is up. The journal reader
//! ([`AgentSessions::follow_journal`]) runs only where a guard helper was found
//! on the host and verified (an install, a user's action of ADR 0045, put it
//! there: the app never installs it itself). Where none is, a row says "no
//! helper on this host". Each row says by [`Tracking`] what reads for it now and
//! why a source does not.
//!
//! Hook evidence is never silently dropped (see [`AgentSessions::journal`]):
//! a line for a launch with a record is applied to it, and while the host's
//! link is down the row stays stale; a line for a launch with no record yet is
//! kept in a bounded store and applied when the record is made. Stream and
//! process evidence that arrives while the link is down is dropped and not
//! kept here: the process check ([`AgentSessions::follow_processes`]) reads the
//! host again after the link is back, and a stream's screen is re-read when it
//! attaches again.
//!
//! What the agent's own channels say is advisory. A journal line is
//! authenticated only by the launch key, which sits in the agent's
//! environment and in the session's, so any program that runs as the same
//! user can write a line for it. OSC 7501 reaches the app through the pane's
//! tty, where anything that prints to the pane can write it. Such status
//! shows a row and may let the user decide, and it must not by itself unlock
//! an unattended send (ADR 0038). A user may confirm a single operation
//! for the exact stream and current agent key.
//!
//! # Nothing disappears
//!
//! A lost link marks every record of the host stale, and a detached session
//! marks its record stale; neither removes one (9.2-R13). Only
//! [`AgentSessions::remove`], when the runtime confirmed the session is
//! gone, removes a record. A host where nothing reports status lists its
//! sessions as Unknown and says what is tracked there (9.2-R12).
//!
//! # The send gate
//!
//! [`AgentSessions::gate`] is the one check every automatic sender makes
//! right before it sends (snippets, startup snippets, broadcast, trigger
//! send, completion and suggestion accept, a prompt from another device). It
//! reads each target's status under the lock at that moment and refuses what
//! [`agent_gate::check`] refuses, with the reason, in the skipped list. The
//! caller can supply the skipped stream's key to [`AgentSessions::gate_input`]
//! on the operation it confirms. No permission is stored for a later send.
//!
//! # Streams
//!
//! At most [`MAX_ATTACHED`] sessions are attached at once (plan D52): an
//! attach past it is refused with [`AgentError::Cap`] before any stream
//! opens. Detached records are not capped.
//!
//! A stream joins the record through [`AgentSessions::stream_started`]: the
//! row shows it attached and the pane's screen model feeds its status. The
//! end of the stream, through [`AgentSessions::sink`], leaves the row
//! detached and stale.
//!
//! Only a stream bound to the agent's own pane joins a record: a control
//! client's pane stream whose launch tag a record vouched for. A full tmux
//! client on a PTY shows whichever window of its session is selected, and the
//! user can change that at any time, so nothing can show its screen to be the
//! agent's pane: it never joins a record, replaces no stream and feeds no
//! screen model, whatever evidence it was opened with.
//!
//! The invariant of streams: whatever a stream does to its record (end,
//! exit, lost, a screen report, a gap) is checked and applied in one step
//! under the book's lock, and it changes the record only while that stream is
//! the one the record shows (and, for a report, while the host's link is
//! up). A stream replaced by a later attach, or detached, has no say: its
//! late end cannot detach its replacement and its late report cannot clear
//! the staleness a detach or a link loss set.
//!
//! # Cost
//!
//! Records are in maps keyed by session key, launch key and stream id, so
//! each update, gate check and attach is O(1) besides the key's own size.
//! A lost link is O(R) over the records. The list streams as changes: a
//! subscriber gets every row once, then one change per update.

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::BuildHasher as _;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tauminus_domain::agent_gate::{self, Refusal};
use tauminus_domain::agent_launch::{AgentCli, LaunchToken};
use tauminus_domain::agent_status::{
    AgentState, Evidence, ExitCause, HostTime, ProcessReport, Source, Stamp,
};
use tauminus_domain::{
    AgentRef, HostId, HostRef, LaunchPane, ProjectId, SessionId, SessionKey, TerminalSize,
};
use thiserror::Error;
use tokio::sync::{broadcast, watch};
use tokio::time::Instant;

use crate::host_links::LinkStatus;
use crate::ports::{
    AgentRuntime, AgentRuntimeError, AgentStart, JournalItem, OutputSink, PaneSignal, ProcessCheck,
    ProcessTarget, ProcessVerdict, Replay, ScreenModel, SinkClosed,
};
use crate::session::{SessionManager, TapKind};

/// Agent sessions attached at once (plan D52: 52 MiB in the worst case).
pub const MAX_ATTACHED: usize = 64;

/// Journal items kept for one launch that has no record yet. Past it the
/// oldest is dropped, counted, and the launch is marked as having lost
/// lines (a gap) when its record is made.
pub const HELD_LINES: usize = 64;
/// Launches of one host that have journal items kept and no record yet. Past
/// it the launch held the longest is dropped, counted, and marked as above if
/// it comes again.
pub const HELD_LAUNCHES: usize = 16;
/// How long the items of a launch are kept for its record: from the first
/// one. A start answers within seconds, so a record that has not come in this
/// time is not coming (the start failed after the agent wrote, or the key was
/// forgotten).
pub const HELD_FOR: Duration = Duration::from_secs(120);

/// Changes a subscriber may fall behind by before it gets every row again.
const CHANGES: usize = 1024;

/// How long an automatic write may take from admission to its transport.
/// Its caller checked the target just before; a write that waited longer is
/// refused as busy, and the caller checks again before it retries.
const HANDOFF: Duration = Duration::from_millis(100);

#[derive(Debug, Error)]
pub enum AgentError {
    #[error("at most {MAX_ATTACHED} agent sessions can be attached at once: detach one first")]
    Cap,
    #[error("no agent session has this key")]
    NotFound,
    #[error("a record for this session exists already")]
    Duplicate,
    #[error("this session has no conversation to resume")]
    NoConversation,
    #[error(transparent)]
    Runtime(#[from] AgentRuntimeError),
}

/// What the link watcher does about the link's state in one pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkEdge {
    /// The host is marked lost: its rows go stale.
    Lost,
    /// The host's loss is ended.
    Regained,
    /// Nothing changed.
    None,
}

/// The decision of one pass of [`AgentSessions::watch_link`]. `was_lost` is what
/// the last pass saw (`None` before the first) and `lost` what the link is now.
/// The first pass is level-triggered, so a loss that something else marked before
/// the watcher ran is ended when the link is up; later passes act on a change only.
#[must_use]
pub fn link_edge(was_lost: Option<bool>, lost: bool) -> LinkEdge {
    match (lost, was_lost) {
        (true, Some(true)) | (false, Some(false)) => LinkEdge::None,
        (true, _) => LinkEdge::Lost,
        (false, _) => LinkEdge::Regained,
    }
}

/// What reports agent status for a session, as the list says it (9.2-R12).
/// Only a source that reads now is tracked, and each of the three says so on
/// its own: the host's hook journal where a reader of it runs, the screen of
/// an attached pane, and the process check, which reads the host's panes while
/// the link is up. A session nothing reports on is listed as Unknown, or as
/// the last report it had, stale.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "one flag for each source of status, and why one is off"
)]
pub struct Tracking {
    /// The host's hook journal is read.
    pub hooks: bool,
    /// The session's pane is attached and has a screen model.
    pub screens: bool,
    /// The process check reads this session's pane now.
    pub process: bool,
    /// The host has no guard helper known, which is why hooks are not read.
    pub no_helper: bool,
    /// The row has no agent CLI: a session an earlier version started does not
    /// record it. Its screen is read with no rules, and it is view only: no cancel
    /// key is sent and it cannot be resumed.
    pub cli_unknown: bool,
}

impl Tracking {
    /// Whether anything on the host reports more than a process.
    pub const fn reports_status(self) -> bool {
        self.hooks || self.screens
    }

    /// What is tracked, and what is not, and why a source is not, as the
    /// list says it: one clause for each of the three sources.
    #[must_use]
    pub fn describe(self) -> String {
        let hooks = if self.hooks {
            "Hook events are read"
        } else if self.no_helper {
            "Hook events are not read: no helper on this host"
        } else {
            "Hook events are not read on this host"
        };
        let screen = if self.screens {
            "the screen of the pane stream is read"
        } else {
            "its screen is read only through a pane stream (a full tmux view shows whichever window is selected)"
        };
        let process = if self.process {
            "process exits are checked"
        } else {
            "process exits are not checked now"
        };
        let cli = if self.cli_unknown {
            "; the agent CLI is not known (an earlier version started this session), so it is view only: no cancel key, no resume"
        } else {
            ""
        };
        format!("{hooks}; {screen}; {process}{cli}")
    }
}

/// What became of a report handed to [`AgentSessions::process`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Applied {
    /// The record took it (and may have changed, or not, by the rules).
    Taken,
    /// It was dropped because the host's link is down: evidence is not kept or
    /// replayed, and the caller reports again after the link is back.
    Dropped,
}

/// One agent session as the list shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentRow {
    pub key: SessionKey,
    /// `None` for a session found without a launch of Tauminus.
    pub cli: Option<AgentCli>,
    pub project: Option<ProjectId>,
    pub state: AgentState,
    /// The stream that shows the session now, `None` while detached.
    pub attached: Option<SessionId>,
    /// The result is Completed or Failed and this device has not shown it.
    pub unseen: bool,
    /// Stored beside the record to resume it, never its identity (1-R15).
    pub conversation: Option<AgentRef>,
    pub tracking: Tracking,
}

/// A change to the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentChange {
    /// The row is new or changed.
    Row(Box<AgentRow>),
    /// The runtime confirmed the session is gone.
    Removed(SessionKey),
}

/// What a subscriber reads next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListEvent {
    /// Every row: first, and again after the subscriber fell behind.
    Rows(Vec<AgentRow>),
    Change(AgentChange),
}

/// How long the launch tag of a pane may take to be read: the deadline of every
/// command sent to tmux, not a shorter private one. The held tap on the stream
/// has released the pump's 5 s hold and keeps the first screen meanwhile, the
/// pane's output is shown at once, and the stream is protected from password
/// fill until the tag says otherwise, so waiting costs the pane nothing and a
/// slow but valid reply still enrols it.
pub const TAG_QUERY_WAIT: Duration = crate::tmux::COMMAND_DEADLINE;

/// Puts a [`HeldTap`] on `session` if it is flagged as an agent's, before
/// anything else is asked about it. Such a stream holds its output until a tap
/// is set (5 s at most), so this is what makes the order structural: the first
/// screen reaches the held tap, whatever the decision to enrol takes, and is
/// handed to the record's screen model or dropped with it.
pub fn hold_for_enrolment(manager: &SessionManager, session: SessionId) -> Option<Arc<HeldTap>> {
    if !manager.meta(session).is_ok_and(|meta| meta.agent) {
        return None;
    }
    let held = HeldTap::new();
    manager
        .set_tap(session, TapKind::Agent, Some(held.clone()))
        .ok()?;
    Some(held)
}

/// Waits for a read of a pane's launch tag for [`TAG_QUERY_WAIT`]: a slow read is
/// no read.
pub async fn within_tag_wait<T>(read: impl Future<Output = Option<T>>) -> Option<T> {
    tokio::time::timeout(TAG_QUERY_WAIT, read)
        .await
        .unwrap_or(None)
}

/// The most a [`HeldTap`] keeps: the capture a control client sends first holds
/// a screen and its history, and a flood after it must not grow the buffer.
pub const HELD_TAP_BYTES: usize = 256 * 1024;

/// A tap on a stream whose enrolment is not decided yet. A stream flagged as an
/// agent's holds its output until a tap is set (or five seconds pass), so the
/// first screen cannot be shown before one is in place; this tap is that one,
/// set at once. It keeps what the pump hands it, up to [`HELD_TAP_BYTES`] (past
/// that the oldest chunks go, and the model resyncs at the pane's next
/// redraw), until the decision: [`HeldTap::release`] gives the kept bytes to
/// the screen model's tap in order and forwards what follows, and
/// [`HeldTap::discard`] frees them and hears nothing more. Status is advisory,
/// so a stream that is never enrolled loses nothing but its screen reading.
pub struct HeldTap {
    state: Mutex<HeldTapState>,
}

enum HeldTapState {
    Keeping {
        chunks: VecDeque<Vec<u8>>,
        bytes: usize,
        size: Option<TerminalSize>,
    },
    Forwarding(Arc<dyn crate::ports::OutputTap>),
    Discarded,
}

impl std::fmt::Debug for HeldTap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HeldTap").finish_non_exhaustive()
    }
}

impl HeldTap {
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(HeldTapState::Keeping {
                chunks: VecDeque::new(),
                bytes: 0,
                size: None,
            }),
        })
    }

    fn state(&self) -> std::sync::MutexGuard<'_, HeldTapState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Hands what was kept to `tap`, oldest first, and forwards what comes
    /// after. Under one lock, so the pump's next chunk follows the last kept one.
    pub fn release(&self, tap: &Arc<dyn crate::ports::OutputTap>) {
        let mut state = self.state();
        if let HeldTapState::Keeping { chunks, size, .. } = &mut *state {
            for chunk in chunks.drain(..) {
                tap.output(&chunk);
            }
            if let Some(size) = size.take() {
                tap.resize(size);
            }
        }
        *state = HeldTapState::Forwarding(Arc::clone(tap));
    }

    /// Frees what was kept and keeps nothing more.
    pub fn discard(&self) {
        *self.state() = HeldTapState::Discarded;
    }

    /// How many bytes are kept now.
    #[must_use]
    pub fn kept(&self) -> usize {
        match &*self.state() {
            HeldTapState::Keeping { bytes, .. } => *bytes,
            _ => 0,
        }
    }
}

impl crate::ports::OutputTap for HeldTap {
    fn output(&self, bytes: &[u8]) {
        let mut state = self.state();
        match &mut *state {
            HeldTapState::Keeping {
                chunks,
                bytes: kept,
                ..
            } => {
                // A chunk over the cap is cut to its end: the newest bytes.
                let bytes = &bytes[bytes.len().saturating_sub(HELD_TAP_BYTES)..];
                chunks.push_back(bytes.to_vec());
                *kept += bytes.len();
                while *kept > HELD_TAP_BYTES {
                    let Some(old) = chunks.pop_front() else { break };
                    *kept -= old.len();
                }
            }
            HeldTapState::Forwarding(tap) => tap.output(bytes),
            HeldTapState::Discarded => {}
        }
    }

    fn resize(&self, size: TerminalSize) {
        let mut state = self.state();
        match &mut *state {
            HeldTapState::Keeping { size: last, .. } => *last = Some(size),
            HeldTapState::Forwarding(tap) => tap.resize(size),
            HeldTapState::Discarded => {}
        }
    }

    fn end(&self) {
        if let HeldTapState::Forwarding(tap) = &*self.state() {
            tap.end();
        }
    }

    /// Forwarded once the tap forwards; while it keeps, the screen model is
    /// not made yet and reads the record's agent when it is.
    fn set_agent(&self, agent: &str) {
        if let HeldTapState::Forwarding(tap) = &*self.state() {
            tap.set_agent(agent);
        }
    }
}

/// The targets an automatic send may go to, and the rest with the reason.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Gated {
    pub allowed: Vec<SessionId>,
    pub skipped: Vec<GateSkip>,
}

/// A target the gate refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateSkip {
    pub id: SessionId,
    /// The record's key; `None` for an agent pane with no record, whose
    /// status nothing reports.
    pub key: Option<SessionKey>,
    pub refusal: Refusal,
}

/// An in-memory offer for one confirmed input into one agent stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputConfirmation {
    pub key: SessionKey,
    pub stamp: String,
}

/// What the view decided an automatic write on, for one session. The
/// view counts an `epoch` per pane and raises it when the pane leaves or
/// joins a broadcast, or its sign-in state changes, and tells
/// [`AgentSessions::input_changed`]; `seen` is the output the view had
/// parsed, when the write belongs to the line it showed then.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputGuard {
    pub session: SessionId,
    pub epoch: u64,
    pub seen: Option<u64>,
}

#[derive(Debug, Clone)]
struct PromptTicket {
    offer: InputConfirmation,
    revision: u64,
    changed_at: HostTime,
    kind: Option<tauminus_domain::agent_status::InputKind>,
    source: Source,
}

/// The reason and, only for a live Needs input prompt, a one-use confirmation.
#[derive(Debug, PartialEq, Eq)]
pub struct InputRefused {
    pub skip: GateSkip,
    pub confirmation: Option<InputConfirmation>,
}

/// What to start: an agent CLI on a host, for a project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartRequest {
    pub host: HostRef,
    pub cli: AgentCli,
    pub args: Vec<String>,
    pub project: Option<ProjectId>,
    pub folder: Option<String>,
    pub executable: Option<String>,
}

#[derive(Debug, Clone)]
struct Record {
    agent: Option<LaunchToken>,
    /// The pane the agent runs in and the pid of its process, where a cancel
    /// goes.
    pane: Option<LaunchPane>,
    cli: Option<AgentCli>,
    project: Option<ProjectId>,
    folder: Option<String>,
    state: AgentState,
    attached: Option<SessionId>,
    seen_serial: u64,
    /// The highest restart of the journal that a line applied to this row was
    /// decoded after, or that was applied to it: the row is past every restart up to
    /// it, and a delivery of one of those marks nothing.
    applied_restart: u64,
    conversation: Option<AgentRef>,
}

/// One journal item kept for a launch with no record, in the order it came.
#[derive(Debug, Clone, Copy)]
enum Held {
    /// A line, and the restarts of the journal passed when it was decoded.
    Evidence(Evidence, u64),
    /// The launch's numbers skipped, or the stream that fed it ended.
    Gap,
    /// The verified restart of the journal that is number `.0`.
    Restarted(u64),
}

/// The items kept for one launch with no record yet, oldest first.
#[derive(Debug)]
struct HeldLaunch {
    /// When the first was kept: the age that expires the launch.
    since: Instant,
    items: VecDeque<Held>,
    /// Items were dropped before the first one here.
    lost_before: bool,
}

/// What one host keeps for launches with no record yet: at most
/// [`HELD_LAUNCHES`] launches of at most [`HELD_LINES`] items, and the keys of
/// as many launches that were dropped. O(1) memory per host.
#[derive(Debug, Default)]
struct HeldHost {
    launches: HashMap<LaunchToken, HeldLaunch>,
    dropped: VecDeque<LaunchToken>,
}

impl HeldHost {
    /// Drops the launches older than [`HELD_FOR`]; returns how many items.
    fn expire(&mut self, now: Instant) -> u64 {
        let mut dropped = 0;
        let mut gone = Vec::new();
        self.launches.retain(|agent, launch| {
            let keep = now.saturating_duration_since(launch.since) < HELD_FOR;
            if !keep {
                dropped += launch.items.len() as u64;
                gone.push(agent.clone());
            }
            keep
        });
        for agent in gone {
            self.remember_dropped(agent);
        }
        dropped
    }

    /// Remembers that the launch lost items, for [`HELD_LAUNCHES`] launches.
    fn remember_dropped(&mut self, agent: LaunchToken) {
        if self.dropped.contains(&agent) {
            return;
        }
        if self.dropped.len() >= HELD_LAUNCHES {
            self.dropped.pop_front();
        }
        self.dropped.push_back(agent);
    }
}

#[derive(Debug, Default)]
struct Book {
    /// Journal items for launches that have no record yet, by host. See
    /// [`AgentSessions::journal`].
    held: HashMap<HostRef, HeldHost>,
    /// Items the store could not keep: over a cap, or too old.
    held_dropped: u64,
    /// The hosts whose journal restarted at least once while read: a record
    /// made after it takes the baseline of the numbers (see `release_held`).
    restarted: HashSet<HostRef>,
    records: HashMap<SessionKey, Record>,
    by_agent: HashMap<LaunchToken, SessionKey>,
    by_stream: HashMap<SessionId, SessionKey>,
    prompt_tickets: HashMap<SessionId, PromptTicket>,
    next_ticket: u64,
    /// The newest input epoch the view told or a write carried, per
    /// session: a write decided at an older one is refused.
    input_epochs: HashMap<SessionId, u64>,
    tracking: HashMap<HostRef, Tracking>,
    /// The hosts whose link is down now. A row made while its host is here is
    /// stale from the start, and `watch_link` is what keeps this set: it is
    /// read in the same step as the insert, so a loss that is processed
    /// between a session being made and its row being made cannot leave the
    /// row fresh.
    lost: HashSet<HostRef>,
    /// Streams attached, and attaches under way.
    attached: usize,
    reserved: usize,
    /// The journal follower now feeding each host, by its number. Only the
    /// follower that is current ends the tracking of hooks when it stops, so
    /// an older one that stops after a newer one began leaves it alone.
    journals: HashMap<HostRef, u64>,
    followers: u64,
    /// The link watcher that is the current one of each host, and how many were
    /// made: what a watcher that a removed and re-added host replaced does is
    /// dropped.
    watchers: HashMap<HostRef, u64>,
    watcher_count: u64,
    /// The process poller that is the current one of each host, and how many were
    /// made.
    pollers: HashMap<HostRef, u64>,
    poller_count: u64,
}

impl Book {
    /// Keeps `item` for the launch `agent` of `host`, which has no record yet.
    /// Expired launches go first. At [`HELD_LAUNCHES`] the one held longest
    /// goes, and at [`HELD_LINES`] the oldest item of the launch goes, each
    /// counted and marked, so the launch shows a gap when its record is made.
    /// O([`HELD_LAUNCHES`]).
    fn hold(&mut self, host: &HostRef, agent: LaunchToken, item: Held) {
        let now = Instant::now();
        let held = self.held.entry(host.clone()).or_default();
        let mut dropped = held.expire(now);
        if !held.launches.contains_key(&agent) && held.launches.len() >= HELD_LAUNCHES {
            let oldest = held
                .launches
                .iter()
                .min_by_key(|(_, launch)| launch.since)
                .map(|(agent, _)| agent.clone());
            if let Some(oldest) = oldest
                && let Some(launch) = held.launches.remove(&oldest)
            {
                dropped += launch.items.len() as u64;
                held.remember_dropped(oldest);
            }
        }
        let lost_before = held.dropped.contains(&agent);
        let launch = held.launches.entry(agent).or_insert_with(|| HeldLaunch {
            since: now,
            items: VecDeque::new(),
            lost_before,
        });
        if launch.items.len() >= HELD_LINES {
            launch.items.pop_front();
            launch.lost_before = true;
            dropped += 1;
        }
        launch.items.push_back(item);
        self.held_dropped += dropped;
    }

    /// Keeps `item` for every launch of `host` that has items kept: a gap or
    /// a restart comes after what each of them holds.
    fn hold_for_all(&mut self, host: &HostRef, item: Held) {
        let now = Instant::now();
        let Some(held) = self.held.get_mut(host) else {
            return;
        };
        let mut dropped = held.expire(now);
        for launch in held.launches.values_mut() {
            if launch.items.len() >= HELD_LINES {
                launch.items.pop_front();
                launch.lost_before = true;
                dropped += 1;
            }
            launch.items.push_back(item);
        }
        self.held_dropped += dropped;
    }

    /// What `host` kept for `agent`, removed. A launch older than [`HELD_FOR`]
    /// gives no items and says it lost them, as one that lost items to a cap.
    fn take_held(&mut self, host: &HostRef, agent: &LaunchToken) -> Option<HeldLaunch> {
        let held = self.held.get_mut(host)?;
        let launch = held.launches.remove(agent);
        let forgotten = held.dropped.iter().position(|dropped| dropped == agent);
        if let Some(at) = forgotten {
            held.dropped.remove(at);
        }
        if held.launches.is_empty() && held.dropped.is_empty() {
            self.held.remove(host);
        }
        let mut launch = match launch {
            Some(launch) if launch.since.elapsed() >= HELD_FOR => {
                self.held_dropped += launch.items.len() as u64;
                HeldLaunch {
                    since: launch.since,
                    items: VecDeque::new(),
                    lost_before: true,
                }
            }
            Some(launch) => launch,
            None if forgotten.is_some() => HeldLaunch {
                since: Instant::now(),
                items: VecDeque::new(),
                lost_before: false,
            },
            None => return None,
        };
        launch.lost_before |= forgotten.is_some();
        Some(launch)
    }

    /// The stream `session` ends, if it is the one its record shows now: the
    /// record is detached and stale, in this one step, and its key is
    /// returned. A stream the record no longer shows (replaced by a later
    /// attach, or detached already) changes nothing.
    fn detach_current(&mut self, session: SessionId) -> Option<SessionKey> {
        let key = self.by_stream.get(&session)?.clone();
        let record = self.records.get_mut(&key)?;
        if record.attached != Some(session) {
            return None;
        }
        record.attached = None;
        record.state = record.state.mark_stale();
        self.prompt_tickets.remove(&session);
        self.by_stream.remove(&session);
        self.attached -= 1;
        Some(key)
    }

    /// The key a report from stream `session` may change: the record shows
    /// that stream now. `None` for an older stream, one detached, or an
    /// unknown one.
    fn current_stream_key(&self, session: SessionId) -> Option<SessionKey> {
        let key = self.by_stream.get(&session)?;
        (self.records.get(key)?.attached == Some(session)).then(|| key.clone())
    }

    fn tracking(&self, host: &HostRef) -> Tracking {
        self.tracking.get(host).copied().unwrap_or_default()
    }

    fn row(&self, key: &SessionKey, record: &Record) -> AgentRow {
        AgentRow {
            key: key.clone(),
            cli: record.cli,
            project: record.project.clone(),
            state: record.state,
            attached: record.attached,
            unseen: record.state.is_unseen(record.seen_serial),
            conversation: record.conversation.clone(),
            tracking: self.tracking_of(key, record),
        }
    }

    /// The sources reading for this record now: what the host has (its hook
    /// journal) and the screen of its pane while a stream is attached.
    fn tracking_of(&self, key: &SessionKey, record: &Record) -> Tracking {
        let host = self.tracking(&key.host);
        Tracking {
            hooks: host.hooks,
            screens: host.screens || record.attached.is_some(),
            // Only a session whose pane is known can be checked.
            process: host.process && record.pane.is_some(),
            no_helper: host.no_helper,
            cli_unknown: record.cli.is_none(),
        }
    }

    fn rows(&self) -> Vec<AgentRow> {
        self.records
            .iter()
            .map(|(key, record)| self.row(key, record))
            .collect()
    }
}

/// The agent sessions on every host and the send gate. See the module.
pub struct AgentSessions {
    book: Arc<Mutex<Book>>,
    changes: broadcast::Sender<AgentChange>,
    runtime: Arc<dyn AgentRuntime>,
    sessions: Arc<SessionManager>,
    clock: Arc<dyn Fn() -> HostTime + Send + Sync>,
    /// The numbers of the process reports, for every poller of every host: one
    /// source, strictly increasing, so a poller that replaces another does not
    /// start again from one under the numbers the rows already took.
    process_seq: std::sync::atomic::AtomicU64,
}

impl std::fmt::Debug for AgentSessions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentSessions").finish_non_exhaustive()
    }
}

impl AgentSessions {
    /// `clock` gives the host time a record starts at; it never decides a
    /// status.
    pub fn new(
        runtime: Arc<dyn AgentRuntime>,
        sessions: Arc<SessionManager>,
        clock: impl Fn() -> HostTime + Send + Sync + 'static,
    ) -> Self {
        Self {
            book: Arc::default(),
            changes: broadcast::channel(CHANGES).0,
            runtime,
            sessions,
            clock: Arc::new(clock),
            process_seq: std::sync::atomic::AtomicU64::new(0),
        }
    }

    fn book(&self) -> std::sync::MutexGuard<'_, Book> {
        self.book.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Sends the row of `key` to subscribers, if it has a record. Called
    /// with the book locked, so changes go out in the order they happened.
    fn publish(&self, book: &Book, key: &SessionKey) {
        if let Some(record) = book.records.get(key) {
            let _ = self
                .changes
                .send(AgentChange::Row(Box::new(book.row(key, record))));
        }
    }

    /// Changes `key`'s record with `change` and publishes it.
    fn update(&self, key: &SessionKey, change: impl FnOnce(&mut Record)) -> Result<(), AgentError> {
        let mut book = self.book();
        let record = book.records.get_mut(key).ok_or(AgentError::NotFound)?;
        change(record);
        self.publish(&book, key);
        Ok(())
    }

    /// Starts an agent in a new runtime session and records it. Without a
    /// status source on the host the record starts Unknown, not Starting:
    /// nothing will confirm its readiness.
    ///
    /// # Errors
    /// The runtime's, and [`AgentError::Duplicate`] when the runtime gives a
    /// key that has a record already (that record is left alone). A launch
    /// key that a record has already is no error: the session is listed
    /// without it, and nothing is ended.
    pub async fn start(&self, request: StartRequest) -> Result<SessionKey, AgentError> {
        self.start_on_link(request, None).await
    }

    /// Starts on the saved link captured by the caller before dispatch.
    pub async fn start_on_link(
        &self,
        request: StartRequest,
        link: Option<crate::ports::AgentLink>,
    ) -> Result<SessionKey, AgentError> {
        let start = AgentStart {
            host: request.host.clone(),
            link,
            cli: request.cli,
            args: request.args,
            folder: request.folder.clone(),
            executable: request.executable,
            resume: None,
            project: request.project.clone(),
        };
        let started = self.run_start(&start).await?;
        self.record_started(
            started.key,
            Record {
                agent: Some(started.agent),
                pane: started.pane,
                cli: Some(request.cli),
                project: request.project,
                folder: request.folder,
                state: AgentState::launched(HostTime::default()),
                attached: None,
                seen_serial: 0,
                applied_restart: 0,
                conversation: started.conversation,
            },
        )
    }

    /// Asks the runtime to start. A host with as many unconfirmed starts as
    /// the runtime keeps answers [`AgentRuntimeError::Full`]; the runtime is
    /// then asked to settle them, one by one, and each session it finds is
    /// listed as a row (it is never ended: the user may have attached it),
    /// before the start is tried once more. A host that is still full refuses
    /// the start, with the runtime's words.
    async fn run_start(
        &self,
        start: &AgentStart,
    ) -> Result<crate::ports::AgentStarted, AgentRuntimeError> {
        match self.runtime.start(start).await {
            Err(AgentRuntimeError::Full(_)) => {
                while let Ok(Some(found)) = self.runtime.reconcile_one(&start.host).await {
                    // A row the session has already (the user attached it)
                    // is filled by the same rule as a retry's adoption.
                    let _ = self.insert(
                        found.started.key.clone(),
                        Record {
                            agent: Some(found.started.agent),
                            pane: found.started.pane,
                            cli: Some(found.cli),
                            project: found.project,
                            folder: found.folder,
                            state: AgentState::launched(HostTime::default()),
                            attached: None,
                            seen_serial: 0,
                            applied_restart: 0,
                            conversation: found.started.conversation,
                        },
                        true,
                    );
                }
                self.runtime.start(start).await
            }
            other => other,
        }
    }

    /// Records a session the runtime just started. A bare record the session
    /// has already is filled (see `insert`). A launch key that is known
    /// already is not a reason to end the session: nothing here proves it
    /// unused, since the user may have found it among the host's sessions and
    /// attached it. It is listed without the launch key, so the one that is
    /// known keeps its own, and nothing is ended.
    fn record_started(&self, key: SessionKey, record: Record) -> Result<SessionKey, AgentError> {
        self.insert(key, record, true)
    }

    /// Starts the conversation of `key` again in a new session, with the
    /// same agent, project and folder. The old record stays.
    ///
    /// # Errors
    /// [`AgentError::NotFound`], [`AgentError::NoConversation`] when the
    /// record has no conversation reference or no known agent, and the
    /// errors of [`Self::start`].
    pub async fn resume(&self, key: &SessionKey) -> Result<SessionKey, AgentError> {
        self.resume_on_link(key, None).await
    }

    /// Resumes the conversation on the saved link captured for this launch.
    pub async fn resume_on_link(
        &self,
        key: &SessionKey,
        link: Option<crate::ports::AgentLink>,
    ) -> Result<SessionKey, AgentError> {
        let (start, project) = {
            let book = self.book();
            let record = book.records.get(key).ok_or(AgentError::NotFound)?;
            let (Some(cli), Some(conversation)) = (record.cli, record.conversation.clone()) else {
                return Err(AgentError::NoConversation);
            };
            let start = AgentStart {
                host: key.host.clone(),
                link,
                cli,
                args: Vec::new(),
                folder: record.folder.clone(),
                executable: None,
                resume: Some(conversation.clone()),
                project: record.project.clone(),
            };
            (start, record.project.clone())
        };
        let started = self.run_start(&start).await?;
        self.record_started(
            started.key,
            Record {
                agent: Some(started.agent),
                pane: started.pane,
                cli: Some(start.cli),
                project,
                folder: start.folder,
                state: AgentState::launched(HostTime::default()),
                attached: None,
                seen_serial: 0,
                applied_restart: 0,
                conversation: started.conversation.or(start.resume),
            },
        )
    }

    /// Records a session found running with no evidence yet: Unknown. A
    /// fixture of tests: nothing in production finds a session this way (a
    /// restart finds it with [`Self::restored`]).
    ///
    /// # Errors
    /// [`AgentError::Duplicate`] when `key` has a record.
    #[cfg(any(test, feature = "testing"))]
    pub fn discovered(
        &self,
        key: SessionKey,
        agent: Option<LaunchToken>,
        cli: Option<AgentCli>,
        project: Option<ProjectId>,
    ) -> Result<(), AgentError> {
        self.insert(
            key,
            Record {
                agent,
                pane: None,
                cli,
                project,
                folder: None,
                state: AgentState::discovered(HostTime::default()),
                attached: None,
                seen_serial: 0,
                applied_restart: 0,
                conversation: None,
            },
            false,
        )
        .map(drop)
    }

    /// Records a session found running after a restart, with the launch it was
    /// verified to hold: the launch key the session's own marker and a pane's tag
    /// agree on, and that pane (its id and the pid of its own process). The row
    /// has no project or conversation until a start finds the same launch. `cli` is
    /// what the session's own `TAUMINUS_AGENT_CLI` named, `None` for a session an
    /// earlier version started: such a row has no CLI, so the screen is read with
    /// no rules and no cancel key is sent, until a start finds the same launch.
    /// The pane is what the process check, a cancel and the pane's own stream are
    /// bound to, as for a started agent.
    ///
    /// # Errors
    /// [`AgentError::Duplicate`] when `key` has a record or a record has `agent`.
    pub fn restored(
        &self,
        key: SessionKey,
        agent: LaunchToken,
        pane: LaunchPane,
        cli: Option<AgentCli>,
    ) -> Result<(), AgentError> {
        self.insert_with(
            key,
            Record {
                agent: Some(agent),
                pane: Some(pane),
                cli,
                project: None,
                folder: None,
                state: AgentState::discovered(HostTime::default()),
                attached: None,
                seen_serial: 0,
                applied_restart: 0,
                conversation: None,
            },
            false,
            // After a restart the launch's numbers are far on: its first hook report
            // is the baseline, once.
            true,
        )
        .map(drop)
    }

    /// Records `key`. `launched`: Tauminus asked for the launch, so it is
    /// Starting where something will confirm its readiness.
    fn insert(
        &self,
        key: SessionKey,
        record: Record,
        launched: bool,
    ) -> Result<SessionKey, AgentError> {
        self.insert_with(key, record, launched, false)
    }

    /// As [`Self::insert`]; `resync`: the row is made from a launch that ran for
    /// long (a restart found it), so its numbers are far on and its first hook
    /// line is its baseline, whatever the number. The row's state is made here, so
    /// the baseline is set here, before any line held for it is applied.
    fn insert_with(
        &self,
        key: SessionKey,
        mut record: Record,
        launched: bool,
        resync: bool,
    ) -> Result<SessionKey, AgentError> {
        let mut book = self.book();
        // A start (or the runtime's adoption of an unconfirmed one) of a launch the
        // session's row already has, which the restart discovery made from the
        // session's marker and its pane's tag: the launch identity matches, so the
        // row is enriched with what the start knows (the agent CLI, the project, the
        // folder, the pane and the conversation it lacks) and keeps its stream, its
        // attached state, its status and its evidence. It is never replaced. A row
        // with another launch key is no match and stays a duplicate.
        if launched
            && let Some(agent) = &record.agent
            && book.by_agent.get(agent) == Some(&key)
            && let Some(existing) = book.records.get_mut(&key)
        {
            existing.pane = existing.pane.or(record.pane);
            let cli_before = existing.cli;
            existing.cli = existing.cli.or(record.cli);
            // A pane attached while its agent was unknown reads its screen
            // with the rules of "unknown": the model is told the CLI now, in
            // place. The stream, the attached state, the status and the
            // evidence are not touched.
            if cli_before.is_none()
                && let (Some(cli), Some(session)) = (existing.cli, existing.attached)
            {
                self.sessions.set_agent_of_tap(session, cli.id());
            }
            existing.project = existing.project.take().or(record.project);
            existing.folder = existing.folder.take().or(record.folder);
            existing.conversation = existing.conversation.take().or(record.conversation);
            self.publish(&book, &key);
            return Ok(key);
        }
        let mut launch_known = record
            .agent
            .as_ref()
            .is_some_and(|agent| book.by_agent.contains_key(agent));
        // A launch key that is known belongs to the record that has it. A
        // session a start made with the same key is still the host's, and
        // listed: without the key, so the hook lines of the first launch
        // stay with the first.
        if launched && launch_known {
            record.agent = None;
            launch_known = false;
        }
        // A start that adopts a session whose key already has a bare row, one
        // the attach of a marked session made when it was
        // attached before the start's answer came, fills the row: the launch
        // key, the agent, the pane, the project, the folder and the
        // conversation it lacks. One row stays, and the retry is not refused
        // for good. A row that has a launch key of its own is another
        // launch's and a launch key that is known is a duplicate, as before.
        if launched
            && !launch_known
            && book
                .records
                .get(&key)
                .is_some_and(|existing| existing.agent.is_none())
        {
            if let Some(agent) = &record.agent {
                book.by_agent.insert(agent.clone(), key.clone());
            }
            if let Some(existing) = book.records.get_mut(&key) {
                existing.agent = record.agent;
                existing.pane = existing.pane.or(record.pane);
                let cli_before = existing.cli;
                existing.cli = existing.cli.or(record.cli);
                // As above: a pane attached while the CLI was unknown is told.
                if cli_before.is_none()
                    && let (Some(cli), Some(session)) = (existing.cli, existing.attached)
                {
                    self.sessions.set_agent_of_tap(session, cli.id());
                }
                existing.project = existing.project.take().or(record.project);
                existing.folder = existing.folder.take().or(record.folder);
                existing.conversation = existing.conversation.take().or(record.conversation);
            }
            Self::release_held(&mut book, &key);
            self.publish(&book, &key);
            return Ok(key);
        }
        if book.records.contains_key(&key) || launch_known {
            return Err(AgentError::Duplicate);
        }
        let at = (self.clock)();
        record.state = if launched
            && (book.tracking(&key.host).reports_status()
                || key.instance.kind() == tauminus_domain::RuntimeKind::Plain)
        {
            AgentState::launched(at)
        } else {
            AgentState::discovered(at)
        };
        if resync {
            record.state = record.state.resync_hook();
        }
        // The invariant of staleness: a row is stale if its host's link was
        // down when the row was made or has been down since, and it stays so
        // until evidence says otherwise. The link is read here, under the
        // lock of the insert.
        if book.lost.contains(&key.host) {
            record.state = record.state.mark_stale();
        }
        if let Some(agent) = &record.agent {
            book.by_agent.insert(agent.clone(), key.clone());
        }
        book.records.insert(key.clone(), record);
        // The lines a hook wrote before this record was made, in order, in
        // the same step as the insert.
        Self::release_held(&mut book, &key);
        self.publish(&book, &key);
        Ok(key)
    }

    /// The runtime confirmed the session is gone: its record goes.
    ///
    /// # Errors
    /// [`AgentError::NotFound`].
    pub fn remove(&self, key: &SessionKey) -> Result<(), AgentError> {
        let mut book = self.book();
        let record = book.records.remove(key).ok_or(AgentError::NotFound)?;
        if let Some(agent) = &record.agent {
            book.by_agent.remove(agent);
        }
        if let Some(id) = record.attached {
            book.prompt_tickets.remove(&id);
            book.by_stream.remove(&id);
            book.attached -= 1;
        }
        let _ = self.changes.send(AgentChange::Removed(key.clone()));
        Ok(())
    }

    /// Stores the agent CLI's conversation reference beside the record.
    ///
    /// # Errors
    /// [`AgentError::NotFound`].
    pub fn set_conversation(
        &self,
        key: &SessionKey,
        conversation: AgentRef,
    ) -> Result<(), AgentError> {
        self.update(key, |record| record.conversation = Some(conversation))
    }

    /// What reports status on `host` now. Records keep their state: a
    /// status changes only by evidence.
    pub fn set_tracking(&self, host: &HostRef, tracking: Tracking) {
        let mut book = self.book();
        if book.tracking(host) == tracking {
            return;
        }
        book.tracking.insert(host.clone(), tracking);
        let keys: Vec<SessionKey> = book
            .records
            .keys()
            .filter(|key| &key.host == host)
            .cloned()
            .collect();
        for key in &keys {
            self.publish(&book, key);
        }
    }

    /// Applies what the journal reader of `host` passes on. An item for a
    /// record on another host changes nothing.
    ///
    /// The invariant of the journal: an evidence line the reader has consumed
    /// (its position moved on) is applied to a record, or kept in a bounded
    /// store for a launch that will get a record, or provably irrelevant (the
    /// reader drops a key it does not watch before any item is made). It is
    /// never silently dropped. Here:
    ///
    /// - A line for a launch with a record is applied to it, in one step under
    ///   the lock. While the host's link is down it is applied and the row
    ///   stays stale: the line is the latest evidence there is, and it cannot
    ///   make the row fresh, since what happened after the loss is not known.
    ///   The next line after the link is back does.
    /// - A line for a launch with no record yet (a hook can write between the
    ///   runtime's start and the record being made, and the reader watches the
    ///   key from before the start) is kept, with the gaps and restarts that
    ///   come after it, at most [`HELD_LINES`] per launch, [`HELD_LAUNCHES`]
    ///   launches per host, for [`HELD_FOR`]. The record's creation applies
    ///   them in order, under the same lock as its insert, so no line falls
    ///   between the lookup and the insert. The store holds only what the
    ///   reader passed: the reader's watched set is the filter that keeps a key
    ///   nobody launched out, and what a cap or the age drops is counted
    ///   ([`Self::held_dropped`]) and shows as a gap on the launch.
    ///
    /// The launch key is the record's generation: it names one launch, so a
    /// hook line reaches the record of that launch, attached or not, and no
    /// other. Hook status is advisory, since the launch key that authenticates
    /// a line is in the agent's environment (see the module's Evidence
    /// section). A gap or a restart only marks records stale and is taken
    /// whatever the link.
    pub fn journal(&self, host: &HostRef, item: JournalItem) {
        let book = self.book();
        self.journal_in(book, host, item);
    }

    /// As [`Self::journal`], for an item that follower `follower` (see
    /// [`Self::install_follower`]) took off its channel. Whatever the item is (a
    /// line, a gap, a restart, a caught-up mark), it is applied only if that follower
    /// is the host's current one, which is checked under the lock that applies it. A
    /// follower that a newer one replaced (its reader was aborted, the host removed
    /// and added again) and that still drains what was buffered is a no-op for
    /// rows, stale marks and baselines.
    pub fn journal_from(&self, host: &HostRef, follower: u64, item: JournalItem) {
        let book = self.book();
        if book.journals.get(host) != Some(&follower) {
            return;
        }
        self.journal_in(book, host, item);
    }

    fn journal_in(
        &self,
        mut book: std::sync::MutexGuard<'_, Book>,
        host: &HostRef,
        item: JournalItem,
    ) {
        match item {
            JournalItem::Evidence {
                agent,
                evidence,
                restart,
                ..
            } => {
                let lost = book.lost.contains(host);
                let Some(key) = book
                    .by_agent
                    .get(&agent)
                    .filter(|key| &key.host == host)
                    .cloned()
                else {
                    book.hold(host, agent, Held::Evidence(evidence, restart));
                    return;
                };
                // A line that changes nothing (a repeated report, one the rules
                // keep out, a lower source's) publishes nothing: a program that
                // holds the launch key can write lines as fast as it likes, and
                // each would otherwise reach every subscriber of the list.
                let mut changed = false;
                if let Some(record) = book.records.get_mut(&key) {
                    // A line decoded before a restart the row is past is from before
                    // that break (a late item of a reader that was replaced): the row
                    // has taken what followed, and goes back to nothing.
                    if restart < record.applied_restart {
                        return;
                    }
                    let mut state = record.state.apply(evidence);
                    // The row is past every restart this line was decoded after.
                    record.applied_restart = record.applied_restart.max(restart);
                    if lost {
                        state = state.mark_stale();
                    }
                    changed = state.shows_differently(&record.state);
                    record.state = state;
                }
                if changed {
                    self.publish(&book, &key);
                }
            }
            JournalItem::Gap { agent, .. } => {
                let Some(key) = book
                    .by_agent
                    .get(&agent)
                    .filter(|key| &key.host == host)
                    .cloned()
                else {
                    book.hold(host, agent, Held::Gap);
                    return;
                };
                let mut changed = false;
                if let Some(record) = book.records.get_mut(&key) {
                    let state = record.state.mark_gap(Source::Hook);
                    changed = state.shows_differently(&record.state);
                    record.state = state;
                }
                if changed {
                    self.publish(&book, &key);
                }
            }
            // Every session of the host may have missed events, and the journal
            // lost lines to a rotation: the numbers of what was lost cannot be told.
            // This is the verified break after which the next hook line of each
            // launch is its new baseline (see `AgentState::resync_hook`).
            //
            // A row that applied a line decoded after this restart is already past
            // it, whatever order this item reached the use case in (a row made from
            // the history the reader kept may hold such a line before the follower
            // delivers the restart): only the rows behind it are marked.
            JournalItem::Restarted { restart } => {
                book.restarted.insert(host.clone());
                book.hold_for_all(host, Held::Restarted(restart));
                let mut keys = Vec::new();
                for (key, record) in &mut book.records {
                    if &key.host != host || record.applied_restart >= restart {
                        continue;
                    }
                    let state = record.state.mark_gap(Source::Hook).resync_hook();
                    record.applied_restart = restart;
                    if state.shows_differently(&record.state) {
                        keys.push(key.clone());
                    }
                    record.state = state;
                }
                for key in &keys {
                    self.publish(&book, key);
                }
            }
            JournalItem::CaughtUp { .. } => {}
        }
    }

    /// Gives the row of the launch `agent` on `host` what the reader of the
    /// journal kept for it before it was watched, in order: each event as a
    /// live line, a [`Replay::Restarted`] as a verified break of the journal
    /// (the events after it have a baseline of their own, as for an event
    /// held for a launch with no record), and a [`Replay::Gap`] as a lost
    /// stretch. A launch with no record yet keeps them in the pending store,
    /// which applies them when the record exists.
    pub fn replay(&self, host: &HostRef, agent: &LaunchToken, items: Vec<Replay>) {
        if items.is_empty() {
            return;
        }
        let mut book = self.book();
        let Some(key) = book
            .by_agent
            .get(agent)
            .filter(|key| &key.host == host)
            .cloned()
        else {
            for item in items {
                book.hold(
                    host,
                    agent.clone(),
                    match item {
                        Replay::Evidence(evidence, restart) => Held::Evidence(evidence, restart),
                        Replay::Restarted(restart) => Held::Restarted(restart),
                        Replay::Gap => Held::Gap,
                    },
                );
            }
            return;
        };
        let lost = book.lost.contains(host);
        let Some(record) = book.records.get_mut(&key) else {
            return;
        };
        let mut state = record.state;
        for item in items {
            state = match item {
                Replay::Evidence(evidence, restart) => {
                    record.applied_restart = record.applied_restart.max(restart);
                    state.apply(evidence)
                }
                Replay::Restarted(restart) if restart > record.applied_restart => {
                    record.applied_restart = restart;
                    state.mark_gap(Source::Hook).resync_hook()
                }
                Replay::Restarted(_) => state,
                Replay::Gap => state.mark_gap(Source::Hook),
            };
        }
        if lost {
            state = state.mark_stale();
        }
        let changed = state.shows_differently(&record.state);
        record.state = state;
        if changed {
            self.publish(&book, &key);
        }
    }

    /// Items the pending store could not keep since the start: dropped over
    /// [`HELD_LINES`] or [`HELD_LAUNCHES`], or older than [`HELD_FOR`].
    #[must_use]
    pub fn held_dropped(&self) -> u64 {
        self.book().held_dropped
    }

    /// Applies what was kept for the launch of `key`, in order, to its record:
    /// the step after the record and its launch key are in the book, under the
    /// same lock. A launch that lost items (over a cap, or dropped whole) is
    /// marked as having a gap first, and a record made while the link is down
    /// stays stale. A record made after a verified restart of the host's
    /// journal takes the baseline of the numbers as the decoder does for the
    /// launch: the decoder accepts the first line of any launch since the break
    /// at any number, and the record must accept it too. Nothing is published
    /// here: the caller publishes the row.
    fn release_held(book: &mut Book, key: &SessionKey) {
        let Some(agent) = book
            .records
            .get(key)
            .and_then(|record| record.agent.clone())
        else {
            return;
        };
        let lost = book.lost.contains(&key.host);
        let restarted = book.restarted.contains(&key.host);
        let held = book.take_held(&key.host, &agent);
        if held.is_none() && !restarted {
            return;
        }
        let Some(record) = book.records.get_mut(key) else {
            return;
        };
        let mut state = record.state;
        if restarted {
            state = state.resync_hook();
        }
        if let Some(held) = held {
            if held.lost_before {
                state = state.mark_gap(Source::Hook);
            }
            for item in held.items {
                state = match item {
                    Held::Evidence(evidence, restart) => {
                        record.applied_restart = record.applied_restart.max(restart);
                        state.apply(evidence)
                    }
                    Held::Gap => state.mark_gap(Source::Hook),
                    Held::Restarted(restart) if restart > record.applied_restart => {
                        record.applied_restart = restart;
                        state.mark_gap(Source::Hook).resync_hook()
                    }
                    Held::Restarted(_) => state,
                };
            }
        }
        if lost {
            state = state.mark_stale();
        }
        record.state = state;
    }

    /// Feeds the items of the journal reader of `host`, as they come, to
    /// [`Self::journal`], and says on the host's rows that hook events are
    /// tracked for as long as items can come. When the reader ends, hooks are
    /// no longer tracked and every record of the host may have missed events:
    /// it is marked stale by a gap, which the next hook line of its launch
    /// ends. The task holds the use case weakly.
    ///
    /// The caller starts one for a host whose helper was verified and plans the
    /// launch's hook only there. Where no helper is verified, none runs.
    /// Makes a new follower the current one of `host` and says on its rows that
    /// hooks are tracked: the identity of everything that follower delivers. The
    /// follower before it is not current any more, and what it delivers is dropped.
    pub fn install_follower(&self, host: &HostRef) -> u64 {
        let mut book = self.book();
        book.followers += 1;
        let follower = book.followers;
        book.journals.insert(host.clone(), follower);
        self.set_hooks(&mut book, host, true);
        follower
    }

    pub fn follow_journal(
        self: &Arc<Self>,
        host: HostRef,
        mut items: tokio::sync::mpsc::Receiver<JournalItem>,
    ) -> tokio::task::JoinHandle<()> {
        let weak = Arc::downgrade(self);
        let follower = self.install_follower(&host);
        // Owned by the task's future, made before the task exists: its drop is the
        // end of the follower whether the channel closed, the task was aborted (the
        // host removed) or it was dropped before it ever ran.
        let end = FollowerEnd {
            sessions: weak.clone(),
            host: host.clone(),
            follower,
        };
        tokio::spawn(async move {
            let _end = end;
            while let Some(item) = items.recv().await {
                let Some(sessions) = weak.upgrade() else {
                    return;
                };
                sessions.journal_from(&host, follower, item);
            }
        })
    }

    /// The follower `follower` of `host` ended. If it is still the current
    /// one, hooks are no longer tracked and every record of the host may have
    /// missed events: a gap marks it stale until the next line of its launch.
    /// All in one step under the lock.
    pub fn journal_ended(&self, host: &HostRef, follower: u64) {
        let mut book = self.book();
        if book.journals.get(host) != Some(&follower) {
            return;
        }
        book.journals.remove(host);
        book.hold_for_all(host, Held::Gap);
        self.mark_host(&mut book, host, |state| state.mark_gap(Source::Hook));
        self.set_hooks(&mut book, host, false);
    }

    /// Says on the rows of `host` whether hooks are tracked, in the step that
    /// reads and writes the host's tracking.
    fn set_hooks(&self, book: &mut Book, host: &HostRef, hooks: bool) {
        self.set_tracking_in(book, host, |tracking| Tracking { hooks, ..tracking });
    }

    /// Applies what the process check reports of the session `key`, the one
    /// source of evidence by session key. Only a process report is taken: a
    /// stream's reports come through [`Self::pane`], which knows their stream,
    /// and a hook's through [`Self::journal`], which knows their launch. The
    /// record is found and changed in one step, and a report is dropped while
    /// the host's link is down, and is not replayed here: the process check
    /// ([`Self::follow_processes`]) reads the host again after the reconnect.
    /// A row is published only when the report changed it. The answer says
    /// whether the record took the report or it was dropped for the link.
    ///
    /// # Errors
    /// [`AgentError::NotFound`].
    pub fn process(
        &self,
        key: &SessionKey,
        stamp: Stamp,
        report: ProcessReport,
    ) -> Result<Applied, AgentError> {
        let mut book = self.book();
        if !book.records.contains_key(key) {
            return Err(AgentError::NotFound);
        }
        if book.lost.contains(&key.host) {
            return Ok(Applied::Dropped);
        }
        let mut changed = false;
        if let Some(record) = book.records.get_mut(key) {
            let state = record.state.apply(Evidence::Process(stamp, report));
            changed = state.shows_differently(&record.state);
            record.state = state;
        }
        if changed {
            self.publish(&book, key);
        }
        Ok(Applied::Taken)
    }

    /// The process check of `host`: one task that, every `every`, asks `check`
    /// once for every record of the host whose pane is known, and feeds what
    /// it finds to [`Self::process`]. The host is asked only while its link is
    /// up: nothing runs while it is down, evidence is not made up for the
    /// time, and the first check after the link is back is the next one. The
    /// rows say the process is checked only while checks answer.
    ///
    /// A record whose process was found ended is not asked about again, and a
    /// running one is reported once, so a row is published for a change and
    /// not for a tick. What the host says of an end is what it kept: the
    /// status of a dead pane (only where the user keeps them with
    /// `remain-on-exit`) or nothing, which is [`ExitCause::Unknown`], never a
    /// made-up status.
    ///
    /// Cost: one exec call per host per `every`, however many rows, and never
    /// two at once (a check ends before the next wait starts); an exec call
    /// ends within the adapter's own 15 s bound. The caller starts one task
    /// per host, and the task holds the use case weakly.
    pub fn follow_processes(
        self: &Arc<Self>,
        host: HostRef,
        check: Arc<dyn ProcessCheck>,
        every: Duration,
    ) -> tokio::task::JoinHandle<()> {
        let weak = Arc::downgrade(self);
        let poller = {
            let mut book = self.book();
            book.poller_count += 1;
            let poller = book.poller_count;
            book.pollers.insert(host.clone(), poller);
            poller
        };
        let end = PollerEnd {
            sessions: weak.clone(),
            host: host.clone(),
            poller,
        };
        tokio::spawn(async move {
            let _end = end;
            // What each record has been told: Running, or ended for good.
            let mut told: HashMap<SessionKey, bool> = HashMap::new();
            loop {
                let Some(sessions) = weak.upgrade() else {
                    return;
                };
                let targets = sessions.process_targets(&host, &mut told);
                drop(sessions);
                if let Some(targets) = targets
                    && !targets.is_empty()
                {
                    let answer = check.check(&host, &targets).await;
                    let Some(sessions) = weak.upgrade() else {
                        return;
                    };
                    // A poller that another replaced applies nothing.
                    if sessions.book().pollers.get(&host) != Some(&poller) {
                        return;
                    }
                    match answer {
                        Ok(verdicts) => {
                            sessions.set_process(&host, true);
                            for (key, verdict) in verdicts {
                                let seq = sessions
                                    .process_seq
                                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                                    + 1;
                                sessions.apply_verdict(&key, seq, verdict, &mut told);
                            }
                        }
                        Err(_) => sessions.set_process(&host, false),
                    }
                }
                tokio::time::sleep(every).await;
            }
        })
    }

    /// The records of `host` the process check asks about now: those with a
    /// known pane whose end was not seen. `None` while the link is down, and
    /// then the rows say the process is not checked. `told` forgets the
    /// records that are gone.
    fn process_targets(
        &self,
        host: &HostRef,
        told: &mut HashMap<SessionKey, bool>,
    ) -> Option<Vec<ProcessTarget>> {
        let mut book = self.book();
        if book.lost.contains(host) {
            self.set_process_in(&mut book, host, false);
            return None;
        }
        told.retain(|key, _| book.records.contains_key(key));
        Some(
            book.records
                .iter()
                .filter(|(key, _)| &key.host == host && told.get(*key) != Some(&true))
                .filter_map(|(key, record)| {
                    record.pane.map(|pane| ProcessTarget {
                        key: key.clone(),
                        pane,
                    })
                })
                .collect(),
        )
    }

    fn apply_verdict(
        &self,
        key: &SessionKey,
        seq: u64,
        verdict: ProcessVerdict,
        told: &mut HashMap<SessionKey, bool>,
    ) {
        let (report, ended) = match verdict {
            ProcessVerdict::Running if told.contains_key(key) => return,
            ProcessVerdict::Running => (ProcessReport::Running, false),
            ProcessVerdict::Ended { code, signal } => (
                ProcessReport::Exited(match (code, signal) {
                    (Some(code), _) => ExitCause::Exited { code },
                    (None, Some(signal)) => ExitCause::Signal { signal },
                    (None, None) => ExitCause::Unknown,
                }),
                true,
            ),
        };
        let stamp = Stamp {
            seq,
            at: (self.clock)(),
        };
        // Only a report the record took is told. One dropped because the link
        // went down since the host answered is asked about again, so a row
        // never misses that its agent ended.
        if matches!(self.process(key, stamp, report), Ok(Applied::Taken)) {
            told.insert(key.clone(), ended);
        }
    }

    /// Says on the rows of `host` whether the process is checked, in the step
    /// that reads and writes the host's tracking. A check that answers while
    /// the link has gone down meanwhile says nothing.
    fn set_process(&self, host: &HostRef, on: bool) {
        let mut book = self.book();
        let on = on && !book.lost.contains(host);
        self.set_process_in(&mut book, host, on);
    }

    fn set_process_in(&self, book: &mut Book, host: &HostRef, process: bool) {
        self.set_tracking_in(book, host, |tracking| Tracking {
            process,
            ..tracking
        });
    }

    /// Says on the rows of `host` that the host has no guard helper (or has
    /// one), which is why its hook events are not read.
    pub fn set_helper_known(&self, host: &HostRef, known: bool) {
        let mut book = self.book();
        self.set_tracking_in(&mut book, host, |tracking| Tracking {
            no_helper: !known,
            ..tracking
        });
    }

    /// Changes the host's tracking with `change` and publishes its rows if it
    /// changed, in one step under the lock.
    fn set_tracking_in(
        &self,
        book: &mut Book,
        host: &HostRef,
        change: impl FnOnce(Tracking) -> Tracking,
    ) {
        let current = book.tracking(host);
        let tracking = change(current);
        if current == tracking {
            return;
        }
        book.tracking.insert(host.clone(), tracking);
        let keys: Vec<SessionKey> = book
            .records
            .keys()
            .filter(|key| &key.host == host)
            .cloned()
            .collect();
        for key in &keys {
            self.publish(book, key);
        }
    }

    /// Applies what the screen model of the pane that stream `session` shows
    /// reports.
    ///
    /// The invariant: a report from a stream changes its record only while
    /// that stream is the one the record shows and the host's link is up, and
    /// the check and the change are one step under the book's lock. A report
    /// that was queued before its stream was replaced or detached, or before
    /// the link was lost, is dropped: it cannot clear the staleness the
    /// detach or the loss set, and an old stream cannot speak for a new one.
    ///
    /// # Errors
    /// [`AgentError::NotFound`] when the stream is not the record's current
    /// one: the caller's reader ends.
    pub fn pane(&self, session: SessionId, signal: &PaneSignal) -> Result<(), AgentError> {
        let mut book = self.book();
        let key = book
            .current_stream_key(session)
            .ok_or(AgentError::NotFound)?;
        if book.lost.contains(&key.host) {
            return Ok(());
        }
        if let Some(record) = book.records.get_mut(&key) {
            record.state = match signal {
                PaneSignal::Evidence { evidence, .. } => record.state.apply(*evidence),
                PaneSignal::Gap => record.state.mark_gap(Source::Screen),
            };
        }
        self.publish(&book, &key);
        Ok(())
    }

    /// The link to `host` was lost: every record there is stale, and none
    /// is removed, finished or cancelled (9.2-R13).
    pub fn link_lost(&self, host: &HostRef) {
        let mut book = self.book();
        self.lose(&mut book, host);
    }

    fn lose(&self, book: &mut Book, host: &HostRef) {
        book.lost.insert(host.clone());
        self.mark_host(book, host, AgentState::mark_stale);
        // Nothing reads the host's panes now: the rows say so at once, and the
        // process check says it again with its first answer after the link.
        self.set_process_in(book, host, false);
    }

    /// Marks one row stale, as a loss of the link does for every row of a host,
    /// without touching the host's own loss: the link watcher is the only writer of
    /// that, so what the host is marked as follows the link's order and not the
    /// order of whoever read it last. A restore uses it for a row made while the
    /// link is down; the watcher's first pass sets the host from the link as it is.
    pub fn mark_stale(&self, key: &SessionKey) {
        let mut book = self.book();
        let Some(record) = book.records.get_mut(key) else {
            return;
        };
        let state = record.state.mark_stale();
        let changed = state.shows_differently(&record.state);
        record.state = state;
        if changed {
            self.publish(&book, key);
        }
    }

    /// The link to `host` is usable again. The records stay stale: staleness
    /// ends by evidence, not by a connection. A row made from now on is fresh.
    pub fn link_regained(&self, host: &HostRef) {
        self.book().lost.remove(host);
    }

    fn mark_host(&self, book: &mut Book, host: &HostRef, mark: impl Fn(AgentState) -> AgentState) {
        let mut keys = Vec::new();
        for (key, record) in &mut book.records {
            if &key.host == host {
                let state = mark(record.state);
                // Only a row that changed is published.
                if state.shows_differently(&record.state) {
                    keys.push(key.clone());
                }
                record.state = state;
            }
        }
        for key in &keys {
            self.publish(book, key);
        }
    }

    /// Reserves the row and stream capacity before the plain process is started.
    ///
    /// # Errors
    /// [`AgentError::Cap`] when every stream is taken, or a failed read of the
    /// system's random source.
    ///
    /// # Panics
    /// Never: `pty` is a valid runtime id.
    pub fn reserve_plain(
        &self,
        host: &HostRef,
    ) -> Result<(LaunchToken, SessionKey, AttachSlot), AgentError> {
        use rand::TryRng as _;
        let mut bytes = [0_u8; 16];
        rand::rngs::SysRng
            .try_fill_bytes(&mut bytes)
            .map_err(|error| AgentRuntimeError::Failed(error.to_string()))?;
        let token = LaunchToken::from_bytes(bytes);
        let key = SessionKey::new(
            host.clone(),
            tauminus_domain::RuntimeInstance::plain_agent(&token),
            tauminus_domain::RuntimeId::parse("pty").expect("fixed runtime id"),
        );
        let mut book = self.book();
        if book.attached + book.reserved >= MAX_ATTACHED {
            return Err(AgentError::Cap);
        }
        book.reserved += 1;
        let slot = AttachSlot {
            book: Arc::clone(&self.book),
            key: key.clone(),
            counted: true,
        };
        Ok((token, key, slot))
    }

    /// Records a plain process only after its actual PTY opened.
    pub fn record_plain(
        &self,
        request: StartRequest,
        key: SessionKey,
        token: LaunchToken,
    ) -> Result<SessionKey, AgentError> {
        self.record_started(
            key,
            Record {
                agent: Some(token),
                pane: None,
                cli: Some(request.cli),
                project: request.project,
                folder: request.folder,
                state: AgentState::launched(HostTime::default()),
                attached: None,
                seen_serial: 0,
                applied_restart: 0,
                conversation: None,
            },
        )
    }

    /// Reserves one of the [`MAX_ATTACHED`] streams for attaching `key`,
    /// before the stream opens.
    ///
    /// # Errors
    /// [`AgentError::NotFound`], and [`AgentError::Cap`] when every stream
    /// is attached or reserved and `key` holds none.
    pub fn reserve(&self, key: &SessionKey) -> Result<AttachSlot, AgentError> {
        let mut book = self.book();
        let record = book.records.get(key).ok_or(AgentError::NotFound)?;
        let held = record.attached.is_some();
        if !held {
            if book.attached + book.reserved >= MAX_ATTACHED {
                return Err(AgentError::Cap);
            }
            book.reserved += 1;
        }
        Ok(AttachSlot {
            book: Arc::clone(&self.book),
            key: key.clone(),
            counted: !held,
        })
    }

    /// The stream `id` shows `key` now, in the slot reserved for it. A
    /// stream it had before is replaced and closed.
    ///
    /// # Errors
    /// [`AgentError::NotFound`] when the record went meanwhile, and
    /// [`AgentError::Cap`] when the slot was the stream `key` held, `key`
    /// detached meanwhile and every stream is taken now.
    pub fn attach(&self, slot: AttachSlot, id: SessionId) -> Result<(), AgentError> {
        let mut book = self.book();
        let mut slot = slot;
        let reserved = slot.counted;
        if slot.counted {
            book.reserved -= 1;
            slot.counted = false;
        }
        let key = slot.key.clone();
        let held = book
            .records
            .get(&key)
            .ok_or(AgentError::NotFound)?
            .attached
            .is_some();
        if !reserved && !held && book.attached + book.reserved >= MAX_ATTACHED {
            return Err(AgentError::Cap);
        }
        let record = book.records.get_mut(&key).ok_or(AgentError::NotFound)?;
        let before = record.attached.replace(id);
        if let Some(before) = before {
            book.prompt_tickets.remove(&before);
            book.by_stream.remove(&before);
        } else {
            book.attached += 1;
        }
        book.by_stream.insert(id, key.clone());
        self.publish(&book, &key);
        drop(book);
        // The record shows one stream, so the one it showed before is ended:
        // left open it would keep a real stream the cap does not count, and
        // a second attach of the same session could open as many as it liked.
        // Its own end then reaches `stream_ended`, which ignores a stream
        // that is not the current one.
        if let Some(before) = before.filter(|&before| before != id) {
            let _ = self.sessions.close(before);
        }
        Ok(())
    }

    /// The stream of `key` ended or was detached: the record stays, stale,
    /// since its pane no longer reports (9.2-R13).
    ///
    /// # Errors
    /// [`AgentError::NotFound`].
    pub fn detach(&self, key: &SessionKey) -> Result<(), AgentError> {
        let mut book = self.book();
        let session = book.records.get(key).ok_or(AgentError::NotFound)?.attached;
        if let Some(session) = session {
            book.detach_current(session);
            self.publish(&book, key);
        }
        Ok(())
    }

    /// Checks this live stream and its current agent under the record lock.
    /// A confirmation belongs only to this call and must match both identifiers.
    ///
    /// # Errors
    /// Returns the reason to show in the skipped list, and the key that a
    /// user can confirm when the stream still shows that agent.
    pub fn gate_input(
        &self,
        id: SessionId,
        confirmed: Option<&InputConfirmation>,
    ) -> Result<(), Box<InputRefused>> {
        self.check_locked(&mut self.book(), id, confirmed)
    }

    /// The view's input epoch of `id` is now `epoch`: a write it decided at
    /// an older one is refused where its transport takes it. Kept as the
    /// newest seen, so a late call changes nothing. O(1), and O(n) over the
    /// sessions kept when `id` is new, which drops the closed ones.
    pub fn input_changed(&self, id: SessionId, epoch: u64) {
        let mut book = self.book();
        if !book.input_epochs.contains_key(&id) {
            book.input_epochs
                .retain(|session, _| self.sessions.meta(*session).is_ok());
            if self.sessions.meta(id).is_err() {
                return;
            }
        }
        let kept = book.input_epochs.entry(id).or_default();
        *kept = (*kept).max(epoch);
    }

    /// Adopt a write's epoch for each live pane unless it already knows a
    /// newer one. Under the record lock.
    fn accept_epochs(&self, book: &mut Book, guards: &[InputGuard]) -> Result<(), Refusal> {
        for guard in guards {
            if self.sessions.meta(guard.session).is_err() {
                return Err(Refusal::Retargeted);
            }
            let kept = book.input_epochs.entry(guard.session).or_default();
            if *kept > guard.epoch {
                return Err(Refusal::Retargeted);
            }
            *kept = guard.epoch;
        }
        Ok(())
    }

    /// Reserves capacity without holding the record lock, then validates and
    /// enqueues before any other evidence or confirmation can intervene. The
    /// write is decided once more where its transport takes the first byte,
    /// under the record lock: it goes out only if the transport takes it at
    /// once, within [`HANDOFF`], the agent still allows it and its `guards`
    /// still hold. Otherwise it is refused, as busy when only the transport
    /// or the time stood in the way, and nothing of it is sent.
    pub async fn write_input(
        self: &Arc<Self>,
        id: SessionId,
        text: String,
        confirmed: Option<&InputConfirmation>,
        guards: Vec<InputGuard>,
    ) -> Result<Result<(), Box<InputRefused>>, crate::session::SessionError> {
        let refused = move |key, refusal| {
            Box::new(InputRefused {
                skip: GateSkip { id, key, refusal },
                confirmation: None,
            })
        };
        let Some(permit) = self.sessions.try_reserve_input(id)? else {
            return Ok(Err(refused(None, Refusal::Busy)));
        };
        let nonblocking = text.contains(char::from(3));
        let admitted = Instant::now();
        let (reply, written) = tokio::sync::oneshot::channel();
        // Held only by the check and the report: once both are gone without
        // answering, the wait below ends.
        let answer = {
            let reply = Arc::new(Mutex::new(Some(reply)));
            move |result| {
                if let Some(reply) = reply.lock().unwrap_or_else(PoisonError::into_inner).take() {
                    let _ = reply.send(result);
                }
            }
        };
        {
            let mut book = self.book();
            if let Err(refused) = self.check_locked(&mut book, id, confirmed) {
                return Ok(Err(refused));
            }
            if let Err(refusal) = self.accept_epochs(&mut book, &guards) {
                return Ok(Err(refused(None, refusal)));
            }
            for guard in &guards {
                if let Some(seen) = guard.seen
                    && self.sessions.moved_on(guard.session, seen).unwrap_or(true)
                {
                    return Ok(Err(refused(None, Refusal::PromptMoved)));
                }
            }
            let source_echo = guards
                .iter()
                .any(|g| g.session != id && g.seen.is_some())
                .then(|| text.as_bytes().to_vec());
            let ticket = confirmed.and_then(|_| book.prompt_tickets.get(&id).cloned());
            let agents = Arc::downgrade(self);
            let decide = answer.clone();
            let check: crate::ports::BeginWrite =
                Box::new(move |start: &mut dyn FnMut() -> std::task::Poll<bool>| {
                    let Some(agents) = agents.upgrade() else {
                        return false;
                    };
                    let mut book = agents.book();
                    let result = if let Some(ticket) = &ticket {
                        agents
                            .ticket_holds(&book, id, ticket)
                            .then_some(())
                            .ok_or_else(|| {
                                refused(Some(ticket.offer.key.clone()), Refusal::Changed)
                            })
                    } else {
                        agents.check_locked(&mut book, id, None)
                    };
                    if let Err(refusal) = result {
                        decide(Err(refusal));
                        return false;
                    }
                    // The view's facts as the handoff finds them: a pane
                    // that left the broadcast, or a prompt that moved on,
                    // after the view asked.
                    if let Err(refusal) = agents.accept_epochs(&mut book, &guards) {
                        decide(Err(refused(None, refusal)));
                        return false;
                    }
                    if let Err(reason) = agents.sessions.start_guarded_input(
                        id,
                        &guards,
                        source_echo.as_deref().unwrap_or_default(),
                        || {
                            if admitted.elapsed() <= HANDOFF {
                                start()
                            } else {
                                std::task::Poll::Pending
                            }
                        },
                    ) {
                        decide(Err(refused(None, reason)));
                        return false;
                    }
                    // The confirmation is spent by the write it let out, and
                    // stays for a retry when the write was busy.
                    if ticket.is_some() {
                        book.prompt_tickets.remove(&id);
                    }
                    // The report sends the outcome of this first write.
                    true
                });
            let report: crate::ports::ReportWrite = Box::new(move |sent: bool| {
                answer(if sent {
                    Ok(())
                } else {
                    Err(refused(None, Refusal::Failed))
                });
            });
            match self
                .sessions
                .admit_text(id, permit, text, nonblocking, (check, report))
            {
                Ok(true) => {}
                Ok(false) => return Ok(Err(refused(None, Refusal::Busy))),
                Err(crate::session::SessionError::Transferring) => {
                    return Ok(Err(refused(None, Refusal::Transferring)));
                }
                Err(error) => return Err(error),
            }
        }
        written
            .await
            .map_err(|_| crate::session::SessionError::NotFound(id))
    }

    /// Whether the prompt a confirmation was offered for still stands: the
    /// stream shows the same agent, the offer is current, and the prompt's
    /// revision, time, kind and source are unchanged. Under the record lock.
    fn ticket_holds(&self, book: &Book, id: SessionId, ticket: &PromptTicket) -> bool {
        book.current_stream_key(id).as_ref() == Some(&ticket.offer.key)
            && book
                .prompt_tickets
                .get(&id)
                .is_some_and(|current| current.offer == ticket.offer)
            && self.sessions.meta(id).is_ok()
            && book.records.get(&ticket.offer.key).is_some_and(|record| {
                let state = record.state;
                agent_gate::check(&state) == Err(Refusal::NeedsInput)
                    && ticket.revision == state.prompt_revision()
                    && ticket.changed_at == state.changed_at()
                    && ticket.kind == state.input_kind()
                    && Some(ticket.source) == state.source()
            })
    }

    fn check_locked(
        &self,
        book: &mut Book,
        id: SessionId,
        confirmed: Option<&InputConfirmation>,
    ) -> Result<(), Box<InputRefused>> {
        let hard = |refusal| {
            Box::new(InputRefused {
                skip: GateSkip {
                    id,
                    key: None,
                    refusal,
                },
                confirmation: None,
            })
        };
        let meta = self.sessions.meta(id).map_err(|_| hard(Refusal::Gone))?;
        if meta.software_flow {
            return Err(hard(Refusal::SoftwareFlow));
        }
        let key = book.current_stream_key(id);
        let Some(key) = key else {
            return if confirmed.is_some() {
                Err(hard(Refusal::Changed))
            } else if meta.agent || meta.tmux_client {
                Err(hard(Refusal::Unknown))
            } else {
                Ok(())
            };
        };
        let state = book.records[&key].state;
        let refused = |refusal, confirmation| {
            Box::new(InputRefused {
                skip: GateSkip {
                    id,
                    key: Some(key.clone()),
                    refusal,
                },
                confirmation,
            })
        };
        let reason = agent_gate::check(&state).err();
        let prompt_source = state.source().filter(|_| {
            !meta.tmux_client && !state.is_stale() && reason == Some(Refusal::NeedsInput)
        });
        let Some(source) = prompt_source else {
            book.prompt_tickets.remove(&id);
            return if confirmed.is_some() {
                Err(refused(Refusal::Changed, None))
            } else if let Some(reason) = reason {
                Err(refused(reason, None))
            } else {
                Ok(())
            };
        };
        let same_prompt = book
            .prompt_tickets
            .get(&id)
            .filter(|ticket| {
                ticket.offer.key == key
                    && ticket.revision == state.prompt_revision()
                    && ticket.changed_at == state.changed_at()
                    && ticket.kind == state.input_kind()
                    && ticket.source == source
            })
            .map(|ticket| ticket.offer.clone());
        if let Some(offer) = &same_prompt
            && confirmed == Some(offer)
        {
            return Ok(());
        }
        let offer = same_prompt.unwrap_or_else(|| {
            book.next_ticket += 1;
            // A per-process salt prevents an offer surviving an app restart.
            let stamp = format!(
                "{:016x}-{}",
                book.by_stream.hasher().hash_one(0_u8),
                book.next_ticket
            );
            let offer = InputConfirmation {
                key: key.clone(),
                stamp,
            };
            book.prompt_tickets.insert(
                id,
                PromptTicket {
                    offer: offer.clone(),
                    revision: state.prompt_revision(),
                    changed_at: state.changed_at(),
                    kind: state.input_kind(),
                    source,
                },
            );
            offer
        });
        Err(refused(
            if confirmed.is_some() {
                Refusal::Changed
            } else {
                Refusal::NeedsInput
            },
            Some(offer),
        ))
    }

    /// Checks each target of an unattended send against its current stream.
    pub fn gate(&self, targets: &[SessionId]) -> Gated {
        let mut gated = Gated::default();
        for &id in targets {
            match self.gate_input(id, None) {
                Ok(()) => gated.allowed.push(id),
                Err(skipped) => gated.skipped.push(skipped.skip),
            }
        }
        gated
    }

    /// Sends the agent's cancel key to `key`: the user asked to stop.
    ///
    /// # Errors
    /// [`AgentError::NotFound`] and the runtime's.
    pub async fn cancel(&self, key: &SessionKey) -> Result<(), AgentError> {
        let (cli, mut pane, launch) = {
            let book = self.book();
            let record = book.records.get(key).ok_or(AgentError::NotFound)?;
            (record.cli, record.pane, record.agent.clone())
        };
        // A start that could not say which pane is the agent's left it
        // unknown. The host is asked now, after the key is verified, for the
        // pane that carries the launch key the start tagged its pane with,
        // and the pid of its process. A record with no launch key has no pane
        // asked. A cancel is never sent to "the active pane" or to "the only
        // pane": the answer serves this cancel and is not kept, and the key
        // goes through the host's check of the server, the pane's id and pid
        // and the tag. The tag only guards against mistakes: code running as
        // the same user in the session can read the launch key and set it.
        if pane.is_none()
            && launch.is_some()
            && let Ok(Some(found)) = self.runtime.locate_pane(key, launch.as_ref()).await
        {
            pane = Some(found);
        }
        Ok(self.runtime.cancel(key, cli, pane, launch.as_ref()).await?)
    }

    /// This device showed `key`'s result to the user.
    ///
    /// # Errors
    /// [`AgentError::NotFound`].
    pub fn seen(&self, key: &SessionKey) -> Result<(), AgentError> {
        self.update(key, |record| {
            record.seen_serial = record.state.result_serial();
        })
    }

    /// The record some launch pane of `launches` belongs to, on `key`'s host and
    /// server, if any: a session that holds another record's pane is not the
    /// place for a bare row of its own. O(launches).
    #[must_use]
    pub fn launches_owner(
        &self,
        key: &SessionKey,
        launches: &[crate::tmux::PaneLaunch],
    ) -> Option<SessionKey> {
        launches.iter().find_map(|launch| {
            self.launch_record(&key.host, &key.instance, &launch.agent, launch.pane)
        })
    }

    /// Shows `pane` of `window` of the control client `control` in a stream of its
    /// own, which streams to `sink`, and enrols it where its tag says it belongs.
    /// This is the one path a pane's stream takes (the command only calls it):
    ///
    /// 1. The sink is wrapped so the stream's end reaches the record it joins.
    /// 2. The control client shows the pane. A pane that carries a launch tag, or
    ///    any pane of a session flagged as an agent's, is an agent's stream: no
    ///    password fill, and its output waits for a screen model.
    /// 3. A held tap is set at once, which ends that wait and keeps the first
    ///    screen (the capture the client sends) until the decision.
    /// 4. The tag is read within [`TAG_QUERY_WAIT`] and the record it names is
    ///    looked up ([`Self::enroll_launch`]).
    ///
    /// A stream that joins nothing stays protected and shows its pane.
    ///
    /// # Errors
    /// Those of the control client's `attach_window`.
    #[expect(
        clippy::too_many_arguments,
        reason = "one pane of one client, its stream and the screen model"
    )]
    pub async fn show_pane(
        self: &Arc<Self>,
        tmux: &crate::tmux::TmuxSessions,
        screens: &dyn ScreenModel,
        control: crate::tmux::ControlId,
        window: tauminus_domain::WindowId,
        pane: tauminus_domain::PaneId,
        size: TerminalSize,
        sink: impl OutputSink,
    ) -> Result<SessionId, crate::tmux::TmuxError> {
        let (sink, stream) = self.sink(sink);
        let session = tmux
            .attach_window(control, window, pane, size, sink)
            .await?;
        let _ = stream.set(session);
        if let Some(held) = hold_for_enrolment(&self.sessions, session) {
            self.enroll_after(
                tmux.pane_launch(control, pane),
                session,
                &stream,
                screens,
                size,
                &held,
            )
            .await;
        }
        Ok(session)
    }

    /// Waits for `read`, the read of the pane's tag, up to the command deadline,
    /// and then decides as [`Self::enroll_launch`] does. A reply after the
    /// deadline, an error or an invalid reply is no read: the stream stays
    /// protected (the read at registration fails closed for fill), the held screen
    /// is dropped, and its status, which is advisory, is not read.
    pub async fn enroll_after(
        self: &Arc<Self>,
        read: impl Future<Output = Option<crate::tmux::PaneLaunch>>,
        session: SessionId,
        stream: &StreamHandle,
        screens: &dyn ScreenModel,
        size: TerminalSize,
        held: &HeldTap,
    ) {
        let launch = within_tag_wait(read).await;
        self.enroll_launch(launch, session, stream, screens, size, held);
    }

    /// The stream of a pane of a control client joins the record its tag names if
    /// the records vouch for it (the same host, the same tmux server, the same
    /// launch pane where the record knows it), and joins nothing otherwise, in
    /// which case the held tap is emptied and taken off. The moved or own pane's
    /// stream becomes the record's current stream, the stream it had is closed, and
    /// what the held tap kept goes to the screen model first. No record is made
    /// from a tag.
    pub fn enroll_launch(
        self: &Arc<Self>,
        launch: Option<crate::tmux::PaneLaunch>,
        session: SessionId,
        stream: &StreamHandle,
        screens: &dyn ScreenModel,
        size: TerminalSize,
        held: &HeldTap,
    ) {
        let record = launch.and_then(|launch| {
            self.launch_record(
                &launch.server.host,
                &launch.server.instance,
                &launch.agent,
                launch.pane,
            )
        });
        let joined = record
            .and_then(|key| self.reserve(&key).ok())
            .is_some_and(|slot| {
                self.stream_started_replaying(slot, session, stream, screens, size, Some(held))
                    .is_ok()
            });
        if !joined {
            held.discard();
            let _ = self.sessions.set_tap(session, TapKind::Agent, None);
        }
    }

    /// The record a pane's launch tag names, if the tag can be trusted to name
    /// it: the record is the one with launch key `agent`, on `host`, on the tmux
    /// server `instance`, and where the record knows its launch pane (id and
    /// pid) it is `pane`. Anything else is `None`: a key of another host, of
    /// another server, an unknown key, and a pane the record was not launched in.
    /// A tag proves nothing about who wrote it, so this binds status to a record
    /// the user already has and never makes one. O(1).
    #[must_use]
    pub fn launch_record(
        &self,
        host: &HostRef,
        instance: &tauminus_domain::RuntimeInstance,
        agent: &LaunchToken,
        pane: LaunchPane,
    ) -> Option<SessionKey> {
        let book = self.book();
        let key = book.by_agent.get(agent)?;
        let record = book.records.get(key)?;
        (&key.host == host
            && &key.instance == instance
            && record.pane.is_none_or(|launched| launched == pane))
        .then(|| key.clone())
    }

    /// Whether `key` is an agent session: it has a record. What attaches such
    /// a session flags it, so no password or agent forwarding goes to it.
    pub fn is_agent(&self, key: &SessionKey) -> bool {
        self.book().records.contains_key(key)
    }

    /// Follows the link to `host`: every time it stops being usable the
    /// host's records go stale (9.2-R13), once per loss and never removed, and
    /// when the link's owner drops the host, the runtime forgets what it kept
    /// of unconfirmed starts there. The task holds the use case weakly and
    /// ends with the link's status channel.
    ///
    /// A watcher follows one link incarnation (one status channel). A caller
    /// that finds a newer link than the one it registered for the host calls
    /// this again: the new watcher is the current one at once, and the replaced
    /// watcher changes nothing when it ends, whether its channel closed or it was
    /// cancelled. Runtime cleanup uses the captured launch link: a delayed
    /// notification for a retired link preserves live replacement-link attempts.
    pub fn watch_link(
        self: &Arc<Self>,
        host: HostId,
        mut status: watch::Receiver<LinkStatus>,
    ) -> tokio::task::JoinHandle<()> {
        let weak = Arc::downgrade(self);
        let at = HostRef::Saved(host);
        let mine = {
            let mut book = self.book();
            book.watcher_count += 1;
            let mine = book.watcher_count;
            book.watchers.insert(at.clone(), mine);
            mine
        };
        // Moved into the task before it is first polled, so a task that is
        // cancelled before it ran ends the same way.
        let mut end = WatcherEnd {
            sessions: weak,
            host: at,
            mine,
            closed: false,
        };
        tokio::spawn(async move {
            // The first pass sets the host's state from the link as it is, whatever
            // was set before the task ran: a loss marked by a restore that the link
            // has since come back from is ended here, not left to a transition
            // this task never sees.
            let mut was_lost = None;
            loop {
                let lost = status.borrow_and_update().is_lost();
                let Some(sessions) = end.sessions.upgrade() else {
                    return;
                };
                {
                    let mut book = sessions.book();
                    if book.watchers.get(&end.host) == Some(&end.mine) {
                        match link_edge(was_lost, lost) {
                            LinkEdge::Lost => sessions.lose(&mut book, &end.host),
                            LinkEdge::Regained => {
                                book.lost.remove(&end.host);
                            }
                            LinkEdge::None => {}
                        }
                    }
                }
                was_lost = Some(lost);
                drop(sessions);
                if status.changed().await.is_err() {
                    end.closed = true;
                    drop(end);
                    return;
                }
            }
        })
    }

    /// A stream of an agent session is attached with nothing held for the
    /// screen model: [`Self::stream_started_replaying`] without a held tap. A
    /// fixture of the tests of this crate and of its users: production attaches
    /// through the enrolment, which always has a held tap.
    ///
    /// # Errors
    /// As [`Self::stream_started_replaying`].
    #[cfg(any(test, feature = "testing"))]
    pub fn stream_started(
        self: &Arc<Self>,
        slot: AttachSlot,
        session: SessionId,
        stream: &StreamHandle,
        screens: &dyn ScreenModel,
        size: TerminalSize,
    ) -> Result<(), AgentError> {
        self.stream_started_replaying(slot, session, stream, screens, size, None)
    }

    /// A stream of an agent session is attached: the record shows it
    /// attached, and the pane's screen model starts reporting on it. `slot`
    /// was reserved before the stream opened, so the cap held before any
    /// stream opened; `session` is the stream. The screen model's signals
    /// feed [`Self::pane`] until the stream ends. A pane's status comes from
    /// its screen; the host's hook journal ([`Self::journal`]) and the process
    /// check ([`Self::follow_processes`]) are other sources, fed by their own
    /// tasks.
    ///
    /// What the [`HeldTap`] on the stream kept is handed to the screen model,
    /// in order, before the model's tap takes the held tap's place, so the
    /// screen the stream showed first (a control client's capture) is read by
    /// the model though it arrived before the decision to enrol.
    ///
    /// # Errors
    /// [`AgentError::NotFound`] when the record went or the session ended
    /// meanwhile, and [`AgentError::Cap`]; nothing stays attached then.
    pub fn stream_started_replaying(
        self: &Arc<Self>,
        slot: AttachSlot,
        session: SessionId,
        stream: &StreamHandle,
        screens: &dyn ScreenModel,
        size: TerminalSize,
        held: Option<&HeldTap>,
    ) -> Result<(), AgentError> {
        let key = slot.key.clone();
        self.attach(slot, session)?;
        // A stream that ended before it was registered had no record to
        // detach: the flag is set before the end looks for the record and
        // read after the stream was registered, so one of the two sees the
        // other.
        if stream.has_ended() {
            self.stream_closed(session, stream.was_lost());
            return Err(AgentError::NotFound);
        }
        let agent = self
            .book()
            .records
            .get(&key)
            .and_then(|record| record.cli)
            .map_or("unknown", AgentCli::id);
        let (signals, mut heard) = tokio::sync::mpsc::channel(64);
        let tap = screens.watch(&key.host, agent, size, signals);
        // The held tap forwards to the model from here to the swap, so no byte
        // falls between what it kept and what the pump reads next.
        if let Some(held) = held {
            held.release(&tap);
        }
        if self
            .sessions
            .set_tap(session, TapKind::Agent, Some(tap))
            .is_err()
        {
            self.stream_ended(session);
            return Err(AgentError::NotFound);
        }
        // The record may have learned its CLI between the read above and the
        // tap taking its place (a start's reconciliation holds the same lock
        // and tells the tap that is in the slot then): read again, now that
        // the tap is in the slot, so one of the two sees the other.
        let current = self
            .book()
            .records
            .get(&key)
            .filter(|record| record.attached == Some(session))
            .and_then(|record| record.cli)
            .map_or("unknown", AgentCli::id);
        if current != agent {
            self.sessions.set_agent_of_tap(session, current);
        }
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            while let Some(signal) = heard.recv().await {
                let Some(sessions) = weak.upgrade() else {
                    return;
                };
                if sessions.pane(session, &signal).is_err() {
                    return;
                }
            }
        });
        Ok(())
    }

    /// The stream `session` ended: its record stays, detached and stale,
    /// since its pane no longer reports (9.2-R13). A plain agent's process
    /// ended with its stream, so its record goes. A stream that is not the
    /// record's current one, replaced by a later attach, changes nothing.
    pub fn stream_ended(&self, session: SessionId) {
        self.stream_closed(session, false);
    }

    /// The connection of stream `session` was lost. Every record stays,
    /// detached and stale with its last known state, a plain agent's too:
    /// its process may still run on the host, and a lost connection never
    /// makes a session disappear or look finished (9.4).
    pub fn stream_lost(&self, session: SessionId) {
        self.stream_closed(session, true);
    }

    fn stream_closed(&self, session: SessionId, lost: bool) {
        let mut book = self.book();
        if let Some(key) = book.detach_current(session) {
            if !lost && key.instance.kind() == tauminus_domain::RuntimeKind::Plain {
                drop(book);
                let _ = self.remove(&key);
                return;
            }
            self.publish(&book, &key);
        }
    }

    /// `inner` as the sink of a stream the lifecycle follows: the output and
    /// the end pass through, and the end detaches the record. The handle is
    /// where the stream's id goes once the session is attached.
    pub fn sink<S: OutputSink>(self: &Arc<Self>, inner: S) -> (StreamSink<S>, Arc<StreamHandle>) {
        let handle = Arc::new(StreamHandle::default());
        (
            StreamSink {
                inner,
                sessions: Arc::downgrade(self),
                handle: Arc::clone(&handle),
            },
            handle,
        )
    }

    /// Every row now.
    pub fn rows(&self) -> Vec<AgentRow> {
        self.book().rows()
    }

    /// Streams the list: every row first, then each change.
    pub fn subscribe(&self) -> AgentList {
        let book = self.book();
        AgentList {
            first: Some(book.rows()),
            changes: self.changes.subscribe(),
            book: Arc::clone(&self.book),
        }
    }
}

/// A stream's sink that tells the use case when the stream ends. See
/// [`AgentSessions::sink`].
#[derive(Debug)]
pub struct StreamSink<S> {
    inner: S,
    sessions: std::sync::Weak<AgentSessions>,
    handle: Arc<StreamHandle>,
}

/// What a [`StreamSink`] shares with the code that attaches its stream: the
/// stream's id once the session exists, and whether the stream ended already.
/// The end can come before the id is known, or before the record shows the
/// stream; the flag keeps it, and [`AgentSessions::stream_started`] reads it
/// after registering the stream.
#[derive(Debug, Default)]
pub struct StreamHandle {
    session: std::sync::OnceLock<SessionId>,
    ended: std::sync::atomic::AtomicBool,
    /// The end was a lost connection.
    lost: std::sync::atomic::AtomicBool,
}

impl StreamHandle {
    /// Records the id of the stream's session, once.
    ///
    /// # Errors
    /// The id given, when one was set already.
    pub fn set(&self, session: SessionId) -> Result<(), SessionId> {
        self.session.set(session)
    }

    /// Whether the stream ended already.
    pub fn has_ended(&self) -> bool {
        self.ended.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Whether the stream ended by losing its connection.
    fn was_lost(&self) -> bool {
        self.lost.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl<S> StreamSink<S> {
    fn ended(&self, lost: bool) {
        // The flags first: a stream that is registered after this point
        // reads them, and one registered before is found below.
        self.handle
            .lost
            .store(lost, std::sync::atomic::Ordering::SeqCst);
        self.handle
            .ended
            .store(true, std::sync::atomic::Ordering::SeqCst);
        if let (Some(sessions), Some(session)) =
            (self.sessions.upgrade(), self.handle.session.get())
        {
            sessions.stream_closed(*session, lost);
        }
    }
}

impl<S: OutputSink> OutputSink for StreamSink<S> {
    fn send_output(&self, batch: Vec<u8>) -> Result<(), SinkClosed> {
        let sent = self.inner.send_output(batch);
        if sent.is_err() {
            // The view closed: the session ends its stream without a word to
            // the sink (`Pump::deliver`), so this is the only place the end
            // is certain.
            self.ended(false);
        }
        sent
    }

    fn send_exit(&self, code: Option<u32>) {
        self.inner.send_exit(code);
        self.ended(false);
    }

    fn send_lost(&self) {
        self.inner.send_lost();
        self.ended(true);
    }
}

/// The end of a link watcher, run when its task ends or is dropped. Only the
/// watcher that is still the current one of its host clears the registration; one
/// that a newer watcher replaced leaves what the newer one set. A watcher whose
/// channel closed (the host was removed) also ends the host's loss and tells the
/// runtime; one that was cancelled leaves the loss as it is, for the next watcher's
/// first pass to settle from the link.
struct WatcherEnd {
    sessions: std::sync::Weak<AgentSessions>,
    host: HostRef,
    mine: u64,
    closed: bool,
}

impl Drop for WatcherEnd {
    fn drop(&mut self) {
        let Some(sessions) = self.sessions.upgrade() else {
            return;
        };
        let current = {
            let mut book = sessions.book();
            let current = book.watchers.get(&self.host) == Some(&self.mine);
            if current {
                book.watchers.remove(&self.host);
                if self.closed {
                    book.lost.remove(&self.host);
                }
            }
            current
        };
        if current && self.closed {
            sessions.runtime.host_removed(&self.host);
        }
    }
}

/// The end of a journal follower, run by its drop: the cleanup is the use case's
/// `journal_ended`, which is synchronous (a std lock, nothing awaited) and checks
/// under it that the follower is still the host's current one, so it runs
/// the same when the task ended, was aborted or never started, and an older follower's
/// end after a newer one was installed is a no-op.
struct FollowerEnd {
    sessions: std::sync::Weak<AgentSessions>,
    host: HostRef,
    follower: u64,
}

impl Drop for FollowerEnd {
    fn drop(&mut self) {
        if let Some(sessions) = self.sessions.upgrade() {
            sessions.journal_ended(&self.host, self.follower);
        }
    }
}

/// The end of a process poller, run by its drop: when it is still the host's
/// current poller, the rows stop saying that process exits are checked.
struct PollerEnd {
    sessions: std::sync::Weak<AgentSessions>,
    host: HostRef,
    poller: u64,
}

impl Drop for PollerEnd {
    fn drop(&mut self) {
        let Some(sessions) = self.sessions.upgrade() else {
            return;
        };
        let mut book = sessions.book();
        if book.pollers.get(&self.host) == Some(&self.poller) {
            book.pollers.remove(&self.host);
            sessions.set_process_in(&mut book, &self.host, false);
        }
    }
}

/// One of the [`MAX_ATTACHED`] streams, reserved for one attach. Dropped
/// before [`AgentSessions::attach`], it frees the stream.
#[derive(Debug)]
pub struct AttachSlot {
    book: Arc<Mutex<Book>>,
    key: SessionKey,
    counted: bool,
}

impl Drop for AttachSlot {
    fn drop(&mut self) {
        if self.counted {
            self.book
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .reserved -= 1;
        }
    }
}

/// A subscription to the list.
#[derive(Debug)]
pub struct AgentList {
    first: Option<Vec<AgentRow>>,
    changes: broadcast::Receiver<AgentChange>,
    book: Arc<Mutex<Book>>,
}

impl AgentList {
    /// The next event; `None` once the use case is gone. A subscriber that
    /// fell more than [`CHANGES`] behind gets every row again.
    pub async fn next(&mut self) -> Option<ListEvent> {
        if let Some(rows) = self.first.take() {
            return Some(ListEvent::Rows(rows));
        }
        match self.changes.recv().await {
            Ok(change) => Some(ListEvent::Change(change)),
            Err(broadcast::error::RecvError::Lagged(_)) => {
                let book = self.book.lock().unwrap_or_else(PoisonError::into_inner);
                // Changes queued before this read are in the rows.
                self.changes = self.changes.resubscribe();
                Some(ListEvent::Rows(book.rows()))
            }
            Err(broadcast::error::RecvError::Closed) => None,
        }
    }
}

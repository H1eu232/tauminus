// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The status of one agent launch, changed only by evidence (spec 2.1 to
//! 2.3, ADR 0037).
//!
//! A status has two independent layers: what the agent does now
//! ([`Activity`]) and how its last turn ended ([`TurnResult`], or none when
//! not known). [`apply`] is the only way to change either layer, and it takes
//! one piece of [`Evidence`]. There is no clock input: a timer, silence, a
//! closed tab or a lost connection are not evidence and cannot be applied. A
//! lost connection marks the state stale with [`AgentState::mark_stale`], and
//! a journal gap with [`AgentState::mark_gap`]; neither changes a layer.
//!
//! # Sources and precedence
//!
//! Evidence comes from five sources, ranked from strongest to weakest:
//! [`Source::Hook`], [`Source::Osc7501`], [`Source::Screen`],
//! [`Source::Weak`] (OSC 9, OSC 777, BEL) and [`Source::Process`].
//!
//! Plan section 3.7 ranks four sources (hook 3, OSC 7501 2, screen rule 1,
//! process 0). [`Source::Weak`] is a fifth source between screen and process:
//! it numbers its reports on its own and never holds the status (rule 4).
//!
//! 1. Each source numbers its reports. A report whose number is not above the
//!    last one accepted from the same source is dropped and changes nothing,
//!    the stale mark included.
//! 2. An accepted hook, OSC 7501 or screen report makes its source live for
//!    the rest of the run, whether or not it changes the status. The highest
//!    live source holds the status. A report from a lower source changes
//!    nothing and is kept as [`AgentState::outranked`] when it disagrees, for
//!    Explain status. The one exception: a lower source that agrees on Needs
//!    input gives its kind when the holder gave none (spec 2.3). No timer
//!    ends precedence; only evidence does: OSC 7501 `clear` or a hook's
//!    session end releases that source, and the process exit releases every
//!    source. A `clear` changes the activity to Unknown only when OSC 7501
//!    held the status, and ends a turn in progress Unconfirmed.
//! 3. Screen rules set the activity. A turn they see end, or a move from
//!    Working or Needs input to Idle without a result, is Unconfirmed.
//! 4. Weak evidence never joins the live set and only suggests Needs input
//!    with no kind, while no hook, OSC 7501 or screen source is live.
//!    [`AgentState::source`] then says [`Source::Weak`], and the
//!    view shows the Needs input as a suggestion. A suggestion is no turn:
//!    an exit, an Idle report, a `clear` or a session end after it ends no
//!    turn and keeps the result. Issue #149: weak evidence can only suggest
//!    Needs input.
//! 5. Only a cancel report ([`HookReport::Cancelled`]) sets Cancelled, at any
//!    activity: Codex sends `Interrupt` on every Esc, and ADR 0037 takes each
//!    one as the user asking to stop. Cancelling is a view state of the device
//!    that sent the cancel and is never held here.
//! 6. The process exit ends the run: the activity becomes Unknown, and a turn
//!    in progress ends by the exit cause ([`ExitCause`]). After it, only late
//!    hook and OSC 7501 reports from a source at or above the one that held
//!    the status are taken, and only for how the last turn ended: a hook line
//!    written before the exit can arrive after it.
//! 7. A stale mark ends when the source it names reports again, or when a
//!    hook, OSC 7501 or screen report holds the status. Weak and process
//!    reports never end it.
//!
//! 8. A permission prompt the screen shows cannot be hidden from the terminal
//!    stream. OSC 7501 reaches the app through the pane's own output, so any
//!    program that can print to the pane, a file shown with `cat` for one,
//!    can forge a report, and an OSC `idle` outranks the screen rules (rule
//!    2) and would let the send gate pass over a real prompt (ADR 0038, spec
//!    9.1-R9: no automatic input answers a permission request). While the
//!    last accepted screen report is Needs input, the status shown and given
//!    to the gate is Needs input whatever OSC 7501 or a bell says: a forged
//!    report adds noise and unlocks nothing. The OSC holder's own status is
//!    kept underneath and shows again when the screen stops showing the
//!    prompt. A live hook is not stream evidence (the host's journal carries
//!    it), so it keeps its precedence and the rule does not apply to it.
//!
//! One [`AgentState`] follows one agent launch (one `TAUMINUS_AGENT` key,
//! ADR 0037). A new launch starts a new state.
//!
//! # Cost
//!
//! [`apply`] is O(1) time and space: a fixed array of five sequence numbers,
//! a bit set of live sources and a few copied enums. [`AgentState`] is
//! `Copy`.

use crate::osc_status::StatusState;

/// What the agent does now (spec 2.1). Cancelling is not here: the device
/// that sent a cancel shows it while its own request is open (ADR 0037,
/// amended 2026-12-02).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Activity {
    /// Launch requested, readiness not confirmed.
    Starting,
    /// The agent confirmed it is processing.
    Working,
    /// The agent waits for the user. [`AgentState::input_kind`] gives the
    /// kind when a source gave one.
    NeedsInput,
    /// The agent waits for a new task. Input still needs the user.
    Idle,
    /// Not enough reliable data.
    Unknown,
}

/// How the last turn ended (spec 2.2). `Option::None` means not known, never
/// success.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TurnResult {
    /// Ended with evidence of success: a hook or OSC 7501 `done`.
    Completed,
    /// A confirmed error: a hook or OSC 7501 `error`.
    Failed,
    /// The user cancelled and a cancel report confirmed it.
    Cancelled,
    /// The process died uncleanly during a turn, without a cancel report.
    Interrupted,
    /// The turn ended with no evidence of its result.
    Unconfirmed,
}

/// What Needs input waits for, when a source says (spec 2.1, 2.3-R2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InputKind {
    Permission,
    Question,
    /// OSC 7501 `auth`.
    SignIn,
}

/// Where evidence comes from. The derived order is the rank, weakest first,
/// so `Source::Hook > Source::Osc7501`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Source {
    /// The agent process: running or exited.
    Process,
    /// OSC 9, OSC 777 or BEL: weak evidence of Needs input only. Not in the
    /// rank of plan section 3.7: it has its own sequence numbers and never
    /// holds the status.
    Weak,
    /// A screen rule matched against the end of the rendered screen.
    Screen,
    /// An OSC 7501 report from the agent.
    Osc7501,
    /// The agent CLI's hooks or official integration.
    Hook,
}

/// The highest number a launch's first hook line may carry, and the most a
/// later one may jump above the last accepted. `tauminus-guard status` numbers
/// each launch from 1, one up per event (two after a lost lock wait, which marks
/// the number it skipped), so the first line a reader sees of a launch is 1 or
/// 2, and a gap is the few events a lock timeout or a rotation lost. A line past
/// these bounds is not the helper's counting: the launch key sits in the
/// environment of the agent and of every program it starts, so any of them can
/// append a line with a number near `u64::MAX`, which would otherwise make every
/// later real line a "repeat" for good. Such a line is malformed: dropped, and
/// never stored as the last number. A forged number within the bound moves the
/// barrier by at most this much, which a few real events pass.
pub const MAX_SEQ_JUMP: u64 = 1024;
/// See [`MAX_SEQ_JUMP`]: the bound of a launch's first line.
pub const MAX_FIRST_SEQ: u64 = 1024;

/// Whether a hook line numbered `seq` is within the bounds of the helper's
/// counting, given the last number accepted for its launch (`None` before the
/// first). A number at or below the last is a repeat and is judged elsewhere. O(1).
#[must_use]
pub const fn hook_seq_in_bounds(last: Option<u64>, seq: u64) -> bool {
    match last {
        None => seq <= MAX_FIRST_SEQ,
        Some(last) => seq <= last.saturating_add(MAX_SEQ_JUMP),
    }
}

impl Source {
    /// Every source, weakest first.
    pub const ALL: [Self; 5] = [
        Self::Process,
        Self::Weak,
        Self::Screen,
        Self::Osc7501,
        Self::Hook,
    ];

    const fn index(self) -> usize {
        self as usize
    }

    const fn bit(self) -> u8 {
        1 << self.index()
    }
}

/// Milliseconds since the Unix epoch on the host's clock. All evidence of one
/// state uses one clock; the caller converts. Time is recorded, never used to
/// decide a status.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HostTime(pub u64);

/// A report's number within its source and when the host saw it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Stamp {
    /// Strictly increasing per source. A number not above the last accepted
    /// one from the same source marks a stale or repeated delivery.
    pub seq: u64,
    pub at: HostTime,
}

/// How a hook says a turn ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Outcome {
    Completed,
    Failed,
}

/// What a hook event says, after the adapter maps the CLI's event names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HookReport {
    /// The session started or the agent waits for a new task.
    Idle,
    /// A prompt was submitted or a tool runs.
    Working,
    NeedsInput(Option<InputKind>),
    TurnEnded(Outcome),
    /// The user asked the agent to stop, for example Codex `Interrupt` on
    /// Esc. The only evidence that sets [`TurnResult::Cancelled`], and it
    /// sets it at any activity (ADR 0037, the cancel wait).
    Cancelled,
    /// The agent session ended: the activity is Unknown, a turn in progress
    /// ends Unconfirmed, and the hook releases its precedence.
    SessionEnded,
}

/// What a screen rule matched. A screen rule cannot report success or
/// failure: a turn end it sees is Unconfirmed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScreenReport {
    Idle,
    Working,
    NeedsInput(Option<InputKind>),
    TurnEnded,
}

/// What is known of the agent process alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProcessReport {
    /// The process runs. Says nothing about activity: a live process is not
    /// Working, so this only turns Starting into Unknown.
    Running,
    /// The process exited, with its cause (spec 2.5).
    Exited(ExitCause),
}

/// Why the agent process exited (spec 2.5: closed by the user, exited by
/// itself, killed by a signal).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExitCause {
    /// The user closed the agent through Tauminus, for example End session.
    /// The adapter reports it only when its own close request ended the
    /// process.
    ClosedByUser,
    /// The process exited by itself with this status.
    Exited { code: i32 },
    /// A signal the user did not send through Tauminus killed the process.
    Signal { signal: i32 },
    /// The process is gone and the host did not say how: the pane or its
    /// session ended and the host keeps no status for it (tmux keeps a dead
    /// pane's status only for a user who sets `remain-on-exit`). No status is
    /// made up: a turn in progress ends with no evidence of its result.
    Unknown,
}

impl ExitCause {
    /// The result of a turn the exit ended. Spec 2.2: Interrupted is a stop
    /// or death without anyone asking, so a non-zero status or a signal is
    /// Interrupted. A close by the user is a stop someone asked for, but no
    /// cancel was sent and confirmed, so it is not Cancelled either: the turn
    /// ended with no evidence of its result, which is Unconfirmed. So is a
    /// turn the agent ended itself with status 0, and one that ended with no
    /// status known.
    const fn turn_result(self) -> TurnResult {
        match self {
            Self::ClosedByUser | Self::Exited { code: 0 } | Self::Unknown => {
                TurnResult::Unconfirmed
            }
            Self::Exited { .. } | Self::Signal { .. } => TurnResult::Interrupted,
        }
    }
}

/// One piece of evidence. These are the only inputs [`apply`] takes; closing
/// a tab, losing a connection and a clock tick have no variant.
///
/// ```compile_fail,E0599
/// use tauminus_domain::agent_status::{Evidence, HostTime, Stamp};
/// let _ = Evidence::TabClosed(Stamp { seq: 1, at: HostTime(0) });
/// ```
///
/// ```compile_fail,E0599
/// use tauminus_domain::agent_status::{Evidence, HostTime, Stamp};
/// let _ = Evidence::ConnectionLost(Stamp { seq: 1, at: HostTime(0) });
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Evidence {
    Hook(Stamp, HookReport),
    /// A parsed OSC 7501 report of the root record from
    /// [`crate::osc_status::OscScanner`]. `done` is Completed, `error` is
    /// Failed, `clear` releases the source.
    Osc7501(Stamp, StatusState),
    Screen(Stamp, ScreenReport),
    /// OSC 9, OSC 777 or BEL: suggests Needs input, with no kind.
    Weak(Stamp),
    Process(Stamp, ProcessReport),
}

impl Evidence {
    pub const fn source(&self) -> Source {
        match self {
            Self::Hook(..) => Source::Hook,
            Self::Osc7501(..) => Source::Osc7501,
            Self::Screen(..) => Source::Screen,
            Self::Weak(..) => Source::Weak,
            Self::Process(..) => Source::Process,
        }
    }

    pub const fn stamp(&self) -> Stamp {
        match *self {
            Self::Hook(stamp, _)
            | Self::Osc7501(stamp, _)
            | Self::Screen(stamp, _)
            | Self::Weak(stamp)
            | Self::Process(stamp, _) => stamp,
        }
    }

    /// The transition a non-process report asks for.
    const fn step(&self) -> Option<Step> {
        Some(match *self {
            Self::Hook(_, report) => match report {
                HookReport::Idle => Step::Idle,
                HookReport::Working => Step::Working,
                HookReport::NeedsInput(kind) => Step::NeedsInput(kind),
                HookReport::TurnEnded(Outcome::Completed) => Step::End(TurnResult::Completed),
                HookReport::TurnEnded(Outcome::Failed) => Step::End(TurnResult::Failed),
                HookReport::Cancelled => Step::Cancel,
                HookReport::SessionEnded => Step::SessionEnd,
            },
            Self::Osc7501(_, state) => match state {
                StatusState::Idle => Step::Idle,
                StatusState::Working => Step::Working,
                StatusState::Blocked(kind) => Step::NeedsInput(kind),
                StatusState::Done => Step::End(TurnResult::Completed),
                StatusState::Error => Step::End(TurnResult::Failed),
                StatusState::Clear => Step::Release,
            },
            Self::Screen(_, report) => match report {
                ScreenReport::Idle => Step::Idle,
                ScreenReport::Working => Step::Working,
                ScreenReport::NeedsInput(kind) => Step::NeedsInput(kind),
                ScreenReport::TurnEnded => Step::End(TurnResult::Unconfirmed),
            },
            Self::Weak(_) => Step::Suggest,
            Self::Process(..) => return None,
        })
    }
}

/// A transition, independent of the source that asked for it.
#[derive(Debug, Clone, Copy)]
enum Step {
    Idle,
    Working,
    NeedsInput(Option<InputKind>),
    /// Weak evidence: Needs input, suggested only.
    Suggest,
    End(TurnResult),
    Cancel,
    /// OSC 7501 `clear`: the source withdraws its status. A turn in progress
    /// ends Unconfirmed, as at a session end.
    Release,
    SessionEnd,
}

/// The two layers and the Needs input kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct View {
    activity: Activity,
    /// `Some` only while `activity` is `NeedsInput`.
    kind: Option<InputKind>,
    result: Option<TurnResult>,
    /// Whether only weak evidence suggested this Needs input, with no turn
    /// known to run. `false` unless `activity` is `NeedsInput`.
    suggested: bool,
}

impl View {
    /// Whether a turn is known to be in progress. A Needs input that weak
    /// evidence only suggested is not one (module rule 4).
    const fn in_turn(self) -> bool {
        matches!(self.activity, Activity::Working | Activity::NeedsInput) && !self.suggested
    }

    /// The view after `step`, and whether the step ended a turn.
    fn after(self, step: Step) -> (Self, bool) {
        let in_turn = self.in_turn();
        let to = |activity, result| Self {
            activity,
            kind: None,
            result,
            suggested: false,
        };
        match step {
            Step::Working => (to(Activity::Working, self.result), false),
            Step::Idle if in_turn => (to(Activity::Idle, Some(TurnResult::Unconfirmed)), true),
            Step::NeedsInput(kind) => {
                // Within one Needs input episode, a report with no kind keeps
                // the kind an earlier report gave; a new episode starts empty.
                let kept = if self.activity == Activity::NeedsInput {
                    self.kind
                } else {
                    None
                };
                let view = Self {
                    activity: Activity::NeedsInput,
                    kind: kind.or(kept),
                    result: self.result,
                    suggested: false,
                };
                (view, false)
            }
            // A suggestion keeps a Needs input as it is, and outside a turn
            // starts no turn.
            Step::Suggest if self.activity == Activity::NeedsInput => (self, false),
            Step::Suggest => {
                let view = Self {
                    activity: Activity::NeedsInput,
                    kind: None,
                    result: self.result,
                    suggested: !in_turn,
                };
                (view, false)
            }
            Step::End(result) => (to(Activity::Idle, Some(result)), true),
            // ADR 0037, the cancel wait: every cancel report is the user
            // asking to stop and sets Cancelled, also at Idle, Starting or
            // Unknown. Codex sends one on every Esc.
            Step::Cancel => (to(Activity::Idle, Some(TurnResult::Cancelled)), true),
            Step::Idle => (to(Activity::Idle, self.result), false),
            Step::Release | Step::SessionEnd if in_turn => {
                (to(Activity::Unknown, Some(TurnResult::Unconfirmed)), true)
            }
            Step::Release | Step::SessionEnd => (to(Activity::Unknown, self.result), false),
        }
    }
}

/// The run as the evidence last described it before the process exited, kept
/// so a late report can still settle how the last turn ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Ended {
    run: View,
    cause: ExitCause,
    /// The source that held the status at the exit.
    holder: Option<Source>,
}

impl Ended {
    /// The result shown after the exit: a turn still in progress in `run`
    /// ended with the exit.
    fn result(self) -> Option<TurnResult> {
        if self.run.in_turn() {
            Some(self.cause.turn_result())
        } else {
            self.run.result
        }
    }
}

/// The prompt the screen shows, with its kind when the rule gave one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ScreenPrompt(Option<InputKind>);

/// The status of one agent launch, with when it last changed, when its
/// source last confirmed it, and which source that was (spec 2.3-R8).
///
/// Invariants: `input_kind` is `Some` only while the activity is
/// `NeedsInput`; `changed_at <= confirmed_at`; both times never decrease.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AgentState {
    view: View,
    prompt_revision: u64,
    result_serial: u64,
    source: Option<Source>,
    changed_at: HostTime,
    confirmed_at: HostTime,
    stale: Option<Stale>,
    /// Bit set over [`Source::index`] of the hook, OSC 7501 and screen
    /// sources that hold precedence in this run.
    live: u8,
    last_seq: [Option<u64>; Source::ALL.len()],
    /// A verified break in the hook journal was passed: the next hook report
    /// is the new baseline of the numbers, at whatever number it carries. See
    /// [`AgentState::resync_hook`].
    hook_resync: bool,
    ended: Option<Ended>,
    outranked: Option<Evidence>,
    /// The last accepted screen report was Needs input, with its kind. See
    /// module rule 8.
    screen_danger: Option<ScreenPrompt>,
}

impl AgentState {
    /// A launch Tauminus requested: Starting until evidence arrives.
    pub const fn launched(at: HostTime) -> Self {
        Self::new(Activity::Starting, at)
    }

    /// An agent found running, with no evidence yet: Unknown.
    pub const fn discovered(at: HostTime) -> Self {
        Self::new(Activity::Unknown, at)
    }

    const fn new(activity: Activity, at: HostTime) -> Self {
        Self {
            view: View {
                activity,
                kind: None,
                result: None,
                suggested: false,
            },
            result_serial: 0,
            prompt_revision: 0,
            source: None,
            changed_at: at,
            confirmed_at: at,
            stale: None,
            live: 0,
            last_seq: [None; Source::ALL.len()],
            hook_resync: false,
            ended: None,
            outranked: None,
            screen_danger: None,
        }
    }

    /// Whether the screen's Needs input overrides the status the holder
    /// gave (module rule 8): the screen shows a prompt now, no hook holds,
    /// the run has not ended and the holder's own status is not Needs input.
    const fn screen_danger_overrides(&self) -> bool {
        self.screen_danger.is_some()
            && self.live & Source::Hook.bit() == 0
            && self.ended.is_none()
            && !matches!(self.view.activity, Activity::NeedsInput)
    }

    pub const fn activity(&self) -> Activity {
        if self.screen_danger_overrides() {
            Activity::NeedsInput
        } else {
            self.view.activity
        }
    }

    /// The Needs input kind, `None` when no source gave one or the activity
    /// is not Needs input.
    pub const fn input_kind(&self) -> Option<InputKind> {
        match self.screen_danger {
            Some(ScreenPrompt(kind)) if self.screen_danger_overrides() => kind,
            _ => self.view.kind,
        }
    }

    /// How the last turn ended; `None` is not known.
    pub const fn result(&self) -> Option<TurnResult> {
        self.view.result
    }

    /// Counts the turn ends that changed the status. A device stores the
    /// serial it last showed the user; see [`Self::is_unseen`].
    pub const fn result_serial(&self) -> u64 {
        self.result_serial
    }

    /// Whether the result is Completed or Failed and newer than the serial
    /// this device last showed (spec 2.2-R4). Seen marks stay per device.
    pub fn is_unseen(&self, seen_serial: u64) -> bool {
        matches!(
            self.view.result,
            Some(TurnResult::Completed | TurnResult::Failed)
        ) && self.result_serial > seen_serial
    }

    /// The source of the latest report that changed or confirmed the status;
    /// `None` before any. [`Source::Weak`] here means the Needs input is only
    /// suggested by a bell or a notification, and the view says so.
    pub const fn source(&self) -> Option<Source> {
        self.source
    }

    /// When the status last changed.
    pub const fn changed_at(&self) -> HostTime {
        self.changed_at
    }

    /// Distinguishes prompts across gaps and transitions with the same host timestamp.
    pub const fn prompt_revision(&self) -> u64 {
        self.prompt_revision
    }

    /// When a report last changed or repeated the current status.
    pub const fn confirmed_at(&self) -> HostTime {
        self.confirmed_at
    }

    /// Whether evidence may have been missed: a lost connection or a journal
    /// gap. Cleared as module rule 7 says.
    pub const fn is_stale(&self) -> bool {
        self.stale.is_some()
    }

    /// The source a journal gap was found in, for Explain status; `None` when
    /// the state is fresh or a lost connection marked it.
    pub const fn stale_source(&self) -> Option<Source> {
        match self.stale {
            Some(Stale::Gap(source)) => Some(source),
            Some(Stale::Connection) | None => None,
        }
    }

    /// The latest report a higher live source outranked while it disagreed
    /// with the status, for Explain status (plan D48). Cleared when the
    /// holding source reports again.
    pub const fn outranked(&self) -> Option<Evidence> {
        self.outranked
    }

    /// Whether the process exit ended this launch.
    pub const fn has_exited(&self) -> bool {
        self.ended.is_some()
    }

    /// Marks the state stale and changes nothing else: a lost connection is
    /// neither Cancelled nor Interrupted (spec 2.2-R3). O(1).
    #[must_use]
    pub const fn mark_stale(mut self) -> Self {
        if self.stale.is_none() {
            self.prompt_revision = self.prompt_revision.wrapping_add(1);
        }
        self.stale = Some(Stale::Connection);
        self
    }

    /// Marks the state stale for a gap in the numbers of `source`, for
    /// example a skipped hook journal line, and changes nothing else. The
    /// next report from `source` ends the mark. O(1).
    #[must_use]
    pub const fn mark_gap(mut self, source: Source) -> Self {
        if self.stale.is_none() {
            self.prompt_revision = self.prompt_revision.wrapping_add(1);
        }
        self.stale = Some(Stale::Gap(source));
        self
    }

    /// A verified break in the hook journal was passed (a restart of the stream:
    /// the reader lost lines to a rotation, so the numbers of what was lost cannot
    /// be told): the next hook report is the new baseline of the numbers, at
    /// whatever number it carries, and the bound of [`MAX_SEQ_JUMP`] applies again
    /// from it. Only one report is taken so, and a second jump needs a new break.
    ///
    /// What this gives a forger: the launch key is in the environment of every
    /// program the agent starts, and a line written right after a real break can
    /// be the baseline, so a number near `u64::MAX` freezes the hook source of the
    /// launch again until the next break. The same user can write the journal in
    /// any case, so the hook status is advisory (ADR 0038); the bound and the
    /// single baseline keep it from being cheaper than that: a forger has to
    /// win a race with the next real line at every break, and one without a break
    /// gets nothing. O(1).
    #[must_use]
    pub const fn resync_hook(mut self) -> Self {
        self.hook_resync = true;
        self
    }

    /// Whether `other` shows differently from `self` in the Agents list: the
    /// activity, the kind of input, the result and its serial, the source that
    /// holds the status, when it changed, staleness and what outranks it. The
    /// numbers of the last accepted reports and `confirmed_at` are left out: a
    /// report that moves only those shows nothing new. O(1).
    #[must_use]
    pub fn shows_differently(&self, other: &Self) -> bool {
        self.activity() != other.activity()
            || self.input_kind() != other.input_kind()
            || self.result() != other.result()
            || self.result_serial() != other.result_serial()
            || self.source() != other.source()
            || self.changed_at() != other.changed_at()
            || self.is_stale() != other.is_stale()
            || self.stale_source() != other.stale_source()
            || self.outranked() != other.outranked()
    }

    /// The highest live source.
    fn holder(&self) -> Option<Source> {
        Source::ALL
            .into_iter()
            .rev()
            .find(|source| self.live & source.bit() != 0)
    }

    /// Applies `evidence`. See the module documentation for the rules. O(1).
    #[must_use]
    pub fn apply(mut self, evidence: Evidence) -> Self {
        let source = evidence.source();
        let stamp = evidence.stamp();
        // After a verified break in the journal the next hook report is the new
        // baseline, whatever its number, once (see `resync_hook`).
        let baseline = source == Source::Hook && std::mem::take(&mut self.hook_resync);
        let last = &mut self.last_seq[source.index()];
        if !baseline {
            if last.is_some_and(|last| stamp.seq <= last) {
                return self;
            }
            // The hook journal is written by programs that hold the launch key:
            // a number past the helper's own counting is dropped and never
            // stored, or it would freeze the source for good (see
            // [`MAX_SEQ_JUMP`]). The other sources number their reports
            // themselves.
            if source == Source::Hook && !hook_seq_in_bounds(*last, stamp.seq) {
                return self;
            }
        }
        *last = Some(stamp.seq);
        // The mark ends after the report is taken, so a turn end in it still
        // sees the state stale.
        let gap_ends = self.stale == Some(Stale::Gap(source));
        let before = (self.activity(), self.input_kind(), self.source());
        self.take(evidence);
        if before != (self.activity(), self.input_kind(), self.source()) {
            self.prompt_revision = self.prompt_revision.wrapping_add(1);
        }
        if gap_ends {
            self.stale = None;
        }
        self
    }

    /// Takes a report whose number was accepted.
    fn take(&mut self, evidence: Evidence) {
        let source = evidence.source();
        let stamp = evidence.stamp();
        if let Evidence::Process(_, report) = evidence {
            self.process(report, stamp.at);
            return;
        }
        let Some(step) = evidence.step() else {
            return;
        };
        if let Some(ended) = self.ended {
            self.late(ended, source, step, stamp.at);
            return;
        }

        if source == Source::Screen {
            self.screen_danger = match step {
                Step::NeedsInput(kind) => Some(ScreenPrompt(kind)),
                _ => None,
            };
        }
        let holder = self.holder();
        let holds = match step {
            // A withdrawn record says nothing about a status the source did
            // not hold.
            Step::Release => holder == Some(source),
            _ => holder.is_none_or(|holder| source >= holder),
        };
        let releases = matches!(step, Step::Release | Step::SessionEnd);
        if releases {
            // The source gives up its precedence whether or not it holds the
            // status; while a higher source holds, nothing else changes.
            self.live &= !source.bit();
        } else if source >= Source::Screen {
            // Any accepted report makes the source live, also an outranked
            // one, so a bell cannot beat a screen rule that reports.
            self.live |= source.bit();
        }
        if !holds {
            self.outranked_report(evidence, step, releases);
            return;
        }
        self.outranked = None;
        let (view, ended_turn) = self.view.after(step);
        self.commit(view, source, stamp.at, ended_turn);
        if source >= Source::Screen {
            self.stale = None;
        }
    }

    /// A report from below the holder. It changes the status only to give a
    /// Needs input kind the holder did not give (spec 2.3: "without a kind
    /// from any source, Needs input shows no kind"). Otherwise it is kept for
    /// Explain status while it disagrees, and a later report from the same
    /// source that agrees or withdraws ends the disagreement.
    fn outranked_report(&mut self, evidence: Evidence, step: Step, releases: bool) {
        let source = evidence.source();
        let same_source = self.outranked.is_some_and(|kept| kept.source() == source);
        if releases {
            if same_source {
                self.outranked = None;
            }
            return;
        }
        let after = self.view.after(step).0;
        if after == self.view {
            if same_source {
                self.outranked = None;
            }
            return;
        }
        if let Step::NeedsInput(Some(kind)) = step
            && self.view.activity == Activity::NeedsInput
            && self.view.kind.is_none()
        {
            if same_source {
                self.outranked = None;
            }
            let view = View {
                kind: Some(kind),
                ..self.view
            };
            self.commit(view, source, evidence.stamp().at, false);
            return;
        }
        self.outranked = Some(evidence);
    }

    fn process(&mut self, report: ProcessReport, at: HostTime) {
        match report {
            ProcessReport::Running => {
                if self.ended.is_none()
                    && self.live == 0
                    && self.view.activity == Activity::Starting
                {
                    let view = View {
                        activity: Activity::Unknown,
                        ..self.view
                    };
                    self.commit(view, Source::Process, at, false);
                }
            }
            ProcessReport::Exited(cause) => {
                if self.ended.is_some() {
                    // A repeated exit report confirms the status.
                    self.commit(self.view, Source::Process, at, false);
                    return;
                }
                let ended = Ended {
                    run: self.view,
                    cause,
                    holder: self.holder(),
                };
                self.ended = Some(ended);
                self.live = 0;
                self.outranked = None;
                self.screen_danger = None;
                let view = View {
                    activity: Activity::Unknown,
                    kind: None,
                    result: ended.result(),
                    suggested: false,
                };
                self.commit(view, Source::Process, at, self.view.in_turn());
            }
        }
    }

    /// A report after the exit. Only a hook or OSC 7501 report at or above
    /// the source that held the status counts, and it changes the result of
    /// the last turn only: the activity stays Unknown.
    fn late(&mut self, mut ended: Ended, source: Source, step: Step, at: HostTime) {
        if source < Source::Osc7501 || ended.holder.is_some_and(|holder| source < holder) {
            return;
        }
        // As before the exit, a withdrawn record settles nothing unless its
        // source held the status.
        if matches!(step, Step::Release) && ended.holder != Some(source) {
            return;
        }
        let (run, ended_turn) = ended.run.after(step);
        ended.run = run;
        self.ended = Some(ended);
        let view = View {
            result: ended.result(),
            ..self.view
        };
        // As before the exit, a turn end while stale counts as a new result
        // even when it repeats the shown one: the start of its turn may be
        // in the gap.
        if view != self.view || (ended_turn && self.stale.is_some()) {
            self.commit(view, source, at, true);
            self.stale = None;
        }
    }

    /// Records an accepted report. A change moves `changed_at`; every accepted
    /// report moves `confirmed_at`. Times never go back, which keeps
    /// `changed_at <= confirmed_at`.
    ///
    /// A turn end that repeats the shown result is a confirmation and keeps
    /// the serial, unless the state is stale: then the reports of a new turn
    /// may be lost, and the end counts as a new result.
    fn commit(&mut self, view: View, source: Source, at: HostTime, ended_turn: bool) {
        let changed = view != self.view;
        if ended_turn && (changed || self.stale.is_some()) {
            self.result_serial += 1;
        }
        if changed {
            self.view = view;
            self.changed_at = self.changed_at.max(at);
        }
        self.confirmed_at = self.confirmed_at.max(at);
        self.source = Some(source);
    }
}

/// Why the state may lack evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Stale {
    /// The connection to the host was lost.
    Connection,
    /// A number was skipped in this source, for example the hook journal.
    Gap(Source),
}

/// `state.apply(evidence)`.
#[must_use]
pub fn apply(state: AgentState, evidence: Evidence) -> AgentState {
    state.apply(evidence)
}

#[cfg(test)]
mod tests;

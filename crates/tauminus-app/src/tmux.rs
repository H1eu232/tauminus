// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Persistent tmux sessions by verified key (ADR 0044, which replaces the
//! join-on-connect part of ADR 0024).
//!
//! A session is attached, created, renamed and ended by its
//! [`SessionKey`](tauminus_domain::SessionKey). Every action first asks the
//! host's server who it is and judges the answer against the key and the
//! witness, and the command that acts carries the same identity into the
//! server's own queue. Nothing here runs `new-session -A`: only an explicit
//! create makes a session.
//!
//! A session whose windows each hold one pane attaches through control mode
//! (path A): one channel with no PTY carries the control client. Each shown
//! pane is a session of its own in the [`SessionManager`], so output
//! batching, flow control, recording, triggers, and the prod guard work on
//! it unchanged. Any other session attaches with tmux's own client in a PTY
//! (path B) and keeps tmux's layout.
//!
//! One task reads the channel and hands each pane's output to that pane's
//! queue without waiting: a pane the view falls behind on never holds up
//! the others or the replies. A queue past [`HIGH`] pauses the pane in tmux
//! (`refresh-client -A %N:pause`: tmux drops its output for this client,
//! and its program goes on); once its view has taken the queue below
//! [`LOW`], it continues and its screen is read again. A pane no tab shows
//! is paused too, so it costs the link nothing. `%N:off`, which stops
//! tmux reading the pane, is never sent: it crashed tmux 3.4 under a flood.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, PoisonError, Weak};
use std::time::Duration;

use tauminus_domain::{
    Acted, AttachPath, ControlEvent, ControlParser, Encoding, GuardRefusal, HostRef,
    MAX_NAME_CHARS, MAX_WINDOWS, PaneCursor, PaneId, SavedHost, SessionId, SessionKey, SessionKind,
    SessionMeta, SessionName, TerminalSize, TmuxCommand, TmuxVersion, WindowId, WindowInfo,
    choose_path, layout_panes, pane_launch, pane_tag_length, shown_text,
};
use thiserror::Error;
use tokio::sync::{Notify, mpsc, oneshot};
use zeroize::{Zeroize as _, Zeroizing};

use crate::connections::{DialPermit, Login};
use crate::host_access::{
    Attach, Guarded, SshHosts, attach_acknowledgement, attach_refusal, attach_start,
    verified_tmux_attach,
};
use crate::host_links::TmuxSessionIdentity;
#[cfg(test)]
use crate::ports::BoxFuture;
use crate::ports::{
    ConnectError, OutputSink, Prompter, SinkClosed, TerminalEvent, TerminalInput, TerminalStream,
    Terminator,
};
use crate::session::{SessionError, SessionManager};
use pane_life::{Effect, Event, Life, Pane as LifeState, step};

/// A pane's queue stops taking output past this, and its screen is read
/// again below [`LOW`].
pub(crate) const HIGH: usize = 1 << 20;
pub(crate) const LOW: usize = 256 << 10;
/// How long a reply to the app's own commands may take: the deadline of every
/// command the app sends to tmux. A wait on a host query that is shorter than
/// this makes a slow but valid reply a failure.
pub const COMMAND_DEADLINE: Duration = Duration::from_secs(15);
const ANSWER: Duration = COMMAND_DEADLINE;
/// Replies awaited past this means tmux stopped answering: the client ends.
const MAX_PENDING: usize = 1 << 16;
/// How long the client stays with no pane shown while windows remain in
/// tmux. A tab that closes detaches at once; this bounds the rest.
const UNSEEN_GRACE: Duration = if cfg!(test) {
    Duration::from_millis(400)
} else {
    Duration::from_secs(10)
};

/// How long an attach of a pane waits for the session that still shows it to
/// close. A tab that switches window away and back swaps its panes one at a
/// time, the old one closing once the new one is up, so the pane is free a
/// moment after.
const PANE_RELEASE_WAIT: Duration = if cfg!(test) {
    Duration::from_millis(600)
} else {
    Duration::from_secs(5)
};

/// History lines drawn into a pane when it is first shown.
const HISTORY: u32 = 2000;

/// One control client, as the view names it.
pub type ControlId = u64;

/// Why a session on the host differs from the one the key names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// Another server answers: restarted, or its pid or start time differ.
    InstanceChanged,
    /// The same server holds another session under this id.
    WitnessChanged,
    /// The same server, and the session ended.
    Gone,
    /// No server runs on the default socket.
    NotRunning,
    /// The guard of a rename or an end failed in the server: nothing ran.
    Mismatch,
}

#[derive(Debug, Error)]
pub enum TmuxError {
    #[error(transparent)]
    Connect(#[from] ConnectError),
    #[error(transparent)]
    Session(#[from] SessionError),
    #[error("this session is not on this host")]
    WrongHost,
    #[error("this session is already open")]
    AlreadyOpen,
    #[error("the session on the host is not the one this tab holds")]
    Changed(Change),
    /// The check could not run or its answer cannot be trusted. The tab keeps
    /// its state and offers Retry.
    #[error("{0}")]
    CheckFailed(String),
    #[error("tmux is not installed, or not on the login shell's PATH")]
    NotInstalled,
    #[error("tmux {0} is too old to start sessions: 3.2 or later is needed")]
    TooOld(String),
    #[error("a tmux session named {0} exists")]
    NameTaken(String),
    #[error("the request was sent and its result is not known")]
    Unconfirmed,
    #[error("tmux {0} is too old to show its windows as tabs: 3.2 or later is needed")]
    Version(String),
    #[error("a window of this tmux session is split into panes, which tabs do not show")]
    Split,
    #[error("tmux said no: {0}")]
    Refused(String),
    #[error("the tmux session ended")]
    Ended,
    #[error("the tmux client ended while the session was set up")]
    NotStarted,
    #[error("no such tmux pane")]
    NoSuchPane,
    /// The window a list offered is closed on the host now.
    #[error("that tmux window no longer exists")]
    WindowGone,
    /// The window holds another pane now: another client moved it.
    #[error("that tmux window has another pane now")]
    WindowChanged,
    #[error("{0}")]
    AttachUnavailable(String),
    /// A create made the session, and a later step failed: the probe, the
    /// attach or the link. The session keeps running, so the failure carries
    /// its identity and a retry attaches it.
    #[error("{cause}")]
    Created {
        key: SessionKey,
        witness: u64,
        cause: Box<TmuxError>,
    },
}

/// A window shown as a tab, and the pane it shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabWindow {
    pub window: WindowId,
    pub pane: PaneId,
    pub name: String,
}

/// What changes in the tmux session while it is shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TopologyEvent {
    /// A window to show, or one whose shown pane changed.
    Window(TabWindow),
    Renamed {
        window: WindowId,
        name: String,
    },
    Closed {
        window: WindowId,
    },
    /// How many windows the session has now. The client tracks fewer when
    /// there are more than [`MAX_WINDOWS`]: the bar offers the rest through
    /// [`TmuxSessions::windows_page`].
    Total {
        total: usize,
    },
    /// Another client split `window`: it holds more panes now, and the pane
    /// the view shows (`shown`) is still one of them and stays attached.
    WindowSplit {
        window: WindowId,
        panes: Vec<PaneId>,
        shown: PaneId,
    },
    /// A window the view was told is split holds one pane again: its notice
    /// goes, and a later split is told anew.
    WindowUnsplit {
        window: WindowId,
    },
    /// The client ended: detached, the session gone, or the link lost.
    Ended {
        reason: Option<String>,
        lost: bool,
    },
}

/// Where a control client's topology changes go, usually an IPC channel.
pub trait TopologySink: Send + Sync + 'static {
    fn send(&self, event: TopologyEvent) -> Result<(), SinkClosed>;
}

/// The launch a pane's tag names, as [`TmuxSessions::pane_launch`] reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneLaunch {
    /// The session the control client is attached to.
    pub server: SessionKey,
    /// The launch key in the tag.
    pub agent: tauminus_domain::agent_launch::LaunchToken,
    /// The pane and the pid of its process now, which the tag names.
    pub pane: tauminus_domain::LaunchPane,
}

/// A control client just started: its id and the windows it shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Opened {
    pub control: ControlId,
    /// The first [`MAX_WINDOWS`] windows of the session.
    pub windows: Vec<TabWindow>,
    /// How many windows the session has.
    pub total: usize,
}

/// One page of the windows of a session, as the overflow list asks for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowPage {
    /// Every window the session has.
    pub total: usize,
    /// How many of them match the query.
    pub matched: usize,
    /// The page: single-pane windows, each ready to be shown.
    pub items: Vec<TabWindow>,
}

/// The most windows a page returns.
pub const MAX_PAGE: usize = 100;
/// The most windows beyond the first [`MAX_WINDOWS`] a client tracks at once,
/// those a page offered. The oldest that is not shown goes first.
const EXTRA_TRACKED: usize = 128;
/// The panes whose launch tag a client remembers from the listings: the
/// windows it tracks and a margin for the pages. Past it the entries go and
/// the next listing writes them again; an attach with no entry asks.
const MAX_TAGS: usize = 2 * (MAX_WINDOWS + EXTRA_TRACKED);

/// The points of an attach where a test lets another task act.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HandoffStep {
    /// Before the pane is looked up.
    BeforeLookup,
    /// The pane is looked up and pinned.
    Pinned,
    /// The pane is claimed for the attach, before its session exists.
    Capturing,
    /// The session exists and its sink is installed, before its output was asked for.
    Attached,
    /// The window of a dropped pane is about to be listed.
    BeforeList,
    /// The window is listed, before it is tracked and pinned.
    AfterList,
    /// The pin found no pane, and the window is about to be looked up again.
    AfterTrack,
}

/// Whether the host lists `pane` for the window it was asked about: the
/// binding an attach is checked against when it has to look the window up.
fn holds_pane(found: &WindowInfo, pane: PaneId) -> Result<(), TmuxError> {
    if found.pane == pane {
        Ok(())
    } else {
        Err(TmuxError::WindowChanged)
    }
}

/// How many times a dropped pane's window is looked up and tracked again.
const TRACK_TRIES: usize = 8;
const NO_ROOM: &str = "tmux has too many windows open to show another.";
const KEPT_CHANGING: &str = "The tmux window kept changing while it was opened.";

/// What a test runs at each point of an attach.
#[cfg(test)]
type HandoffHook = Arc<dyn Fn(HandoffStep) -> BoxFuture<'static, ()> + Send + Sync>;

/// Opens tmux sessions as tabs.
pub struct TmuxSessions {
    sessions: Arc<SessionManager>,
    controls: StdMutex<HashMap<ControlId, Arc<Control>>>,
    next: AtomicU64,
    /// The keys open now, each held by one client: [`attach::Slot`].
    open: StdMutex<HashMap<SessionKey, attach::Slot>>,
    claims: AtomicU64,
    /// The screen check of each PTY client that has one, by its session.
    checks: StdMutex<HashMap<SessionId, Arc<screen_check::ScreenCheck>>>,
    /// One turn at a time for the screen checks of each tmux session: a
    /// check sets the session's title options and puts them back.
    title_turns: StdMutex<HashMap<SessionKey, Arc<tokio::sync::Mutex<()>>>>,
    /// What a screen read of each Herdr client needs, by its session.
    herdr_reads: StdMutex<HashMap<SessionId, Arc<herdr::HerdrRead>>>,
    #[cfg(test)]
    handoff_hook: StdMutex<Option<HandoffHook>>,
}

impl std::fmt::Debug for TmuxSessions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TmuxSessions").finish_non_exhaustive()
    }
}

fn lock<T>(mutex: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A reply to a command the app sent.
#[derive(Debug)]
struct Reply {
    ok: bool,
    lines: Vec<String>,
}

/// What a reply in the queue is for. tmux answers in the order it was asked,
/// so the position of a reply names its command, and the entry carries what the
/// command was decided for. Every reply that reaches a pane is bound to the
/// generation of the attach that asked, and applied only while that is still
/// the pane's:
///
/// | Reply                                | Entry                | Applied when               |
/// |--------------------------------------|----------------------|----------------------------|
/// | capture, cursor                      | `Cursor(pane, gen)`  | `gen` is the pane's        |
/// | capture, screen                      | `Screen(pane, gen)`  | `gen` is the pane's, and it waits for it |
/// | pause, continue                      | `Ack(pane, gen)`     | nothing is applied; a stale one is logged |
/// | list of windows                      | `Windows`            | windows, not a pane's reply: `follow_window` |
/// | a guarded command, its own reply     | `Guard`              | a failure drops the replies behind it, and refuses the binding |
/// | keys, guarded                        | `Keys(pane, gen, window)` | a refusal ends the pane, and the window is listed again |
/// | resize, new window, detach           | `Ignore`, `Reply`    | nothing is applied to a pane |
///
/// The id is an attach id from the client's one counter, which no pane resets:
/// an entry made again after an eviction starts from a new id, so a reply of
/// the entry it replaced never matches. What outlives a pane entry, and how
/// each is keyed: queue entries and commands (pane id and attach id), the
/// `dropped` log (text only), a `forward` task (the entry it was made for, and
/// the id that entry had), a pin (the entry it holds, which cannot be evicted),
/// a sink (its session, which holds the pane shown, so never evicted).
///
/// Output is not a reply: it arrives in tmux's stream, after the replies to what
/// was asked before it, and a pane keeps it only in the phase that waits for it.
/// A stale reply is dropped and noted in `Control::dropped`.
enum Pending {
    /// This reply exists only if the transport sent the guarded line.
    Conditional(Arc<crate::ports::WriteDecision>, Box<Pending>),
    Ignore,
    Reply(oneshot::Sender<Reply>),
    /// The windows, again: after one was added (`targeted` false), or after a
    /// shown pane went from its layout or was refused (`targeted`). Either way
    /// every window whose pane changed is followed.
    Windows {
        targeted: bool,
    },
    /// The reply of `if-shell`, which runs a guarded command: `branches` more
    /// replies follow it when the check ran, one for each command of the branch
    /// taken. An error here means the branch never ran: those replies do not
    /// come, and the binding is refused.
    Guard {
        pane: PaneId,
        generation: u64,
        window: WindowId,
        branches: usize,
    },
    /// A reply to guarded keys: empty when they were sent, the refusal when
    /// the pane was not in the window.
    Keys(PaneId, u64, WindowId),
    /// The panes of a window listed to tell a split from a replaced pane. The
    /// listing of windows that raised the question comes with it; a layout
    /// change raises it with none.
    Panes {
        window: WindowId,
        listed: Option<WindowInfo>,
    },
    /// The cursor of a capture: the pane and the generation of the attach
    /// that asked. The reply is applied only while that is still the pane's.
    Cursor(PaneId, u64),
    /// The screen of a capture, bound the same way.
    Screen(PaneId, u64),
    /// tmux's acknowledgement of a pause or continue for a pane: nothing is
    /// applied from it, and it is counted as stale when the generation moved.
    Ack(PaneId, u64),
}

enum Outgoing {
    Keys(TmuxCommand, crate::ports::InputDelivery),
    Command(TmuxCommand, Option<oneshot::Sender<Reply>>),
    /// A command on a pane, carrying the generation of the pane it was decided
    /// for. The reader writes it only while that is still the pane's: one
    /// that is stale (the pane was claimed, detached or replaced since) is
    /// dropped, so it can neither pause a pane an attach has asked for output
    /// from nor continue one that was paused after.
    Pane {
        pane: PaneId,
        generation: u64,
        what: PaneCommand,
    },
}

/// What a command on a pane asks.
enum PaneCommand {
    Pause,
    Continue,
    /// The pane's screen with `history` lines above it, for the window the
    /// attach decided on: tmux reads it only while the pane is in that window.
    Capture {
        history: u32,
        window: WindowId,
    },
}

/// Every access to the tracking maps (`windows`, `panes`, `extras`) and what it
/// holds while it acts. A map is read to find something and then acted on in
/// the same step, or the thing acted on is held (an `Arc`, a pin) so that its
/// removal from the map changes nothing it does.
///
/// | Access                                  | Locks held                                         |
/// |-----------------------------------------|----------------------------------------------------|
/// | `Control::pin`                          | `panes`: get and pin are one step                  |
/// | `Control::track`, tracked window        | `extras`, then `windows` (check), `panes` (pin)    |
/// | `Control::track`, eviction              | `extras`; `panes` for the check and the drop       |
/// | `Control::track`, adding                | `extras`; `panes` (entry, pin), then `windows`     |
/// | `attach_pane`                           | `pin`, else `track_pane`: both atomic; then the `Arc` |
/// | `track_pane`                            | none across the list; `track` is atomic; retried   |
/// | `resolve_window`, `windows_page`        | `track` (one step per window)                      |
/// | `start`                                 | before the client is published: no other task      |
/// | reader: output, cursor, screen          | `panes` to clone the `Arc`; a shown or pinned pane |
/// |                                         | is never dropped, a hidden one's output is not kept|
/// | reader: relisted windows                | `windows` check, then `add` (pane first)           |
/// | reader: window closed                   | `windows`, then `panes`: the window is gone        |
/// | `shows_any`, `nothing_shown`            | read only                                          |
///
/// Eviction takes `extras`, so no tracked-window check and pin can fall
/// between an eviction's check and its drop. Lock order: `extras`, `windows`,
/// `panes`, a pane's state. A pane's pin and phase decide whether it may go.
struct Control {
    outgoing: mpsc::Sender<Outgoing>,
    panes: StdMutex<HashMap<PaneId, Arc<Pane>>>,
    /// The pane each window shows.
    windows: StdMutex<HashMap<WindowId, PaneId>>,
    host: Option<SavedHost>,
    /// Whether each pane the listings named carries a launch tag, as the last
    /// listing of its window said: [`Control::note_tags`] writes it, so the tag
    /// is known before the pane is attached. Bounded by [`MAX_TAGS`].
    tags: StdMutex<HashMap<PaneId, bool>>,
    /// The session this client is attached to, once the attach is verified: the
    /// server it runs on is what a pane's launch tag is resolved against.
    server: StdMutex<Option<SessionKey>>,
    /// The session is an agent's: every pane this client shows is registered
    /// as an agent's, so no password is filled into it (spec 27-R8). Read when
    /// the client attached. A pane of a session that is not marked is still an
    /// agent's when its own `@tauminus_launch` tag is there, which `attach_window`
    /// reads at each pane's registration.
    agent: bool,
    terminator: Box<dyn Terminator>,
    /// A pane was shown: once none is, the client detaches.
    shown: AtomicBool,
    /// The windows were listed at start: listings before that are its own.
    started: AtomicBool,
    /// A detach is waiting out its grace.
    grace: AtomicBool,
    /// The person detached it. The client ends when tmux says so, a round
    /// trip later, and until then its key is free for the next attach.
    closing: AtomicBool,
    /// The attach ids of every pane of this client: one counter, never reset.
    attach_seq: Arc<AtomicU64>,
    /// Every window the session has, as last listed or announced.
    total: AtomicUsize,
    /// Windows beyond the first [`MAX_WINDOWS`] that a page made trackable,
    /// oldest first, at most [`EXTRA_TRACKED`].
    extras: StdMutex<VecDeque<WindowId>>,
    /// Windows the view was told are split, so it is told once until the
    /// window holds one pane again.
    split: StdMutex<HashSet<WindowId>>,
    /// How many panes the last layout notice of each window named: a listing
    /// of panes that raced it and says more is out of date.
    layouts: StdMutex<HashMap<WindowId, usize>>,
    /// The client was retired or ended, its panes ended with it: nothing is
    /// tracked after, whatever an attach that was waiting on tmux does next.
    /// Set and read under the `extras` lock.
    retired: AtomicBool,
    /// A test acts between the check and the pin of [`Control::track`].
    #[cfg(test)]
    track_hook: StdMutex<Option<TrackHook>>,
    /// The last commands and replies dropped for being stale.
    dropped: StdMutex<VecDeque<String>>,
    /// A test acts in [`Control::follow_window`], after it read the pane the
    /// window had and before it acts on it.
    #[cfg(test)]
    follow_hook: StdMutex<Option<FollowHook>>,
}

#[cfg(test)]
impl Control {
    /// A client with no reader: its commands queue in the returned receiver.
    fn for_test() -> (Arc<Self>, mpsc::Receiver<Outgoing>) {
        struct Nothing;
        impl Terminator for Nothing {
            fn terminate(&self) {}
        }
        let (outgoing, requests) = mpsc::channel(4096);
        let control = Arc::new(Self {
            outgoing,
            panes: StdMutex::default(),
            windows: StdMutex::default(),
            host: None,
            tags: StdMutex::default(),
            server: StdMutex::default(),
            agent: false,
            terminator: Box::new(Nothing),
            shown: AtomicBool::new(false),
            started: AtomicBool::new(true),
            grace: AtomicBool::new(false),
            closing: AtomicBool::new(false),
            attach_seq: Arc::default(),
            total: AtomicUsize::new(0),
            extras: StdMutex::default(),
            split: StdMutex::default(),
            layouts: StdMutex::default(),
            retired: AtomicBool::new(false),
            dropped: StdMutex::default(),
            track_hook: StdMutex::default(),
            follow_hook: StdMutex::default(),
        });
        (control, requests)
    }
}

struct StartingControl<'a>(Option<&'a dyn Terminator>);

impl Drop for StartingControl<'_> {
    fn drop(&mut self) {
        if let Some(terminator) = self.0 {
            terminator.terminate();
        }
    }
}

#[derive(Default)]
struct Pane {
    state: StdMutex<PaneState>,
    ready: Notify,
    /// A session stopped showing the pane.
    released: Notify,
    /// The first guarded capture of a showing was answered, or the showing
    /// was refused: input waits for one or the other.
    confirmed: Notify,
}

/// What a test runs when the reader follows a window, after it read its pane.
#[cfg(test)]
type FollowHook = Arc<dyn Fn(&Control, WindowId) + Send + Sync>;

/// What a test runs between the check and the pin of a tracked window.
#[cfg(test)]
type TrackHook = Arc<dyn Fn(&Control) + Send + Sync>;

/// Why a window could not be tracked.
enum Untracked {
    NoRoom,
    /// The client was retired or ended: nothing is tracked for it any more.
    Retired,
}

/// A hold on a tracked pane, taken in the same step as the lookup and kept
/// until the attach is registered with the reader or fails: while it lasts the
/// pane stays in the tracking map, whatever pages are read meanwhile.
struct PanePin(Arc<Pane>, PaneId, mpsc::Sender<Outgoing>);

impl Drop for PanePin {
    fn drop(&mut self) {
        let mut state = lock(&self.0.state);
        state.pins = state.pins.saturating_sub(1);
        // Released before the attach showed the pane (the session table was
        // full, the attach failed or was cancelled): the pane is hidden again,
        // and a hidden pane is paused, so a pause for the generation it ends in
        // is queued in the same step. One that began and never installed its
        // sink is undone first.
        if state.pins == 0 && matches!(state.life.life, Life::Pinned | Life::Attaching) {
            let began = state.life.life == Life::Attaching;
            let effects = transition(&mut state, Event::AttachFailed);
            if began {
                state.phase = Phase::Hidden;
                state.queue.clear();
                state.bytes = 0;
                state.behind = false;
                state.epoch += 1;
            }
            let generation = state.life.generation;
            drop(state);
            if began {
                self.0.ready.notify_one();
                self.0.released.notify_waiters();
            }
            if effects.contains(&Effect::Pause) {
                let _ = self.2.try_send(Outgoing::Pane {
                    pane: self.1,
                    generation,
                    what: PaneCommand::Pause,
                });
            }
        }
    }
}

/// Moves a pane's life by `event`, with the pane's state locked. A pane an
/// attach holds is `Pinned` rather than `Hidden`, whatever moved it back.
fn transition(state: &mut PaneState, event: Event) -> Vec<Effect> {
    let fresh = state.seq.fetch_add(1, Ordering::SeqCst) + 1;
    let (mut next, effects) = step(state.life, event, fresh);
    if next.life == Life::Hidden && state.pins > 0 {
        next.life = Life::Pinned;
    }
    state.life = next;
    effects
}

#[derive(Default)]
struct PaneState {
    queue: VecDeque<Vec<u8>>,
    bytes: usize,
    /// Behind: its output is not kept until the view catches up, and then
    /// its screen is read again.
    behind: bool,
    phase: Phase,
    /// How it ended, for its session.
    ended: Option<TerminalEvent>,
    /// Its cursor, read just before its screen.
    cursor: Option<PaneCursor>,
    /// The showing's first guarded capture was answered: tmux holds the pane
    /// in the window the showing is for. No input is sent before.
    confirmed: bool,
    /// Attaches that hold this pane: eviction never drops a pane with any, so
    /// the pane an attach looked up is the one its reader finds.
    pins: usize,
    /// Where the pane is in being shown, and the generation the commands that
    /// act on it carry: see `pane_life`.
    life: LifeState,
    /// The client's counter of attach ids, shared by every pane of it: an id
    /// a move takes is never one issued before, to this pane or to an earlier
    /// entry for the same pane id.
    seq: Arc<AtomicU64>,
    /// Which showing this is: it changes each time a session starts or stops
    /// showing the pane, and a task that forwards for one showing ends when
    /// it no longer holds.
    epoch: u64,
}

#[derive(Default, PartialEq, Eq)]
enum Phase {
    /// No session shows it: its output is not kept.
    #[default]
    Hidden,
    /// Its screen is being read: output before the reply is in it.
    Capturing,
    Live,
}

impl Pane {
    /// A pane entry for a client whose attach ids come from `seq`. Its first
    /// id is one nobody held before, so an entry made again after an eviction
    /// does not start where the one it replaces did.
    fn new(seq: &Arc<AtomicU64>) -> Arc<Self> {
        let pane = Self::default();
        {
            let mut state = lock(&pane.state);
            state.seq = Arc::clone(seq);
            state.life.generation = seq.fetch_add(1, Ordering::SeqCst) + 1;
        }
        Arc::new(pane)
    }

    /// The attach id the pane's commands and replies carry now.
    fn generation(&self) -> u64 {
        lock(&self.state).life.generation
    }

    fn end(&self, event: TerminalEvent) {
        let mut state = lock(&self.state);
        if state.ended.is_none() {
            state.ended = Some(event);
        }
        drop(state);
        self.ready.notify_one();
        // Whoever waits for the first guarded capture is released: an ended
        // pane gets none, for whatever reason it ended.
        self.confirmed.notify_waiters();
    }
}

impl TmuxSessions {
    pub fn new(sessions: Arc<SessionManager>) -> Self {
        Self {
            sessions,
            controls: StdMutex::default(),
            next: AtomicU64::new(1),
            open: StdMutex::default(),
            claims: AtomicU64::new(1),
            checks: StdMutex::default(),
            title_turns: StdMutex::default(),
            herdr_reads: StdMutex::default(),
            #[cfg(test)]
            handoff_hook: StdMutex::default(),
        }
    }

    async fn open_client(
        &self,
        login: &Login,
        size: TerminalSize,
        topology: impl TopologySink,
        stream: TerminalStream,
        verify_attach: bool,
        agent: bool,
    ) -> Result<Opened, TmuxError> {
        let (outgoing, requests) = mpsc::channel(256);
        let control = Arc::new(Control {
            outgoing,
            panes: StdMutex::default(),
            windows: StdMutex::default(),
            host: Some(login.saved()),
            tags: StdMutex::default(),
            server: StdMutex::default(),
            agent,
            terminator: stream.terminator,
            shown: AtomicBool::new(false),
            started: AtomicBool::new(false),
            grace: AtomicBool::new(false),
            closing: AtomicBool::new(false),
            attach_seq: Arc::default(),
            total: AtomicUsize::new(0),
            extras: StdMutex::default(),
            split: StdMutex::default(),
            layouts: StdMutex::default(),
            retired: AtomicBool::new(false),
            dropped: StdMutex::default(),
            #[cfg(test)]
            track_hook: StdMutex::default(),
            #[cfg(test)]
            follow_hook: StdMutex::default(),
        });
        let mut cancellation = StartingControl(Some(control.terminator.as_ref()));
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (lines, mut to_write) = mpsc::unbounded_channel::<TerminalInput>();
        let channel = stream.input;
        tokio::spawn(async move {
            // As a secret: the transport wipes it once sent.
            while let Some(line) = to_write.recv().await {
                if channel.send(line).await.is_err() {
                    return;
                }
            }
        });
        let mut fifo = VecDeque::from([Pending::Ignore]);
        // The conditional sends one reply before attach-session (or the
        // mismatch message). Account for both before asking for windows.
        let attached = verify_attach.then(|| {
            let (tx, rx) = oneshot::channel();
            fifo.push_back(Pending::Reply(tx));
            rx
        });
        tokio::spawn(
            Reader {
                input: lines,
                broken: None,
                parser: ControlParser::default(),
                fifo,
                control: Arc::downgrade(&control),
                topology: Box::new(topology),
                list_in_flight: false,
                list_again: false,
                refused: None,
            }
            .run(stream.events, requests),
        );
        if let Some(attached) = attached {
            match tokio::time::timeout(ANSWER, attached).await {
                Ok(Ok(Reply { ok: true, lines })) if lines.is_empty() => {}
                // The guard failed in the server: another server or session
                // answers to this key now, and nothing attached.
                Ok(Ok(Reply { ok: true, lines })) if lines == ["MISMATCH"] => {
                    return Err(TmuxError::Changed(Change::Mismatch));
                }
                _ => {
                    return Err(TmuxError::AttachUnavailable(
                        "The tmux session changed or disappeared before attachment.".into(),
                    ));
                }
            }
        }
        let started = match self.start(&control, size).await {
            Err(TmuxError::Ended) => Err(TmuxError::NotStarted),
            other => other,
        };
        if started.is_err() {
            let _ = control
                .outgoing
                .send(Outgoing::Command(TmuxCommand::Detach, None))
                .await;
        }
        cancellation.0 = None;
        drop(cancellation);
        let windows = started?;
        let total = control.total.load(Ordering::Relaxed);
        lock(&self.controls).insert(id, control);
        Ok(Opened {
            control: id,
            windows,
            total,
        })
    }

    async fn start(
        &self,
        control: &Control,
        size: TerminalSize,
    ) -> Result<Vec<TabWindow>, TmuxError> {
        let version = control.ask(TmuxCommand::Version).await?;
        let text = version.first().cloned().unwrap_or_default();
        match TmuxVersion::parse(&text) {
            Some(found) if found >= TmuxVersion::MIN => {}
            _ => return Err(TmuxError::Version(shown_text(&text, 64))),
        }
        let listed: Vec<WindowInfo> = control
            .ask(TmuxCommand::ListWindows)
            .await?
            .iter()
            .filter_map(|line| WindowInfo::parse(line))
            .collect();
        control.note_tags(&listed);
        if listed.iter().any(|w| w.panes > 1) {
            return Err(TmuxError::Split);
        }
        control.send(TmuxCommand::Size {
            cols: size.cols(),
            rows: size.rows(),
        });
        control.total.store(listed.len(), Ordering::Relaxed);
        let windows: Vec<TabWindow> = listed
            .into_iter()
            .take(MAX_WINDOWS)
            .map(|w| TabWindow {
                window: w.window,
                pane: w.pane,
                name: w.name,
            })
            .collect();
        // One at a time, waiting for room: a session of 256 windows is 256
        // commands, as many as the queue holds, and a command dropped for
        // want of room is a pane left unpaused or a later request lost.
        for window in &windows {
            lock(&control.windows).insert(window.window, window.pane);
            let generation = {
                let mut panes = lock(&control.panes);
                let shared = panes
                    .entry(window.pane)
                    .or_insert_with(|| Pane::new(&control.attach_seq));
                shared.generation()
            };
            control
                .outgoing
                .send(Outgoing::Pane {
                    pane: window.pane,
                    generation,
                    what: PaneCommand::Pause,
                })
                .await
                .map_err(|_| TmuxError::Ended)?;
        }
        control.started.store(true, Ordering::Relaxed);
        // A layout notice for a window not tracked yet is dropped, so a split
        // that came while the windows were being tracked is looked for now: a
        // control client never starts on a session that is split, and the
        // attach falls back to tmux's own client, as for one split at the probe.
        let again = control.ask(TmuxCommand::ListWindows).await?;
        if again
            .iter()
            .filter_map(|line| WindowInfo::parse(line))
            .any(|w| w.panes > 1)
        {
            return Err(TmuxError::Split);
        }
        Ok(windows)
    }

    /// A live control client; one whose reader ended is forgotten.
    fn control(&self, id: ControlId) -> Result<Arc<Control>, TmuxError> {
        let mut controls = lock(&self.controls);
        // O(C): the ended go whenever any is looked up.
        controls.retain(|_, c| !c.outgoing.is_closed());
        controls.get(&id).cloned().ok_or(TmuxError::Ended)
    }

    /// Shows `pane` of `window` in a session of its own, which streams to
    /// `sink`: its screen first, as tmux has it, then what it prints. The pane
    /// is shown only as the pane of that window: where the tracking entry binds
    /// the window to another pane, or the host lists another pane for it, the
    /// answer is [`TmuxError::WindowChanged`] and nothing is attached, so a
    /// pane another client moved to another window is never shown for this one.
    ///
    /// # Errors
    /// [`TmuxError::WindowChanged`] when the window does not hold `pane`,
    /// [`TmuxError::WindowGone`] when it is closed, and those of the attach.
    pub async fn attach_window(
        &self,
        id: ControlId,
        window: WindowId,
        pane: PaneId,
        size: TerminalSize,
        sink: impl OutputSink,
    ) -> Result<SessionId, TmuxError> {
        let control = self.control(id)?;
        self.handoff(HandoffStep::BeforeLookup).await;
        // The pane is pinned in the step that checks that it is the window's,
        // so a page read meanwhile cannot drop it between the lookup and the
        // attach. One the list offered may have been dropped to make room for
        // others: the window is looked up by its id and tracked again, pinned
        // as it is tracked, and only the pane the host reports for it is
        // accepted. A window that closed since is gone.
        let pinned = match control.pin_bound(window, pane)? {
            Some(pin) => pin,
            None => self.track_window_pane(&control, window, pane).await?,
        };
        let shared = Arc::clone(&pinned.0);
        self.handoff(HandoffStep::Pinned).await;
        // A pane another session still shows is free once that closes, a
        // moment after: wait for it, before taking a slot, so the wait holds
        // none.
        let deadline = tokio::time::Instant::now() + PANE_RELEASE_WAIT;
        loop {
            let released = shared.released.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            {
                let state = lock(&shared.state);
                if state.ended.is_some() {
                    return Err(TmuxError::NoSuchPane);
                }
                if state.phase == Phase::Hidden {
                    break;
                }
            }
            if tokio::time::timeout_at(deadline, released).await.is_err() {
                return Err(TmuxError::NoSuchPane);
            }
        }
        // The pane's own tag decides whether it is an agent's, whatever the
        // client's session says: a pane the launch wrapper tagged keeps its tag
        // when another client moves it into this session (`break-pane`,
        // `move-pane`, `join-pane`), and the session-level flag, read when the
        // client attached, does not see it. The tag came with the listing that
        // tracked the pane's window, so a pane that joined after the attach has
        // its own, and no round trip waits behind the replies already queued. A
        // pane no listing said anything of is asked now. A reply that cannot be
        // read counts as a tag: a pane that cannot be shown to be plain is not
        // offered a password.
        let tagged = control.pane_is_tagged(pane).await;
        // A slot first: a full table leaves the pane as it was.
        let slot = self.sessions.reserve()?;
        let (epoch, generation) = Self::begin(&shared)?;
        control.shown.store(true, Ordering::Relaxed);
        self.handoff(HandoffStep::Capturing).await;
        let (events_tx, events) = mpsc::channel(64);
        let (input, inputs) = mpsc::channel(64);
        tokio::spawn(forward(
            Arc::clone(&shared),
            events_tx,
            Arc::downgrade(&control),
            pane,
            window,
            epoch,
        ));
        tokio::spawn(keys(
            inputs,
            Arc::downgrade(&control),
            Arc::clone(&shared),
            Binding {
                pane,
                window,
                generation,
                epoch,
            },
        ));
        let session = self.sessions.attach(
            slot,
            TerminalStream {
                input,
                events,
                terminator: Box::new(PaneTerminator {
                    id: pane,
                    pane: Arc::clone(&shared),
                    control: Arc::downgrade(&control),
                }),
            },
            sink,
            SessionMeta {
                kind: SessionKind::Ssh,
                host: control.host.clone(),
                transfers: false,
                agent: control.agent || tagged,
                tmux_client: false,
                software_flow: false,
            },
        );
        // The sink is installed: the reader finds the pane through the map, and
        // the pane stays in it while a session shows it.
        transition(&mut lock(&shared.state), Event::Installed);
        self.handoff(HandoffStep::Attached).await;
        control.send(TmuxCommand::Size {
            cols: size.cols(),
            rows: size.rows(),
        });
        // Its output again, then its screen as it is from there, for the
        // generation this attach claimed: an attach that was superseded
        // meanwhile queues nothing that acts.
        for what in [
            PaneCommand::Continue,
            PaneCommand::Capture {
                history: HISTORY,
                window,
            },
        ] {
            let _ = control
                .outgoing
                .send(Outgoing::Pane {
                    pane,
                    generation,
                    what,
                })
                .await;
        }
        // The pin goes only now: the attach is registered and asked for.
        drop(pinned);
        Ok(session)
    }

    /// The attach takes the pane: it must be hidden, held by this attach and
    /// not ended. Returns the showing's epoch and the generation its commands
    /// carry.
    fn begin(shared: &Pane) -> Result<(u64, u64), TmuxError> {
        let mut state = lock(&shared.state);
        if state.phase != Phase::Hidden || state.ended.is_some() {
            return Err(TmuxError::NoSuchPane);
        }
        // Only a pane this attach holds can begin: a pane whose window got
        // another pane in the meantime is replaced.
        if state.life.life != Life::Pinned {
            return Err(TmuxError::NoSuchPane);
        }
        transition(&mut state, Event::Begin);
        state.phase = Phase::Capturing;
        state.confirmed = false;
        state.behind = false;
        // Output before the capture is in the screen it reads: the showing's
        // first chunk is that screen.
        state.queue.clear();
        state.bytes = 0;
        state.epoch += 1;
        Ok((state.epoch, state.life.generation))
    }

    /// For tests that know the pane and not its window: the window the pane is
    /// tracked for, else the one of the same number.
    #[cfg(test)]
    async fn attach_pane(
        &self,
        id: ControlId,
        pane: PaneId,
        size: TerminalSize,
        sink: impl OutputSink,
    ) -> Result<SessionId, TmuxError> {
        let window = {
            let control = self.control(id)?;
            let windows = lock(&control.windows);
            windows
                .iter()
                .find(|(_, bound)| **bound == pane)
                .map_or(WindowId(pane.0), |(window, _)| *window)
        };
        self.attach_window(id, window, pane, size, sink).await
    }

    /// Remembers the session the control client `id` attached to.
    pub(crate) fn set_server(&self, id: ControlId, key: SessionKey) {
        if let Ok(control) = self.control(id) {
            *lock(&control.server) = Some(key);
        }
    }

    /// What a control client's pane says it was launched as: the launch key its
    /// tag names, with the pane's own id and pid, and the session the client is
    /// attached to (the server's identity is in its key). The tag is read as
    /// hex digits only, so what runs in the pane cannot put anything else in the
    /// reply. `None` when the pane has no tag, when its text is not
    /// `<key>:<pid>`, when the pid the tag names is not the pane's own process
    /// (a tag copied from another pane or left from an older process), or when
    /// the read fails: the caller then attaches the pane to no record. The tag
    /// proves nothing about who wrote it (the key is in the agent's environment),
    /// so the caller still checks the record it names.
    pub async fn pane_launch(&self, id: ControlId, pane: PaneId) -> Option<PaneLaunch> {
        let control = self.control(id).ok()?;
        let server = lock(&control.server).clone()?;
        let lines = control.ask(TmuxCommand::PaneLaunch { pane }).await.ok()?;
        let tag = pane_launch(&lines)?;
        if tag.tag_pid != tag.pane_pid {
            return None;
        }
        Some(PaneLaunch {
            server,
            agent: tauminus_domain::agent_launch::LaunchToken::parse(&tag.key).ok()?,
            pane: tauminus_domain::LaunchPane {
                id: pane,
                pid: tag.pane_pid,
            },
        })
    }

    /// A point of the attach where a test lets another task act.
    #[cfg(test)]
    async fn handoff(&self, step: HandoffStep) {
        let hook = lock(&self.handoff_hook).clone();
        if let Some(hook) = hook {
            hook(step).await;
        }
    }

    #[cfg(not(test))]
    #[allow(
        clippy::unused_async,
        clippy::unused_self,
        reason = "a hook in tests only"
    )]
    async fn handoff(&self, _step: HandoffStep) {}

    /// A new window in the session; it comes back as a topology event.
    pub fn new_window(&self, id: ControlId) -> Result<(), TmuxError> {
        self.control(id)?.send(TmuxCommand::NewWindow);
        Ok(())
    }

    /// How many windows of this client are not tracked, the client holding
    /// [`MAX_WINDOWS`] already.
    ///
    /// # Errors
    /// [`TmuxError::Ended`] when the client is gone.
    pub fn omitted_windows(&self, id: ControlId) -> Result<usize, TmuxError> {
        let control = self.control(id)?;
        let tracked = lock(&control.windows).len();
        Ok(control
            .total
            .load(Ordering::Relaxed)
            .saturating_sub(tracked))
    }

    /// A page of the session's windows whose name or number holds `query`
    /// (all of them when it is empty), read from tmux now, so the list is
    /// the session's and not a copy that went stale. Every window on the page
    /// can be shown: it is tracked, up to [`EXTRA_TRACKED`] beyond the
    /// first [`MAX_WINDOWS`], the oldest of those that is not shown making
    /// room. At most [`MAX_PAGE`] a page. O(W) for W windows, which tmux
    /// lists in at most [`tauminus_domain::MAX_REPLY_LINES`] lines.
    ///
    /// # Errors
    /// [`TmuxError::Ended`] when the client is gone, or tmux's refusal.
    pub async fn windows_page(
        &self,
        id: ControlId,
        query: &str,
        offset: usize,
        limit: usize,
    ) -> Result<WindowPage, TmuxError> {
        let control = self.control(id)?;
        let listed: Vec<WindowInfo> = control
            .ask(TmuxCommand::ListWindows)
            .await?
            .iter()
            .filter_map(|line| WindowInfo::parse(line))
            .collect();
        control.note_tags(&listed);
        control.total.store(listed.len(), Ordering::Relaxed);
        let needle = query.trim().to_lowercase();
        let matching: Vec<&WindowInfo> = listed
            .iter()
            .filter(|w| {
                needle.is_empty()
                    || w.name.to_lowercase().contains(&needle)
                    || w.window.0.to_string() == needle
            })
            .collect();
        let items: Vec<TabWindow> = matching
            .iter()
            .skip(offset)
            .take(limit.min(MAX_PAGE))
            .filter(|w| w.panes == 1)
            .map(|w| TabWindow {
                window: w.window,
                pane: w.pane,
                name: w.name.clone(),
            })
            .collect();
        for item in &items {
            // A window past the room is only listed, and a retired client tracks none.
            let _ = control.track_extra(item);
        }
        Ok(WindowPage {
            total: listed.len(),
            matched: matching.len(),
            items,
        })
    }

    /// Finds `window` on the host now and tracks it, so it can be shown,
    /// whatever was dropped since a list offered it: the oldest tracked extra
    /// that is not shown makes room. The answer is the window as it is, with
    /// the pane it shows. O(1) commands.
    ///
    /// # Errors
    /// [`TmuxError::WindowGone`] when the window is closed, [`TmuxError::Split`]
    /// when it holds several panes, [`TmuxError::Ended`] when the client is gone.
    pub async fn resolve_window(
        &self,
        id: ControlId,
        window: WindowId,
    ) -> Result<TabWindow, TmuxError> {
        let control = self.control(id)?;
        let found = control
            .ask(TmuxCommand::ListWindow { window })
            .await?
            .iter()
            .filter_map(|line| WindowInfo::parse(line))
            .find(|w| w.window == window)
            .ok_or(TmuxError::WindowGone)?;
        control.note_tags(std::slice::from_ref(&found));
        if found.panes != 1 {
            return Err(TmuxError::Split);
        }
        let shown = TabWindow {
            window: found.window,
            pane: found.pane,
            name: found.name,
        };
        match control.track_extra(&shown) {
            Ok(()) => Ok(shown),
            Err(Untracked::NoRoom) => Err(TmuxError::AttachUnavailable(NO_ROOM.to_owned())),
            Err(Untracked::Retired) => Err(TmuxError::Ended),
        }
    }

    /// Tracks `window`, looked up by its id in tmux's list now, and pins its
    /// pane. A pane id alone is never accepted: the pane the host reports for
    /// the window must be `pane`, else the window has changed.
    ///
    /// When the tracked entry is gone by the time it is pinned, the window is
    /// looked up and tracked again, up to [`TRACK_TRIES`] times: only a window
    /// that tmux no longer lists is gone, and a live one is never refused as a
    /// missing pane.
    async fn track_window_pane(
        &self,
        control: &Control,
        window: WindowId,
        pane: PaneId,
    ) -> Result<PanePin, TmuxError> {
        for _ in 0..TRACK_TRIES {
            self.handoff(HandoffStep::BeforeList).await;
            let found = control
                .ask(TmuxCommand::ListWindow { window })
                .await?
                .iter()
                .filter_map(|line| WindowInfo::parse(line))
                .find(|w| w.window == window)
                .ok_or(TmuxError::WindowGone)?;
            control.note_tags(std::slice::from_ref(&found));
            if found.panes != 1 {
                return Err(TmuxError::Split);
            }
            holds_pane(&found, pane)?;
            self.handoff(HandoffStep::AfterList).await;
            let shown = TabWindow {
                window: found.window,
                pane: found.pane,
                name: found.name,
            };
            match control.track(&shown, true) {
                Ok(Some(pin)) => return Ok(pin),
                Ok(None) => self.handoff(HandoffStep::AfterTrack).await,
                Err(Untracked::NoRoom) => {
                    return Err(TmuxError::AttachUnavailable(NO_ROOM.to_owned()));
                }
                Err(Untracked::Retired) => return Err(TmuxError::Ended),
            }
        }
        Err(TmuxError::AttachUnavailable(KEPT_CHANGING.to_owned()))
    }

    /// Closes a local control connection whose result never reached its view.
    /// Its panes end here, with the map's reference still in hand: the reader
    /// ends them too when it learns the link is gone, but only if the client
    /// is still alive then, and this was its last reference.
    pub fn retire(&self, id: ControlId) {
        if let Some(control) = lock(&self.controls).remove(&id) {
            control.end_panes(&TerminalEvent::Exited { code: None });
            control.terminator.terminate();
        }
    }

    pub fn retire_all(&self) {
        for (_, control) in std::mem::take(&mut *lock(&self.controls)) {
            control.end_panes(&TerminalEvent::Exited { code: None });
            control.terminator.terminate();
        }
        lock(&self.open).clear();
    }

    /// Leaves the session running and stops showing it.
    pub fn detach(&self, id: ControlId) -> Result<(), TmuxError> {
        let control = self.control(id)?;
        control.closing.store(true, Ordering::SeqCst);
        if control
            .outgoing
            .try_send(Outgoing::Command(TmuxCommand::Detach, None))
            .is_err()
        {
            self.retire(id);
        }
        Ok(())
    }
}

/// What following a listing of windows decided.
struct Followed {
    /// The windows to tell the view, each once.
    told: Vec<TabWindow>,
    /// Tracked windows that hold several panes: each is asked which panes.
    splits: Vec<WindowInfo>,
    /// Windows the view was told are split that hold one pane again.
    unsplit: Vec<WindowId>,
}

impl Control {
    /// Ends every pane's showing: its session ends and gives its slot back,
    /// and whoever waits for its first capture is released. Under the tracking
    /// lock, so no attach pins a pane between the ending and the next one.
    fn end_panes(&self, event: &TerminalEvent) {
        let _tracking = lock(&self.extras);
        // From here nothing is tracked: see `track`.
        self.retired.store(true, Ordering::SeqCst);
        for (_, pane) in lock(&self.panes).drain() {
            pane.end(event.clone());
        }
    }

    /// Sends a command and waits for its reply.
    async fn ask(&self, command: TmuxCommand) -> Result<Vec<String>, TmuxError> {
        let (tx, rx) = oneshot::channel();
        self.outgoing
            .send(Outgoing::Command(command, Some(tx)))
            .await
            .map_err(|_| TmuxError::Ended)?;
        let reply = tokio::time::timeout(ANSWER, rx)
            .await
            .map_err(|_| TmuxError::Refused("tmux did not answer".into()))?
            .map_err(|_| TmuxError::Ended)?;
        if reply.ok {
            Ok(reply.lines)
        } else {
            Err(TmuxError::Refused(shown_text(
                &reply.lines.join(" "),
                MAX_NAME_CHARS,
            )))
        }
    }

    /// Remembers whether each listed window's pane carries a launch tag, from
    /// the listing's own `T<length>` field. A line without one says nothing, and
    /// a pane that was remembered keeps what it had. O(listed).
    fn note_tags(&self, listed: &[WindowInfo]) {
        let mut tags = lock(&self.tags);
        for info in listed {
            let Some(tagged) = info.tagged else { continue };
            if tags.len() >= MAX_TAGS && !tags.contains_key(&info.pane) {
                tags.clear();
            }
            tags.insert(info.pane, tagged);
        }
    }

    /// Whether the listings said `pane` carries a launch tag; `None` when none
    /// of them said anything of it.
    fn tag_of(&self, pane: PaneId) -> Option<bool> {
        lock(&self.tags).get(&pane).copied()
    }

    /// Whether `pane` carries a launch tag: what the listings said, else asked of
    /// tmux now. A reply that cannot be read counts as a tag.
    async fn pane_is_tagged(&self, pane: PaneId) -> bool {
        if let Some(tagged) = self.tag_of(pane) {
            return tagged;
        }
        match self.ask(TmuxCommand::PaneTag { pane }).await {
            Ok(lines) => pane_tag_length(&lines).unwrap_or(true),
            Err(_) => true,
        }
    }

    /// Sends a command whose reply does not matter; dropped if the queue is
    /// full, which only a stalled channel fills.
    fn send(&self, command: TmuxCommand) {
        let _ = self.outgoing.try_send(Outgoing::Command(command, None));
    }

    /// Tracks a window of a page when it is not tracked, making room by
    /// dropping the oldest tracked extra that no session shows. `false` when
    /// there is no room. O(E) for E extras.
    fn track_extra(&self, window: &TabWindow) -> Result<(), Untracked> {
        self.track(window, false).map(|_| ())
    }

    /// Tracks `window`, `pin`ned when asked: the pin is taken in the step that
    /// adds or finds the pane, so no eviction falls between. `None` when
    /// there is no room. A pane is dropped only while it is hidden and no
    /// attach holds it, and the check and the drop are one step.
    ///
    /// The whole of it runs under the `extras` lock, which every eviction
    /// takes: the check that the window is tracked and the pin of its pane
    /// are one step with respect to eviction, with no lock released between.
    /// With `pin` the answer is always a pin: a tracked window whose pane is
    /// missing from the map is tracked again in the same step.
    fn track(&self, window: &TabWindow, pin: bool) -> Result<Option<PanePin>, Untracked> {
        let mut extras = lock(&self.extras);
        // Checked under the lock the retirement takes to end the panes: a pane
        // registered after that would never hear of its end.
        if self.retired.load(Ordering::SeqCst) {
            return Err(Untracked::Retired);
        }
        if lock(&self.windows).contains_key(&window.window) {
            #[cfg(test)]
            if let Some(hook) = lock(&self.track_hook).clone() {
                hook(self);
            }
            if !pin {
                return Ok(None);
            }
            if let Some(held) = self.pin(window.pane) {
                return Ok(Some(held));
            }
            // Tracked by id but its pane is not in the map: a window that was
            // closed and listed again, or one whose pane changed. It is
            // tracked again below, in this same step.
        }
        let mut tries = extras.len();
        while extras.len() >= EXTRA_TRACKED && tries > 0 {
            tries -= 1;
            let Some(old) = extras.pop_front() else { break };
            if !self.try_evict(old) {
                extras.push_back(old);
            }
        }
        if extras.len() >= EXTRA_TRACKED {
            return Err(Untracked::NoRoom);
        }
        let (held, _) = self.add(window, pin);
        if !extras.contains(&window.window) {
            extras.push_back(window.window);
        }
        Ok(held)
    }

    /// Holds `pane` as the pane of `window`, in one step under the tracking
    /// lock: the window must be tracked with this pane. `Ok(None)` when it is
    /// not tracked (the caller looks the window up by its id), and
    /// [`TmuxError::WindowChanged`] when the window is tracked with another.
    fn pin_bound(&self, window: WindowId, pane: PaneId) -> Result<Option<PanePin>, TmuxError> {
        let _tracking = lock(&self.extras);
        if self.retired.load(Ordering::SeqCst) {
            return Err(TmuxError::Ended);
        }
        match lock(&self.windows).get(&window).copied() {
            Some(bound) if bound == pane => Ok(self.pin(pane)),
            Some(_) => Err(TmuxError::WindowChanged),
            None => Ok(None),
        }
    }

    /// Holds the tracked pane `pane`, if there is one, in the step that finds
    /// it: eviction takes the same lock to check and to drop.
    fn pin(&self, pane: PaneId) -> Option<PanePin> {
        let panes = lock(&self.panes);
        let shared = panes.get(&pane)?;
        {
            let mut state = lock(&shared.state);
            state.pins += 1;
            transition(&mut state, Event::Claim);
        }
        Some(PanePin(Arc::clone(shared), pane, self.outgoing.clone()))
    }

    /// Starts tracking `window`'s pane, not shown yet: paused, so its
    /// output does not cross the link until a tab shows it.
    ///
    /// The pause is decided under the pane's lock, from its life: only a
    /// hidden pane is paused, and the command carries the generation the
    /// decision was made for. A pane an attach holds or shows is left as it
    /// is. The answer says whether the pane was in use already.
    fn add(&self, window: &TabWindow, pin: bool) -> (Option<PanePin>, bool) {
        // Called under the tracking lock: after a retirement nothing is added.
        if self.retired.load(Ordering::SeqCst) {
            return (None, false);
        }
        // The pane first, so a window that can be seen in the map has its
        // pane there too.
        let (held, pause, in_use) = {
            let mut panes = lock(&self.panes);
            let shared = panes
                .entry(window.pane)
                .or_insert_with(|| Pane::new(&self.attach_seq));
            let mut state = lock(&shared.state);
            let before = state.life.life;
            let in_use = matches!(before, Life::Pinned | Life::Attaching | Life::Live);
            let effects = if pin {
                state.pins += 1;
                transition(&mut state, Event::Claim)
            } else {
                transition(&mut state, Event::ReaderAdd)
            };
            let generation = state.life.generation;
            drop(state);
            let held = pin.then(|| PanePin(Arc::clone(shared), window.pane, self.outgoing.clone()));
            (
                held,
                effects.contains(&Effect::Pause).then_some(generation),
                in_use,
            )
        };
        let previous = {
            let mut windows = lock(&self.windows);
            // Another client moved the pane to this window: no other window is
            // bound to it any more.
            windows.retain(|other, bound| *other == window.window || *bound != window.pane);
            windows.insert(window.window, window.pane)
        };
        // The window had another pane, which another client replaced: its
        // entry goes, when no attach holds it and no session shows it, so it
        // is not kept for a pane that is retired.
        if let Some(old) = previous.filter(|old| *old != window.pane) {
            let mut panes = lock(&self.panes);
            let retired = panes.get(&old).is_some_and(|shared| {
                let state = lock(&shared.state);
                state.pins == 0 && state.life.life == Life::Hidden
            });
            if retired {
                panes.remove(&old);
            }
        }
        if let Some(generation) = pause {
            self.queue(window.pane, generation, PaneCommand::Pause);
        }
        (held, in_use)
    }

    /// Whether `generation` is still the one of `pane`, which must be tracked.
    fn is_current(&self, pane: PaneId, generation: u64) -> bool {
        lock(&self.panes)
            .get(&pane)
            .is_some_and(|shared| lock(&shared.state).life.generation == generation)
    }

    /// Remembers that a command or a reply was dropped for being stale: the
    /// last of them, for tests to read.
    fn log_stale(&self, what: String) {
        tracing::debug!(%what, "dropped a stale tmux command or reply");
        let mut dropped = lock(&self.dropped);
        if dropped.len() >= 64 {
            dropped.pop_front();
        }
        dropped.push_back(what);
    }

    /// The cursor tmux read for a capture, applied while the generation that
    /// asked for it is the pane's.
    fn apply_cursor(&self, pane: PaneId, generation: u64, lines: &[String]) {
        let shared = lock(&self.panes).get(&pane).cloned();
        let Some(shared) = shared else { return };
        let mut state = lock(&shared.state);
        if state.life.generation != generation {
            drop(state);
            self.log_stale(format!("cursor for {pane} of generation {generation}"));
            return;
        }
        state.cursor = lines.first().and_then(|l| PaneCursor::parse(l));
    }

    /// The screen tmux read for a capture, installed only while the
    /// generation that asked for it is the pane's, and while that attach waits
    /// for it. A reply of an earlier attach, which a switch away and back
    /// leaves behind, is dropped: it would take the place of the screen the
    /// new attach asked for. `true` when it was installed.
    fn apply_screen(&self, pane: PaneId, generation: u64, ok: bool, lines: &[String]) -> bool {
        let shared = lock(&self.panes).get(&pane).cloned();
        let Some(shared) = shared else { return false };
        let mut state = lock(&shared.state);
        if state.life.generation != generation {
            drop(state);
            self.log_stale(format!("screen for {pane} of generation {generation}"));
            return false;
        }
        let cursor = state.cursor.take();
        let mut installed = false;
        // A failed read (the pane gone) is no screen.
        if state.phase == Phase::Capturing && ok {
            // Not counted against the pane: a screen with much history is no
            // sign of a flood.
            state.queue.push_back(redraw(lines, cursor));
            state.phase = Phase::Live;
            state.confirmed = true;
            installed = true;
        }
        drop(state);
        if installed {
            shared.confirmed.notify_waiters();
        }
        shared.ready.notify_one();
        installed
    }

    /// Queues a command on a pane for the generation it was decided for.
    fn queue(&self, pane: PaneId, generation: u64, what: PaneCommand) {
        let _ = self.outgoing.try_send(Outgoing::Pane {
            pane,
            generation,
            what,
        });
    }

    /// Drops the tracked window `old` and its pane, if its pane may go: only
    /// a hidden pane no attach holds. The check and the drop are one step on
    /// the pane's map. `true` when it went or was gone already.
    fn try_evict(&self, old: WindowId) -> bool {
        let Some(pane) = lock(&self.windows).get(&old).copied() else {
            return true;
        };
        let mut panes = lock(&self.panes);
        let evict = panes.get(&pane).is_none_or(|shared| {
            let state = lock(&shared.state);
            state.pins == 0
                && step(state.life, Event::Evict, 0)
                    .1
                    .contains(&Effect::Remove)
        });
        if evict {
            panes.remove(&pane);
            drop(panes);
            lock(&self.windows).remove(&old);
        }
        evict
    }

    /// Whether the entry of `pane` ended: a refused showing ends it, and the
    /// window may hold the same pane again by the time it is listed. The entry
    /// is then replaced by a new one, and the view told, as for a new pane.
    fn is_ended(&self, pane: PaneId) -> bool {
        lock(&self.panes)
            .get(&pane)
            .is_some_and(|shared| lock(&shared.state).ended.is_some())
    }

    /// Follows the windows of tmux's list as one step, under the tracking lock
    /// every attach's pin and every eviction takes, so the reader never acts
    /// on a pane an attach moved a moment before. Windows with the pane they
    /// had are left alone. Every window whose pane changed is found first,
    /// then all their old panes end their sessions, then all the new panes
    /// are tracked: a swap or a rotation of panes between windows changes
    /// several at once, and a pane that one window left and another took is
    /// a new entry for the second. The answer is the windows to tell the view,
    /// each once: every window whose pane changed, or whose pane's showing ended
    /// (refused), whether or not its new pane is held by a session that is
    /// about to end, and a window new to the
    /// tracking unless an attach holds its pane already. O(n) for n listed.
    fn follow_windows(&self, infos: &[WindowInfo], complete: bool) -> Followed {
        self.note_tags(infos);
        let _tracking = lock(&self.extras);
        if self.retired.load(Ordering::SeqCst) {
            return Followed {
                told: Vec::new(),
                splits: Vec::new(),
                unsplit: Vec::new(),
            };
        }
        let mut changed: Vec<(&WindowInfo, PaneId)> = Vec::new();
        let mut fresh: Vec<&WindowInfo> = Vec::new();
        let mut splits: Vec<WindowInfo> = Vec::new();
        let mut unsplit: Vec<WindowId> = Vec::new();
        // Who owns each pane the listing names, before any window is
        // classified: a window whose pane is listed under another window has
        // lost that pane, split or not, and its showing ends with the rest.
        let owners: HashMap<PaneId, WindowId> =
            infos.iter().map(|info| (info.pane, info.window)).collect();
        for info in infos {
            let known = lock(&self.windows).get(&info.window).copied();
            #[cfg(test)]
            if let Some(hook) = lock(&self.follow_hook).clone() {
                hook(self, info.window);
            }
            if info.panes <= 1 && lock(&self.split).remove(&info.window) {
                // A window that holds one pane again can be told split again.
                unsplit.push(info.window);
            }
            match known {
                None => fresh.push(info),
                // A tracked window with several panes is no replacement of its
                // pane: another client split it. Whether the pane the view
                // shows is still in it is asked of tmux.
                Some(pane)
                    if info.panes > 1
                        && owners.get(&pane).is_none_or(|owner| *owner == info.window) =>
                {
                    splits.push(info.clone());
                }
                Some(pane) if pane != info.pane || self.is_ended(pane) => {
                    changed.push((info, pane));
                }
                // The pane it had: nothing to do, and nothing to tell the view.
                Some(_) => {}
            }
        }
        // Every old session ends before any new pane is tracked.
        for (_, old) in &changed {
            let old = lock(&self.panes).remove(old);
            if let Some(old) = old {
                let effects = transition(&mut lock(&old.state), Event::TopologyReplaced);
                if effects.contains(&Effect::EndSession) {
                    old.end(TerminalEvent::Exited { code: None });
                }
            }
        }
        // A pane a new binding takes may still be the entry of a window that is
        // not in a complete listing: tmux closed it, and its close was not
        // announced yet. That window is gone now, so its entry ends here and
        // the late announcement finds nothing of the pane to end. A holder
        // that is in the listing is a window of this same step.
        if complete {
            let listed: HashSet<WindowId> = infos.iter().map(|i| i.window).collect();
            for info in changed
                .iter()
                .map(|(info, _)| *info)
                .chain(fresh.iter().copied())
            {
                self.retire_holder_of(info, &listed);
            }
        }
        let mut told = Vec::new();
        let tabbed = |info: &WindowInfo| TabWindow {
            window: info.window,
            pane: info.pane,
            name: info.name.clone(),
        };
        for (info, _) in changed {
            self.add(&tabbed(info), false);
            told.push(tabbed(info));
        }
        for info in fresh {
            // Past the limit the window is counted and not tracked: the bar
            // reaches it through a page.
            if lock(&self.windows).len() >= MAX_WINDOWS {
                continue;
            }
            let window = tabbed(info);
            self.add(&window, false);
            // A new window is told whatever its pane was held by: a holder
            // still listed ended with the step, and one that is not was just
            // retired.
            told.push(window);
        }
        Followed {
            told,
            splits,
            unsplit,
        }
    }

    /// Ends the entry of the window that holds `info`'s pane while it is not
    /// in `listed`. The caller holds the tracking lock.
    fn retire_holder_of(&self, info: &WindowInfo, listed: &HashSet<WindowId>) {
        let holder = lock(&self.windows)
            .iter()
            .find(|(window, pane)| **pane == info.pane && !listed.contains(window))
            .map(|(window, _)| *window);
        let Some(holder) = holder else { return };
        lock(&self.windows).remove(&holder);
        let old = lock(&self.panes).remove(&info.pane);
        if let Some(old) = old {
            let effects = transition(&mut lock(&old.state), Event::TopologyReplaced);
            if effects.contains(&Effect::EndSession) {
                old.end(TerminalEvent::Exited { code: None });
            }
        }
    }

    /// [`Control::follow_windows`] for one window.
    #[cfg(test)]
    fn follow_window(&self, info: &WindowInfo) -> Option<TabWindow> {
        self.follow_windows(std::slice::from_ref(info), false)
            .told
            .pop()
    }

    /// What to do once no pane is shown. With no window left in tmux there
    /// is nothing to show: the client detaches now. With windows left, a
    /// tab may be about to show another one (a window closed on the host, or
    /// a switch in progress), so the client stays for [`UNSEEN_GRACE`] and
    /// detaches then only if still nothing is shown. O(1).
    fn nothing_shown(self: &Arc<Self>) {
        if lock(&self.windows).is_empty() {
            self.send(TmuxCommand::Detach);
            return;
        }
        if self.grace.swap(true, Ordering::AcqRel) {
            return;
        }
        let control = Arc::downgrade(self);
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            self.grace.store(false, Ordering::Release);
            self.send(TmuxCommand::Detach);
            return;
        };
        runtime.spawn(async move {
            tokio::time::sleep(UNSEEN_GRACE).await;
            if let Some(control) = control.upgrade() {
                control.grace.store(false, Ordering::Release);
                if !control.shows_any() {
                    control.send(TmuxCommand::Detach);
                }
            }
        });
    }

    /// Whether any pane is shown; the client detaches when the last is
    /// closed.
    fn shows_any(&self) -> bool {
        lock(&self.panes)
            .values()
            .any(|p| lock(&p.state).phase != Phase::Hidden)
    }
}

/// Reads the control channel and writes commands to it.
struct Reader {
    /// To the writer task, in order: the reader never waits on a write,
    /// which would wait on the reader. Bounded with the replies awaited, at
    /// [`MAX_PENDING`]. Lines are wiped once written: one may carry keys.
    input: mpsc::UnboundedSender<TerminalInput>,
    /// Why the client must end, once it must.
    broken: Option<&'static str>,
    parser: ControlParser,
    fifo: VecDeque<Pending>,
    control: Weak<Control>,
    topology: Box<dyn TopologySink>,
    /// A listing asked for by a new window is on its way. A host that adds
    /// windows in a flood costs one listing at a time and one more after it,
    /// not one each: the queue of replies awaited stays short.
    list_in_flight: bool,
    /// A window came while that listing was in flight.
    list_again: bool,
    /// The cursor reply of a capture was a refusal: the screen reply behind it
    /// is dropped, whatever it holds. Pane content can print anything, so what
    /// a refusal is is read from the cursor's reply only.
    refused: Option<(PaneId, u64)>,
}

impl Reader {
    async fn run(
        mut self,
        mut events: mpsc::Receiver<TerminalEvent>,
        mut requests: mpsc::Receiver<Outgoing>,
    ) {
        let (reason, lost) = 'run: loop {
            tokio::select! {
                event = events.recv() => match event {
                    Some(TerminalEvent::Output(bytes)) => {
                        let parsed = match self.parser.push(&bytes) {
                            Ok(parsed) => parsed,
                            Err(error) => {
                                tracing::warn!(%error, "tmux control stream unreadable");
                                break 'run (Some(error.to_string()), false);
                            }
                        };
                        for event in parsed {
                            if let Some(ended) = self.handle(event) {
                                break 'run ended;
                            }
                        }
                        if let Some(why) = self.broken {
                            break 'run (Some(why.to_owned()), false);
                        }
                    }
                    Some(TerminalEvent::Exited { .. } | TerminalEvent::Closed) | None => break (None, false),
                    // A control channel draws no screen of its own.
                    Some(TerminalEvent::Drawn) => {}
                    Some(TerminalEvent::Lost) => break (None, true),
                },
                request = requests.recv() => match request {
                    Some(request) => {
                        self.write(request);
                        if let Some(why) = self.broken {
                            break 'run (Some(why.to_owned()), false);
                        }
                    }
                    None => break (None, false),
                },
            }
        };
        self.finish(reason, lost);
    }

    fn line(&mut self, line: String, pending: Pending) {
        self.line_for(line, pending, None);
    }

    fn discard_refused(&mut self) {
        while matches!(self.fifo.front(), Some(Pending::Conditional(refused, _)) if refused.refused())
        {
            self.fifo.pop_front();
        }
    }

    fn pending_for(&mut self, pending: Pending, delivery: Option<&crate::ports::InputDelivery>) {
        self.fifo.push_back(
            match delivery.and_then(crate::ports::InputDelivery::decision) {
                Some(decision) => Pending::Conditional(decision, Box::new(pending)),
                None => pending,
            },
        );
    }

    fn line_for(
        &mut self,
        line: String,
        pending: Pending,
        delivery: Option<&crate::ports::InputDelivery>,
    ) {
        self.discard_refused();
        let line =
            TerminalInput::ControlLine(Zeroizing::new(line)).with_delivery(delivery.cloned());
        if self.fifo.len() >= MAX_PENDING {
            self.broken = Some("tmux stopped answering");
            return;
        }
        self.pending_for(pending, delivery);
        let _ = self.input.send(line);
    }

    /// Writes `command`'s lines. Keys under `delivery` exist in `fifo` only
    /// if the transport sends their guarded line.
    fn write_command(
        &mut self,
        mut command: TmuxCommand,
        mut reply: Option<oneshot::Sender<Reply>>,
        delivery: Option<&crate::ports::InputDelivery>,
    ) {
        let encoded = command.encode();
        // Guarded keys: each line has the reply of the check, then the
        // reply of the keys or of the refusal.
        let guarded = match &command {
            TmuxCommand::Guarded {
                pane,
                attach,
                window,
                command,
            } if matches!(**command, TmuxCommand::Keys { .. }) => Some((*pane, *attach, *window)),
            _ => None,
        };
        wipe(&mut command);
        let mut lines = encoded.into_iter().peekable();
        while let Some(line) = lines.next() {
            if let Some((pane, generation, window)) = guarded {
                self.line_for(
                    line,
                    Pending::Guard {
                        pane,
                        generation,
                        window,
                        branches: 1,
                    },
                    delivery,
                );
                if self.broken.is_none() {
                    self.pending_for(Pending::Keys(pane, generation, window), delivery);
                }
                continue;
            }
            // One reply per line; the waiter takes the last one's.
            let pending = match (lines.peek(), reply.take()) {
                (None, Some(reply)) => Pending::Reply(reply),
                (_, taken) => {
                    reply = taken;
                    Pending::Ignore
                }
            };
            self.line(line, pending);
        }
    }

    fn write(&mut self, request: Outgoing) {
        match request {
            Outgoing::Keys(mut command, delivery) => {
                // The client's writer is shared by every pane and control
                // command: an interrupt behind any line not yet answered
                // would be queued, so it is skipped. Every line written
                // holds a place in `fifo` until tmux answers it.
                self.discard_refused();
                if delivery.is_nonblocking() && !self.fifo.is_empty() {
                    wipe(&mut command);
                    delivery.skip_busy();
                } else {
                    self.write_command(command, None, Some(&delivery));
                }
            }
            Outgoing::Command(command, reply) => self.write_command(command, reply, None),
            Outgoing::Pane {
                pane,
                generation,
                what,
            } => {
                let Some(control) = self.control.upgrade() else {
                    return;
                };
                if !control.is_current(pane, generation) {
                    control.log_stale(format!("command for {pane} of generation {generation}"));
                    return;
                }
                match what {
                    PaneCommand::Pause => {
                        for line in (TmuxCommand::Pause { pane }).encode() {
                            self.line(line, Pending::Ack(pane, generation));
                        }
                    }
                    PaneCommand::Continue => {
                        for line in (TmuxCommand::Continue { pane }).encode() {
                            self.line(line, Pending::Ack(pane, generation));
                        }
                    }
                    // One line, two replies: the cursor's, then the screen's,
                    // each remembered with the generation that asked.
                    // The check and the capture are one step in tmux's queue: the
                    // screen is read only while the pane is in the window.
                    PaneCommand::Capture { history, window } => {
                        let snapshot = TmuxCommand::Guarded {
                            window,
                            pane,
                            attach: generation,
                            command: Box::new(TmuxCommand::Snapshot { pane, history }),
                        };
                        for line in snapshot.encode() {
                            self.line(
                                line,
                                Pending::Guard {
                                    pane,
                                    generation,
                                    window,
                                    branches: 2,
                                },
                            );
                            if self.broken.is_none() {
                                self.fifo.push_back(Pending::Cursor(pane, generation));
                                self.fifo.push_back(Pending::Screen(pane, generation));
                            }
                        }
                    }
                }
            }
        }
    }

    /// What the next reply answers: refused conditional lines were never
    /// written, so they get none. Ends an untargeted listing in flight, and
    /// says whether another was asked for meanwhile.
    fn next_reply(&mut self) -> (Option<Pending>, bool) {
        self.discard_refused();
        let popped = self.fifo.pop_front().map(|pending| match pending {
            Pending::Conditional(_, pending) => *pending,
            other => other,
        });
        let listing = matches!(popped, Some(Pending::Windows { targeted: false }));
        if listing {
            self.list_in_flight = false;
        }
        (popped, listing && std::mem::take(&mut self.list_again))
    }

    /// `Some` when the client ended: why, and whether the link was lost.
    fn handle(&mut self, event: ControlEvent) -> Option<(Option<String>, bool)> {
        let control = self.control.upgrade()?;
        match event {
            ControlEvent::Reply { ok, lines, .. } => {
                let (popped, relist) = self.next_reply();
                match popped {
                    Some(Pending::Reply(tx)) => {
                        let _ = tx.send(Reply { ok, lines });
                    }
                    // Before start's own listing, a window tmux announced is in it.
                    Some(Pending::Panes { window, listed }) if ok => {
                        self.panes_listed(&control, window, listed.as_ref(), &lines);
                    }
                    Some(Pending::Windows { .. })
                        if ok && control.started.load(Ordering::Relaxed) =>
                    {
                        self.windows(&control, &lines);
                    }
                    Some(
                        pending @ (Pending::Guard { .. }
                        | Pending::Keys(..)
                        | Pending::Cursor(..)
                        | Pending::Screen(..)),
                    ) => self.reply_to_pane(&control, &pending, ok, &lines),
                    Some(Pending::Ack(pane, generation)) => {
                        if !control.is_current(pane, generation) {
                            control.log_stale(format!(
                                "acknowledgement for {pane} of generation {generation}"
                            ));
                        }
                    }
                    // `next_reply` unwraps a conditional reply.
                    Some(
                        Pending::Ignore
                        | Pending::Conditional(..)
                        | Pending::Windows { .. }
                        | Pending::Panes { .. },
                    )
                    | None => {}
                }
                if relist {
                    self.list_windows(false);
                }
            }
            ControlEvent::Output { pane, data } => {
                if let Some(shared) = lock(&control.panes).get(&pane).cloned() {
                    let mut state = lock(&shared.state);
                    // Behind: dropped; its screen is read again once caught up.
                    let mut pause = false;
                    if state.phase == Phase::Live && state.ended.is_none() && !state.behind {
                        if state.bytes + data.len() > HIGH {
                            state.behind = true;
                            pause = true;
                        } else {
                            state.bytes += data.len();
                            state.queue.push_back(data);
                        }
                    }
                    drop(state);
                    shared.ready.notify_one();
                    if pause {
                        self.command(TmuxCommand::Pause { pane });
                    }
                }
            }
            ControlEvent::WindowAdd { .. } => {
                if self.list_in_flight {
                    self.list_again = true;
                } else {
                    self.list_windows(false);
                }
            }
            ControlEvent::LayoutChange { window, layout } => {
                self.layout_changed(&control, window, &layout);
            }
            ControlEvent::WindowClose { window } => {
                if let Some(pane) = lock(&control.windows).remove(&window)
                    && let Some(shared) = lock(&control.panes).remove(&pane)
                {
                    shared.end(TerminalEvent::Exited { code: None });
                }
                lock(&control.split).remove(&window);
                lock(&control.layouts).remove(&window);
                let _ = self.topology.send(TopologyEvent::Closed { window });
                let total = control
                    .total
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, |t| {
                        Some(t.saturating_sub(1))
                    })
                    .map_or(0, |t| t.saturating_sub(1));
                let _ = self.topology.send(TopologyEvent::Total { total });
                self.detach_if_unseen(&control);
            }
            ControlEvent::WindowRenamed { window, name } => {
                let _ = self.topology.send(TopologyEvent::Renamed { window, name });
            }
            ControlEvent::Exit { reason } => return Some((reason, false)),
            // tmux saying so of a pause the app asked for.
            ControlEvent::Pause { .. }
            | ControlEvent::Continue { .. }
            | ControlEvent::SessionChanged { .. } => {}
        }
        None
    }

    fn command(&mut self, command: TmuxCommand) {
        self.write(Outgoing::Command(command, None));
    }

    /// Once a pane was shown and none is now, the client goes: it would
    /// hold window sizes, and no tab is left to detach it from.
    fn detach_if_unseen(&mut self, control: &Control) {
        if control.shown.load(Ordering::Relaxed)
            && !control.shows_any()
            && let Some(arc) = self.control.upgrade()
        {
            arc.nothing_shown();
        }
    }

    fn list_windows(&mut self, targeted: bool) {
        if !targeted {
            self.list_in_flight = true;
        }
        for line in TmuxCommand::ListWindows.encode() {
            self.line(line, Pending::Windows { targeted });
        }
    }

    /// A window's layout changed. Without the pane the view shows, the window
    /// is listed again. With it and others, another client split the window:
    /// tmux is asked for the panes at once, with no listing of windows to
    /// wait for, and the answer tells the view once for each split. With it
    /// alone, a window that was split is whole again.
    fn layout_changed(&mut self, control: &Control, window: WindowId, layout: &str) {
        let Some(pane) = lock(&control.windows).get(&window).copied() else {
            return;
        };
        let in_layout = layout_panes(layout);
        lock(&control.layouts).insert(window, in_layout.len());
        if !in_layout.contains(&pane) {
            self.list_windows(true);
        } else if in_layout.len() <= 1 {
            // One pane again: the notice of an earlier split goes, and the next
            // split is a new one.
            if lock(&control.split).remove(&window) {
                let _ = self.topology.send(TopologyEvent::WindowUnsplit { window });
            }
        } else if !lock(&control.split).contains(&window) {
            for line in (TmuxCommand::ListPanes { window }).encode() {
                self.line(
                    line,
                    Pending::Panes {
                        window,
                        listed: None,
                    },
                );
            }
        }
    }

    /// What a reply to a command on a pane does: its cursor and screen, and
    /// the checks that guard them.
    fn reply_to_pane(&mut self, control: &Control, pending: &Pending, ok: bool, lines: &[String]) {
        let pending = match pending {
            Pending::Guard {
                pane,
                generation,
                window,
                branches,
            } => Pending::Guard {
                pane: *pane,
                generation: *generation,
                window: *window,
                branches: *branches,
            },
            Pending::Keys(a, b, c) => Pending::Keys(*a, *b, *c),
            Pending::Cursor(a, b) => Pending::Cursor(*a, *b),
            Pending::Screen(a, b) => Pending::Screen(*a, *b),
            _ => return,
        };
        match pending {
            Pending::Guard {
                pane,
                generation,
                window,
                branches,
            } => {
                // An error: the branch never ran, so its replies never come.
                if !ok {
                    for _ in 0..branches {
                        self.fifo.pop_front();
                    }
                    self.refuse(control, pane, generation, window);
                }
            }
            Pending::Keys(pane, generation, window) => {
                if !ok
                    || lines
                        .first()
                        .is_some_and(|l| GuardRefusal::parse(l).is_some())
                {
                    self.refuse(control, pane, generation, window);
                }
            }
            Pending::Cursor(pane, generation) => {
                let refusal = lines.first().and_then(|l| GuardRefusal::parse(l));
                if let Some(refusal) = refusal.filter(|_| ok) {
                    self.refused = Some((pane, generation));
                    self.refuse(control, pane, generation, refusal.window);
                } else if ok {
                    control.apply_cursor(pane, generation, lines);
                }
            }
            Pending::Screen(pane, generation) => {
                if self.refused.take() == Some((pane, generation)) {
                    control.log_stale(format!(
                        "screen for {pane} of generation {generation}, refused"
                    ));
                } else {
                    control.apply_screen(pane, generation, ok, lines);
                }
            }
            Pending::Ignore
            | Pending::Conditional(..)
            | Pending::Reply(_)
            | Pending::Windows { .. }
            | Pending::Panes { .. }
            | Pending::Ack(..) => {}
        }
    }

    /// tmux did not find `pane` in `window` when it ran a command for the
    /// attach `generation`: another client moved the pane. Nothing more is sent
    /// to the pane for that attach, its session ends without having drawn or
    /// taken input, and the window is listed again so the view attaches the
    /// pane the window has now. A refusal of an attach that is not the pane's
    /// current one is only noted.
    fn refuse(&mut self, control: &Control, pane: PaneId, generation: u64, window: WindowId) {
        if !control.is_current(pane, generation) {
            control.log_stale(format!("refusal for {pane} of generation {generation}"));
            return;
        }
        let Some(shared) = lock(&control.panes).get(&pane).cloned() else {
            return;
        };
        let first = lock(&shared.state).ended.is_none();
        shared.end(TerminalEvent::Exited { code: None });
        control.log_stale(format!("{pane} is not in {window}: refused"));
        // One listing for the pane, however many commands were refused.
        if first {
            self.list_windows(true);
        }
    }

    /// The windows as listed now: new ones are shown, and each window whose
    /// pane changed shows the pane it has now, its old one having gone.
    fn windows(&mut self, control: &Control, lines: &[String]) {
        let total = lines.iter().filter_map(|l| WindowInfo::parse(l)).count();
        if control.total.swap(total, Ordering::Relaxed) != total {
            let _ = self.topology.send(TopologyEvent::Total { total });
        }
        let infos: Vec<WindowInfo> = lines.iter().filter_map(|l| WindowInfo::parse(l)).collect();
        let followed = control.follow_windows(&infos, true);
        for window in followed.unsplit {
            let _ = self.topology.send(TopologyEvent::WindowUnsplit { window });
        }
        for window in followed.told {
            let _ = self.topology.send(TopologyEvent::Window(window));
        }
        for info in followed.splits {
            for line in (TmuxCommand::ListPanes {
                window: info.window,
            })
            .encode()
            {
                self.line(
                    line,
                    Pending::Panes {
                        window: info.window,
                        listed: Some(info.clone()),
                    },
                );
            }
        }
    }

    /// The panes of a window that holds several: when the pane the view shows
    /// is one of them, another client split the window, and the view is told
    /// once and keeps the pane it has. When it is not, that pane was replaced,
    /// as for a window with one pane.
    fn panes_listed(
        &mut self,
        control: &Control,
        window: WindowId,
        listed: Option<&WindowInfo>,
        lines: &[String],
    ) {
        let panes: Vec<PaneId> = lines
            .iter()
            .filter_map(|l| l.strip_prefix('%')?.parse().ok().map(PaneId))
            .collect();
        let shown = lock(&control.windows).get(&window).copied();
        // The split is told when tmux confirms several panes and the last
        // layout notice agrees: a listing that raced a collapse is out of date.
        let several = panes.len() > 1
            && (listed.is_some()
                || lock(&control.layouts)
                    .get(&window)
                    .is_none_or(|leaves| *leaves > 1));
        match shown {
            Some(shown) if panes.contains(&shown) => {
                if !several {
                    if panes.len() <= 1 && lock(&control.split).remove(&window) {
                        let _ = self.topology.send(TopologyEvent::WindowUnsplit { window });
                    }
                } else if lock(&control.split).insert(window) {
                    let _ = self.topology.send(TopologyEvent::WindowSplit {
                        window,
                        panes,
                        shown,
                    });
                }
            }
            // Asked for by a layout change alone, the window may have changed
            // since: the listing that follows says.
            Some(_) => match listed {
                None => self.list_windows(true),
                Some(info) => {
                    let mut replaced = info.clone();
                    replaced.panes = 1;
                    for window in control.follow_windows(&[replaced], false).told {
                        let _ = self.topology.send(TopologyEvent::Window(window));
                    }
                }
            },
            // The window closed meanwhile.
            None => {}
        }
    }

    fn finish(self, reason: Option<String>, lost: bool) {
        if let Some(control) = self.control.upgrade() {
            control.end_panes(&if lost {
                TerminalEvent::Lost
            } else {
                TerminalEvent::Exited { code: None }
            });
            control.terminator.terminate();
        }
        // Waiting askers learn of the end as their replies drop.
        let _ = self.topology.send(TopologyEvent::Ended { reason, lost });
    }
}

/// The screen tmux read for a pane, drawn on a fresh terminal: its rows
/// (history scrolls up as it goes), then the cursor where it was.
fn redraw(rows: &[String], cursor: Option<PaneCursor>) -> Vec<u8> {
    // The modes as tmux has them, whatever output was dropped: first all
    // off (normal screen, whole-screen scrolling, no mouse, normal keys),
    // then those the pane's program asked for.
    let mut out = b"\x1b[?1049l\x1b[r\x1b[?1l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l".to_vec();
    if let Some(c) = cursor {
        for (on, set) in [
            (c.alternate, &b"\x1b[?1049h"[..]),
            (c.keypad, b"\x1b[?1h"),
            (c.mouse_standard, b"\x1b[?1000h"),
            (c.mouse_button, b"\x1b[?1002h"),
            (c.mouse_any, b"\x1b[?1003h"),
            (c.mouse_sgr, b"\x1b[?1006h"),
        ] {
            if on {
                out.extend_from_slice(set);
            }
        }
    }
    out.extend_from_slice(b"\x1b[H\x1b[2J");
    for (i, row) in rows.iter().enumerate() {
        if i > 0 {
            out.extend_from_slice(b"\x1b[0m\r\n");
        }
        out.extend_from_slice(row.as_bytes());
    }
    out.extend_from_slice(b"\x1b[0m");
    if let Some(cursor) = cursor {
        out.extend_from_slice(
            format!(
                "\x1b[{};{}H",
                u32::from(cursor.y) + 1,
                u32::from(cursor.x) + 1
            )
            .as_bytes(),
        );
    }
    out
}

/// Moves a pane's queue to its session, one chunk at a time, turning its
/// output on again once the queue is short.
async fn forward(
    pane: Arc<Pane>,
    events: mpsc::Sender<TerminalEvent>,
    control: Weak<Control>,
    id: PaneId,
    window: WindowId,
    epoch: u64,
) {
    // The showing's first chunk is the screen its capture read: the view is
    // told right after it, once.
    let mut drawn = false;
    loop {
        let (chunk, resume, ended) = {
            let mut state = lock(&pane.state);
            // Its session closed: the stream ends with it. A later session
            // may show the pane already, and the queue is that one's: this
            // task must take nothing from it, and passes on the wake-up it
            // may have taken.
            if state.phase == Phase::Hidden || state.epoch != epoch {
                drop(state);
                pane.ready.notify_one();
                return;
            }
            let chunk = state.queue.pop_front();
            if let Some(chunk) = &chunk {
                state.bytes = state.bytes.saturating_sub(chunk.len());
            }
            // Caught up with what was kept: read the screen as tmux has it
            // now, and go on from there.
            let resume = state.behind && state.bytes < LOW;
            if resume {
                state.behind = false;
                state.phase = Phase::Capturing;
            }
            let ended = if chunk.is_none() {
                state.ended.clone()
            } else {
                None
            };
            (chunk, resume.then_some(state.life.generation), ended)
        };
        if let Some(generation) = resume
            && let Some(control) = control.upgrade()
        {
            for what in [
                PaneCommand::Continue,
                PaneCommand::Capture { history: 0, window },
            ] {
                let _ = control
                    .outgoing
                    .send(Outgoing::Pane {
                        pane: id,
                        generation,
                        what,
                    })
                    .await;
            }
        }
        if let Some(chunk) = chunk {
            if events.send(TerminalEvent::Output(chunk)).await.is_err() {
                return;
            }
            if !drawn {
                drawn = true;
                if events.send(TerminalEvent::Drawn).await.is_err() {
                    return;
                }
            }
            continue;
        }
        if let Some(ended) = ended {
            let _ = events.send(ended).await;
            return;
        }
        pane.ready.notified().await;
    }
}

/// What a showing's commands are decided for: the pane, the window it was
/// looked up in, the attach id its commands carry and the showing it is.
#[derive(Clone, Copy)]
struct Binding {
    pane: PaneId,
    window: WindowId,
    generation: u64,
    epoch: u64,
}

/// Waits until the showing's first guarded capture was answered: `true` when
/// tmux holds the pane in the window, `false` when the showing was refused,
/// ended or replaced by another one.
async fn confirmed(shared: &Pane, epoch: u64) -> bool {
    loop {
        let changed = shared.confirmed.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        {
            let state = lock(&shared.state);
            if state.ended.is_some() || state.epoch != epoch || state.phase == Phase::Hidden {
                return false;
            }
            if state.confirmed {
                return true;
            }
        }
        changed.await;
    }
}

/// Sends what is typed in a pane's session as keys to its tmux pane. Nothing
/// is sent before the pane's window is confirmed, and each chunk is a guarded
/// command: tmux sends it only while the pane is in the window, whatever
/// another client did since. The window is not used as the target instead
/// (`send-keys -t @W`): tmux would pick the window's active pane, and a window
/// with panes the bar did not account for would take the keys in another one.
async fn keys(
    mut inputs: mpsc::Receiver<TerminalInput>,
    control: Weak<Control>,
    shared: Arc<Pane>,
    bound: Binding,
) {
    while let Some(input) = inputs.recv().await {
        let (input, delivery) = input.split_delivery();
        let mut bytes = match input {
            TerminalInput::Pending(..) => unreachable!("delivery split above"),
            TerminalInput::Text(text) => text.into_bytes(),
            TerminalInput::Data(bytes) => bytes,
            TerminalInput::SecretBytes(bytes) => bytes.to_vec(),
            // Hex on a command line, like any key: the bytes are wiped once
            // encoded, and the line once written.
            TerminalInput::Secret(secret) | TerminalInput::ControlLine(secret) => {
                secret.as_bytes().to_vec()
            }
            TerminalInput::Resize(size) => {
                let Some(control) = control.upgrade() else {
                    return;
                };
                let _ = control
                    .outgoing
                    .send(Outgoing::Command(
                        TmuxCommand::Size {
                            cols: size.cols(),
                            rows: size.rows(),
                        },
                        None,
                    ))
                    .await;
                continue;
            }
        };
        // An interrupt waits for nothing: not for the pane's window to be
        // confirmed, and not for the client's shared queue.
        let nonblocking = delivery.as_ref().filter(|d| d.is_nonblocking());
        if let Some(delivery) = nonblocking {
            let ready = tokio::select! {
                biased;
                ready = confirmed(&shared, bound.epoch) => Some(ready),
                () = std::future::ready(()) => None,
            };
            match ready {
                Some(true) => {}
                Some(false) => {
                    bytes.zeroize();
                    return;
                }
                None => {
                    bytes.zeroize();
                    delivery.skip_busy();
                    continue;
                }
            }
        // The wait holds the bytes and no strong reference to the client, and
        // ends with the pane: input of a showing that ended before it was
        // confirmed is wiped, and the inputs behind it go with this task.
        } else if !confirmed(&shared, bound.epoch).await {
            bytes.zeroize();
            return;
        }
        let Some(control) = control.upgrade() else {
            bytes.zeroize();
            return;
        };
        let command = TmuxCommand::Guarded {
            window: bound.window,
            pane: bound.pane,
            attach: bound.generation,
            command: Box::new(TmuxCommand::Keys {
                pane: bound.pane,
                bytes,
            }),
        };
        match delivery {
            Some(delivery) if delivery.is_nonblocking() => {
                if let Err(full) = control
                    .outgoing
                    .try_send(Outgoing::Keys(command, delivery.clone()))
                {
                    let (mpsc::error::TrySendError::Full(Outgoing::Keys(mut command, _))
                    | mpsc::error::TrySendError::Closed(Outgoing::Keys(mut command, _))) = full
                    else {
                        unreachable!("sent keys come back as keys");
                    };
                    wipe(&mut command);
                    delivery.skip_busy();
                }
            }
            Some(delivery) => {
                let _ = control
                    .outgoing
                    .send(Outgoing::Keys(command, delivery))
                    .await;
            }
            None => {
                let _ = control
                    .outgoing
                    .send(Outgoing::Command(command, None))
                    .await;
            }
        }
    }
}

/// Wipes the keys a command holds, however deep.
fn wipe(command: &mut TmuxCommand) {
    match command {
        TmuxCommand::Keys { bytes, .. } => bytes.zeroize(),
        TmuxCommand::Guarded { command, .. } => wipe(command),
        _ => {}
    }
}

/// Closing a pane's session stops showing it; the window goes on in tmux.
/// The client detaches when no pane is shown.
struct PaneTerminator {
    id: PaneId,
    pane: Arc<Pane>,
    control: Weak<Control>,
}

impl Terminator for PaneTerminator {
    fn terminate(&self) {
        let (effects, generation) = {
            let mut state = lock(&self.pane.state);
            state.phase = Phase::Hidden;
            state.queue.clear();
            state.bytes = 0;
            state.behind = false;
            state.epoch += 1;
            let effects = transition(&mut state, Event::Detach);
            (effects, state.life.generation)
        };
        self.pane.ready.notify_one();
        self.pane.released.notify_waiters();
        self.pane.confirmed.notify_waiters();
        if let Some(control) = self.control.upgrade() {
            // Paused for the generation the detach made: a claim since makes
            // it stale, and it is dropped.
            if effects.contains(&Effect::Pause) {
                control.queue(self.id, generation, PaneCommand::Pause);
            }
            if !control.shows_any() {
                control.nothing_shown();
            }
        }
    }
}

mod attach;
pub(crate) mod herdr;
pub(crate) use attach::interruptible;
mod pane_life;
mod screen_check;

pub use attach::{
    AttachRequest, Attached, AttachedHow, CreateProgress, EndOutcome, HerdrOrigin, ScreenProof,
};

#[cfg(test)]
mod key_tests;
#[cfg(test)]
mod tests;

// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The lifecycle of a restored row as models: every ordering of up to five
//! events (four where a real session is made), run against the real parts (the
//! use case, the decoder and its watched set, the link edge rule, the feeds and
//! the relink task) with fakes only for the host, and each result checked
//! against a reference that is written from the rules and shares no code with
//! them.
//!
//! The row model has the events of a restart: the three steps of the restore of
//! the session (the key is watched and its retained history handed over, the host's
//! link is followed, the row is made), each of which a live journal line or a link
//! event can come between, the
//! link going down and coming up, the link watcher's first pass, a hook line of
//! the restored agent, a verified break of the journal, the retry of the start,
//! a pane stream that enrols, and a PTY that registers. The invariants:
//!
//! - (a) the row is stale exactly while the link is down or evidence was lost
//!   since its last good event;
//! - (b) a hook line of a verified key is never dropped without a trace: it is
//!   applied, or kept for the row that will exist, and the row ends in what the
//!   newest line that reached it says, never in an older state (the lines and
//!   the breaks of a key are one list in arrival order, whichever step of the
//!   restore each came during);
//!   An older reader's follower that keeps draining after a newer one was installed
//!   changes nothing of a row (a replaced reader's items are dropped whole);
//! - (d) the CLI, once known, is in the row and in its screen worker;
//! - (e) the row's stream is only ever the pane-bound stream that enrolled.
//!
//! The feed model has the host's side: the link, the helper, the journal stream
//! and the restore, and checks (c): one reader at most for the host.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use tauminus_agents::journal::{Decoder, Watched};
use tauminus_app::agents::{AgentSessions, LinkEdge, link_edge};
use tauminus_app::ports::{
    AgentEventSource, AgentRuntime, AgentRuntimeError, AgentStart, AgentStarted, BoxFuture,
    EventSourceError, JournalItem, JournalStream, OutputSink, OutputTap, PaneSignal, Reconciled,
    ScreenModel, SinkClosed, TerminalStream,
};
use tauminus_app::{SessionConfig, SessionManager};
use tauminus_domain::agent_launch::{AgentCli, LaunchToken};
use tauminus_domain::agent_status::{Activity, HostTime};
use tauminus_domain::{
    HostId, HostRef, LaunchPane, PaneId, RuntimeId, RuntimeInstance, SessionId, SessionKey,
    SessionMeta, TerminalSize,
};

use super::*;

fn web() -> HostRef {
    HostRef::Saved(HostId::parse("web").unwrap())
}

fn key_b() -> SessionKey {
    SessionKey::new(
        web(),
        RuntimeInstance::tmux(4242, 1_700_000_000),
        RuntimeId::parse("$91").unwrap(),
    )
}

fn token_b() -> LaunchToken {
    LaunchToken::from_bytes([91; 16])
}

fn pane_b() -> LaunchPane {
    LaunchPane {
        id: PaneId(910),
        pid: 5910,
    }
}

/// The start of agent B, which a retry finds again.
struct Fixed;

impl AgentRuntime for Fixed {
    fn start<'a>(
        &'a self,
        _: &'a AgentStart,
    ) -> BoxFuture<'a, Result<AgentStarted, AgentRuntimeError>> {
        Box::pin(async {
            Ok(AgentStarted {
                key: key_b(),
                agent: token_b(),
                conversation: None,
                pane: Some(pane_b()),
            })
        })
    }
    fn cancel<'a>(
        &'a self,
        _: &'a SessionKey,
        _: Option<AgentCli>,
        _: Option<LaunchPane>,
        _: Option<&'a LaunchToken>,
    ) -> BoxFuture<'a, Result<(), AgentRuntimeError>> {
        Box::pin(async { Ok(()) })
    }
    fn reconcile_one<'a>(
        &'a self,
        _: &'a HostRef,
    ) -> BoxFuture<'a, Result<Option<Reconciled>, AgentRuntimeError>> {
        Box::pin(async { Ok(None) })
    }
    fn host_removed(&self, _: &HostRef) {}
    fn locate_pane<'a>(
        &'a self,
        _: &'a SessionKey,
        _: Option<&'a LaunchToken>,
    ) -> BoxFuture<'a, Result<Option<LaunchPane>, AgentRuntimeError>> {
        Box::pin(async { Ok(None) })
    }
}

/// A screen model that remembers the agent each tap was last told.
#[derive(Default)]
struct Screens {
    taps: Mutex<Vec<Arc<Tap>>>,
}

struct Tap {
    agent: Mutex<String>,
}

impl OutputTap for Tap {
    fn output(&self, _: &[u8]) {}
    fn resize(&self, _: TerminalSize) {}
    fn end(&self) {}
    fn set_agent(&self, agent: &str) {
        agent.clone_into(&mut self.agent.lock().unwrap());
    }
}

impl ScreenModel for Screens {
    fn watch(
        &self,
        _: &HostRef,
        agent: &str,
        _: TerminalSize,
        _: tokio::sync::mpsc::Sender<PaneSignal>,
    ) -> Arc<dyn OutputTap> {
        let tap = Arc::new(Tap {
            agent: Mutex::new(agent.to_owned()),
        });
        self.taps.lock().unwrap().push(Arc::clone(&tap));
        tap
    }
}

struct Quiet;

impl OutputSink for Quiet {
    fn send_output(&self, _: Vec<u8>) -> Result<(), SinkClosed> {
        Ok(())
    }
    fn send_exit(&self, _: Option<u32>) {}
}

struct Nothing;

impl tauminus_app::ports::Terminator for Nothing {
    fn terminate(&self) {}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ev {
    /// The first step of a restore: the key is watched and what the reader kept for
    /// it goes to the use case's queue for the key.
    Register,
    /// The second: the host's link is followed, which is awaited.
    Track,
    /// The third: the row is made, with the queue applied in order.
    Insert,
    /// The follower takes what the reader decoded since the last time and gives it to
    /// the use case, in order: until it does, a line or a restart the reader passed
    /// is not yet anywhere the row can see it.
    Deliver,
    LinkDown,
    LinkUp,
    WatcherRuns,
    /// A hook line of B that says it waits for a permission.
    BPerm,
    /// A hook line of B that says it works.
    BWork,
    Break,
    /// The host's reader is replaced by a new one (the host was deleted and saved
    /// again, or the reader ended and was made anew): a new decoder, with an epoch
    /// of its own, that opens at a break and reads on from far ahead.
    ReplaceReader,
    /// The follower that the replaced reader had keeps draining what was buffered: a
    /// gap, a caught-up mark, a line and a restart, all of the older reader.
    OldDrains,
    /// The host is removed while its reader waits for data: the reader's task is
    /// aborted, and the follower's end runs.
    RemoveHost,
    StartRetry,
    PaneEnrols,
    PtyRegisters,
}

const CORE: [Ev; 9] = [
    Ev::Register,
    Ev::Track,
    Ev::Insert,
    Ev::Deliver,
    Ev::BPerm,
    Ev::BWork,
    Ev::Break,
    Ev::ReplaceReader,
    Ev::RemoveHost,
];

/// The followers of a host against its rows: a replaced reader's follower keeps
/// draining, and a removed host's follower ends.
const FOLLOWERS: [Ev; 8] = [
    Ev::Register,
    Ev::Track,
    Ev::Insert,
    Ev::Deliver,
    Ev::BPerm,
    Ev::ReplaceReader,
    Ev::OldDrains,
    Ev::RemoveHost,
];

/// The link and the watcher against the journal.
const LINK: [Ev; 8] = [
    Ev::Register,
    Ev::Track,
    Ev::Insert,
    Ev::LinkDown,
    Ev::LinkUp,
    Ev::WatcherRuns,
    Ev::BPerm,
    Ev::Break,
];

const WITH_SESSIONS: [Ev; 9] = [
    Ev::Register,
    Ev::Track,
    Ev::Insert,
    Ev::Deliver,
    Ev::BPerm,
    Ev::Break,
    Ev::StartRetry,
    Ev::PaneEnrols,
    Ev::PtyRegisters,
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tok {
    /// A line, whether it says the agent waits, and the restarts the reader had
    /// passed when it decoded it.
    Line { waiting: bool, after: u64 },
    /// The follower ended: what the row may have missed.
    Gap,
    /// The restart that is number `.0`.
    Break(u64),
}

/// What the rules say the row is, written from the rules and not from the code.
#[derive(Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "one flag for each fact the rules keep about the link and the evidence"
)]
struct Reference {
    down: bool,
    /// The book's idea of the link: set by a restore and by the watcher.
    lost: bool,
    /// The watcher is registered, and what its last pass saw.
    #[expect(
        clippy::option_option,
        reason = "not registered, registered and not run, or what its last pass saw"
    )]
    watcher: Option<Option<bool>>,
    /// The first step of a restore is done, and the second, and the row exists.
    registered: bool,
    tracked: bool,
    restored: bool,
    cli: Option<AgentCli>,
    applied: bool,
    /// What the newest line applied says: the agent waits.
    waiting: bool,
    stale_evidence: bool,
    /// What the reader decoded of B before B was watched: kept, in order.
    kept: Vec<Tok>,
    /// What the use case holds for B before its row exists, in order.
    held: Vec<Tok>,
    /// What the reader decoded after B was watched and the follower has not given
    /// to the use case yet.
    queue: Vec<Tok>,
    /// The restarts the reader has passed.
    restarts: u64,
    /// Whether the current reader's follower is the host's current one, and so
    /// whether rows say hooks are read: false from a removal until a reader is
    /// replaced.
    hooks: bool,
    /// Every restart that reached the row, and the restarts every line that
    /// reached it was decoded after: the row is behind a restart exactly when no
    /// line decoded after it has reached the row.
    received_breaks: Vec<u64>,
    received_lines: Vec<u64>,
    enrolled: Option<SessionId>,
    taps: usize,
}

impl Reference {
    /// A line reaches the row.
    fn line(&mut self, waiting: bool, after: u64) {
        self.applied = true;
        self.waiting = waiting;
        self.received_lines.push(after);
        if !self.lost {
            self.stale_evidence = false;
        }
    }

    /// Whether a restart reached the row that no line decoded after it has.
    fn behind_a_restart(&self) -> bool {
        self.received_breaks
            .iter()
            .any(|restart| !self.received_lines.iter().any(|after| after >= restart))
    }

    /// The queue the follower delivers, in order.
    fn deliver(&mut self) {
        // The follower that was removed with its host delivers nothing.
        if !self.hooks {
            self.queue.clear();
            return;
        }
        for token in std::mem::take(&mut self.queue) {
            match token {
                Tok::Line { waiting, after } if self.restored => self.line(waiting, after),
                Tok::Line { .. } => self.held.push(token),
                Tok::Break(restart) if self.restored => self.received_breaks.push(restart),
                // A restart is kept for the launches that have something held.
                Tok::Break(_) if !self.held.is_empty() => self.held.push(token),
                Tok::Break(_) | Tok::Gap => {}
            }
        }
    }

    fn edge(&mut self, edge: LinkEdge) {
        match edge {
            LinkEdge::Lost => {
                self.lost = true;
                if self.restored {
                    self.stale_evidence = true;
                }
            }
            LinkEdge::Regained => self.lost = false,
            LinkEdge::None => {}
        }
    }
}

struct Run {
    manager: Arc<SessionManager>,
    sessions: Arc<AgentSessions>,
    state: AgentsState,
    screens: Arc<Screens>,
    decoder: Decoder,
    seq: u64,
    generation: u64,
    open: Vec<SessionId>,
    /// What the reader decoded and the follower has not delivered.
    queue: Vec<JournalItem>,
    /// The follower of the current reader, and the one it replaced.
    follower: u64,
    old_follower: Option<u64>,
    reference: Reference,
}

fn feed(decoder: &mut Decoder, text: &str) -> Vec<JournalItem> {
    let mut out = Vec::new();
    decoder.feed(text.as_bytes(), &mut out);
    out
}

impl Run {
    fn new(manager: &Arc<SessionManager>) -> Self {
        let sessions = Arc::new(AgentSessions::new(
            Arc::new(Fixed),
            Arc::clone(manager),
            || HostTime(1_700_000_000_000),
        ));
        let screens = Arc::new(Screens::default());
        let watched = Watched::default();
        let state = AgentsState::new(
            Arc::clone(&sessions),
            Arc::clone(&screens) as Arc<dyn ScreenModel>,
            Sources {
                process: None,
                process_every: PROCESS_EVERY,
                helper: Arc::new(NoHelperKnown),
                journal: None,
                journal_retry: JOURNAL_RETRY,
                watched: watched.clone(),
            },
        );
        let follower = sessions.install_follower(&web());
        let mut decoder = Decoder::new(web(), watched, None);
        feed(&mut decoder, "{\"start\":\"continue\"}\n");
        feed(&mut decoder, "{\"generation\":1,\"created_ms\":1}\n");
        Self {
            manager: Arc::clone(manager),
            sessions,
            state,
            screens,
            decoder,
            seq: 0,
            generation: 1,
            open: Vec::new(),
            queue: Vec::new(),
            follower,
            old_follower: None,
            reference: Reference {
                hooks: true,
                ..Reference::default()
            },
        }
    }

    fn launch() -> tauminus_app::PaneLaunch {
        tauminus_app::PaneLaunch {
            server: key_b(),
            agent: token_b(),
            pane: pane_b(),
        }
    }

    /// A session of the manager flagged as an agent's, not yet anyone's.
    fn session(
        &mut self,
        handle: Option<&tauminus_app::agents::StreamHandle>,
        sink: impl OutputSink,
    ) -> SessionId {
        let _ = handle;
        let (_to_app, from_host) = tokio::sync::mpsc::channel(8);
        let (input, _input) = tokio::sync::mpsc::channel(8);
        let session = self.manager.attach(
            self.manager.reserve().unwrap(),
            TerminalStream {
                input,
                events: from_host,
                terminator: Box::new(Nothing),
            },
            sink,
            SessionMeta {
                agent: true,
                ..SessionMeta::local()
            },
        );
        self.open.push(session);
        session
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one arm for each event of the model, each with its reference"
    )]
    async fn apply(&mut self, event: Ev, cli: Option<AgentCli>) {
        let launch = Self::launch();
        match event {
            Ev::Register => {
                assert!(
                    self.state
                        .verify(&key_b(), Some(&token_b()), std::slice::from_ref(&launch)),
                    "the identity of B is verified"
                );
                let reference = &mut self.reference;
                reference.registered = true;
                // What the reader kept goes to the front of the use case's queue.
                let kept = std::mem::take(&mut reference.kept);
                if reference.restored {
                    for token in kept {
                        match token {
                            Tok::Line { waiting, after } => reference.line(waiting, after),
                            Tok::Break(restart) => reference.received_breaks.push(restart),
                            Tok::Gap => reference.stale_evidence = true,
                        }
                    }
                } else {
                    reference.held.extend(kept);
                }
            }
            Ev::Deliver => {
                for item in std::mem::take(&mut self.queue) {
                    self.sessions.journal_from(&web(), self.follower, item);
                }
                self.reference.deliver();
            }
            Ev::Track => {
                if self.reference.registered && self.reference.watcher.is_none() {
                    self.reference.watcher = Some(None);
                    self.reference.tracked = true;
                }
            }
            Ev::Insert => {
                if !self.reference.tracked || self.reference.restored {
                    return;
                }
                let down = self.reference.down;
                self.state
                    .adopt(&key_b(), Some(&token_b()), &[launch], cli, down);
                let reference = &mut self.reference;
                reference.restored = true;
                reference.cli = cli;
                // The row is stale at once; the host is marked by the watcher.
                if down {
                    reference.stale_evidence = true;
                }
                // The queue of the key, in arrival order: what the reader kept, then
                // what came after the key was watched.
                for token in std::mem::take(&mut reference.held) {
                    match token {
                        Tok::Line { waiting, after } => reference.line(waiting, after),
                        Tok::Break(restart) => reference.received_breaks.push(restart),
                        Tok::Gap => reference.stale_evidence = true,
                    }
                }
            }
            Ev::LinkDown | Ev::LinkUp => {
                let lost = event == Ev::LinkDown;
                self.reference.down = lost;
                self.watcher_pass();
            }
            Ev::WatcherRuns => {
                if let Some(None) = self.reference.watcher {
                    self.watcher_pass();
                }
            }
            Ev::BPerm | Ev::BWork => {
                let waiting = event == Ev::BPerm;
                self.seq += 1;
                let name = if waiting {
                    "PermissionRequest"
                } else {
                    "UserPromptSubmit"
                };
                let line = format!(
                    "{{\"agent\":\"{}\",\"seq\":{},\"ms\":5,\"event\":\"{name}\"}}\n",
                    token_b(),
                    self.seq
                );
                let items = feed(&mut self.decoder, &line);
                self.queue.extend(items);
                let reference = &mut self.reference;
                let token = Tok::Line {
                    waiting,
                    after: reference.restarts,
                };
                if reference.registered {
                    reference.queue.push(token);
                } else {
                    reference.kept.push(token);
                }
            }
            Ev::Break | Ev::ReplaceReader => {
                if event == Ev::ReplaceReader {
                    self.old_follower = Some(self.follower);
                    self.follower = self.sessions.install_follower(&web());
                    self.reference.hooks = true;
                    self.decoder = Decoder::new(web(), self.state.sources.watched.clone(), None)
                        .open_is_a_break();
                }
                // The journal may have rotated: the next line is far ahead.
                self.seq += 2000;
                self.generation += 1;
                let text = format!(
                    "{{\"start\":\"restart\"}}\n{{\"generation\":{},\"created_ms\":2}}\n",
                    self.generation
                );
                let items = feed(&mut self.decoder, &text);
                self.queue.extend(items);
                let reference = &mut self.reference;
                reference.restarts += 1;
                let restart = reference.restarts;
                // The reader marks the restart in what it kept for a key that has
                // events kept, and passes it on to the follower whatever the keys.
                if !reference.registered && matches!(reference.kept.last(), Some(Tok::Line { .. }))
                {
                    reference.kept.push(Tok::Break(restart));
                }
                reference.queue.push(Tok::Break(restart));
            }
            Ev::RemoveHost => {
                self.sessions.journal_ended(&web(), self.follower);
                let reference = &mut self.reference;
                if reference.hooks {
                    reference.hooks = false;
                    if reference.restored {
                        reference.stale_evidence = true;
                    } else if !reference.held.is_empty() {
                        reference.held.push(Tok::Gap);
                    }
                }
            }
            Ev::OldDrains => {
                // What the replaced follower delivers is dropped whole: no reference
                // of the row changes.
                if let Some(old) = self.old_follower {
                    for item in [
                        JournalItem::Gap {
                            agent: token_b(),
                            last: 1,
                            next: 9,
                        },
                        JournalItem::CaughtUp {
                            position: tauminus_domain::agent_journal::Position {
                                generation: 1,
                                offset: 1,
                            },
                        },
                        JournalItem::Evidence {
                            agent: token_b(),
                            evidence: tauminus_domain::agent_status::Evidence::Hook(
                                tauminus_domain::agent_status::Stamp {
                                    seq: 1,
                                    at: HostTime(1),
                                },
                                tauminus_domain::agent_status::HookReport::Working,
                            ),
                            position: tauminus_domain::agent_journal::Position {
                                generation: 1,
                                offset: 1,
                            },
                            restart: 1 << 32,
                        },
                        JournalItem::Restarted { restart: 1 << 32 },
                    ] {
                        self.sessions.journal_from(&web(), old, item);
                    }
                }
            }
            Ev::StartRetry => {
                if !self.reference.restored {
                    return;
                }
                let started = self
                    .sessions
                    .start(StartRequest {
                        host: web(),
                        cli: AgentCli::ClaudeCode,
                        args: Vec::new(),
                        project: None,
                        folder: None,
                        executable: None,
                    })
                    .await
                    .unwrap();
                assert_eq!(started, key_b());
                self.reference.cli = self.reference.cli.or(Some(AgentCli::ClaudeCode));
            }
            Ev::PaneEnrols => {
                if !self.reference.restored {
                    return;
                }
                let (sink, handle) = self.sessions.sink(Quiet);
                let session = self.session(Some(&handle), sink);
                handle.set(session).unwrap();
                let slot = self.sessions.reserve(&key_b()).unwrap();
                self.sessions
                    .stream_started_replaying(
                        slot,
                        session,
                        &handle,
                        &*self.screens,
                        TerminalSize::new(100, 30).unwrap(),
                        None,
                    )
                    .unwrap();
                self.reference.enrolled = Some(session);
                self.reference.taps += 1;
            }
            Ev::PtyRegisters => {
                let session = self.session(None, Quiet);
                release_pty(&self.manager, session);
            }
        }
    }

    /// One pass of the link watcher, as the real task decides it.
    fn watcher_pass(&mut self) {
        let Some(known) = self.reference.watcher else {
            return;
        };
        let lost = self.reference.down;
        let edge = link_edge(known, lost);
        match edge {
            LinkEdge::Lost => self.sessions.link_lost(&web()),
            LinkEdge::Regained => self.sessions.link_regained(&web()),
            LinkEdge::None => {}
        }
        self.reference.watcher = Some(Some(lost));
        // The reference's own reading of the same rule: a pass acts on a change,
        // and the first pass sets the state from the level.
        let reference_edge = match (known, lost) {
            (Some(was), now) if was == now => LinkEdge::None,
            (_, true) => LinkEdge::Lost,
            (_, false) => LinkEdge::Regained,
        };
        assert_eq!(edge, reference_edge, "the link edge rule");
        self.reference.edge(reference_edge);
    }

    fn check(&self, cli: Option<AgentCli>) -> Result<(), String> {
        let reference = &self.reference;
        let rows = self.sessions.rows();
        if !reference.restored {
            return if rows.is_empty() {
                Ok(())
            } else {
                Err(format!("rows without a restore: {rows:?}"))
            };
        }
        let [row] = rows.as_slice() else {
            return Err(format!("one row expected: {rows:?}"));
        };
        // After a host's removal no row says hooks are read; until a reader is
        // replaced, and then they do.
        if row.tracking.hooks != reference.hooks {
            return Err(format!(
                "(f) the row says hooks are read: {}, the rules say {}",
                row.tracking.hooks, reference.hooks
            ));
        }
        // (a) stale exactly while the link is down or evidence was lost.
        let stale = reference.lost || reference.stale_evidence || reference.behind_a_restart();
        if row.state.is_stale() != stale {
            return Err(format!(
                "(a) stale is {} and the rules say {stale}",
                row.state.is_stale()
            ));
        }
        if reference.down && !row.state.is_stale() {
            return Err("(a) fresh while the link is down".into());
        }
        // (b) every line of the verified key reached the row.
        // (b) and the order: the row says what the newest line says.
        let expected = match (reference.applied, reference.waiting) {
            (false, _) => Activity::Unknown,
            (true, true) => Activity::NeedsInput,
            (true, false) => Activity::Working,
        };
        if row.state.activity() != expected {
            return Err(format!(
                "(b) activity is {:?} and the rules say {expected:?}",
                row.state.activity()
            ));
        }
        // (d) the CLI, once known, in the row and in the worker.
        if row.cli != reference.cli {
            return Err(format!(
                "(d) cli {:?}, expected {:?}",
                row.cli, reference.cli
            ));
        }
        let _ = cli;
        let taps = self.screens.taps.lock().unwrap();
        if taps.len() != reference.taps {
            return Err(format!(
                "(e) {} taps for {} enrolments",
                taps.len(),
                reference.taps
            ));
        }
        if let Some(tap) = taps.last() {
            let agent = tap.agent.lock().unwrap();
            let want = reference.cli.map_or("unknown", AgentCli::id);
            if *agent != want {
                return Err(format!("(d) the worker has {agent:?}, the row {want:?}"));
            }
        }
        // (e) the stream is the one that enrolled, and no PTY ever is.
        if row.attached != reference.enrolled {
            return Err(format!(
                "(e) attached {:?}, enrolled {:?}",
                row.attached, reference.enrolled
            ));
        }
        Ok(())
    }

    async fn finish(&mut self) {
        for session in self.open.drain(..) {
            let _ = self.manager.close_and_wait(session).await;
        }
    }
}

/// Every sequence of `events` of length 1 to `depth`, run and checked.
fn explore(events: &[Ev], depth: usize, cli: Option<AgentCli>) -> usize {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let manager = Arc::new(SessionManager::new(SessionConfig::default()));
    let mut count = 0;
    runtime.block_on(async {
        for length in 1..=depth {
            let total = events.len().pow(u32::try_from(length).unwrap());
            for n in 0..total {
                let mut rest = n;
                let sequence: Vec<Ev> = (0..length)
                    .map(|_| {
                        let event = events[rest % events.len()];
                        rest /= events.len();
                        event
                    })
                    .collect();
                let mut run = Run::new(&manager);
                for event in &sequence {
                    run.apply(*event, cli).await;
                }
                // A restore that stopped part way makes no row.
                let early = if run.reference.restored {
                    Ok(())
                } else {
                    run.check(cli)
                };
                // Then the restore is finished, whatever step it stopped at, and
                // the watcher's first pass (a task that runs soon after it is
                // registered) has run: the checks are of that state, whatever
                // happened between the steps.
                for event in [
                    Ev::Register,
                    Ev::Track,
                    Ev::Insert,
                    Ev::Deliver,
                    Ev::WatcherRuns,
                ] {
                    run.apply(event, cli).await;
                }
                let verdict = early.and_then(|()| run.check(cli));
                run.finish().await;
                if let Err(why) = verdict {
                    panic!("{sequence:?} with cli {cli:?}: {why}");
                }
                count += 1;
            }
        }
    });
    count
}

#[test]
fn every_ordering_of_the_restore_the_link_and_the_journal_keeps_the_rules() {
    let mut count = 0;
    // The CLI does not matter to what the journal and the link do to a row.
    count += explore(&CORE, 5, None);
    count += explore(&LINK, 5, None);
    count += explore(&FOLLOWERS, 5, None);
    assert!(count > 90_000, "{count}");
}

#[test]
fn every_ordering_with_a_start_retry_a_pane_stream_and_a_pty_keeps_the_rules() {
    let mut count = 0;
    for cli in [None, Some(AgentCli::Codex)] {
        count += explore(&WITH_SESSIONS, 4, cli);
    }
    assert!(count > 10_000, "{count}");
}

// The feeds of a host: one reader at most, started when the link is usable and a
// helper is verified, and found again after every rise.

/// A journal source that counts the streams that are open at once, which die with
/// the link.
struct Streams {
    link_up: AtomicBool,
    live: AtomicUsize,
    peak: AtomicUsize,
    opens: AtomicUsize,
    close: tokio::sync::Notify,
}

struct Stream {
    streams: Arc<Streams>,
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.streams.live.fetch_sub(1, Ordering::SeqCst);
    }
}

impl JournalStream for Stream {
    fn next(&mut self) -> BoxFuture<'_, Result<Option<Vec<u8>>, EventSourceError>> {
        Box::pin(async move {
            self.streams.close.notified().await;
            Ok(None)
        })
    }
}

struct Source(Arc<Streams>);

impl AgentEventSource for Source {
    fn open<'a>(
        &'a self,
        _: &'a HostRef,
        _: Option<tauminus_domain::agent_journal::Position>,
    ) -> BoxFuture<'a, Result<Box<dyn JournalStream>, EventSourceError>> {
        let streams = &self.0;
        if !streams.link_up.load(Ordering::SeqCst) {
            return Box::pin(async { Err(EventSourceError::NotConnected) });
        }
        streams.opens.fetch_add(1, Ordering::SeqCst);
        let live = streams.live.fetch_add(1, Ordering::SeqCst) + 1;
        streams.peak.fetch_max(live, Ordering::SeqCst);
        let stream = Stream {
            streams: Arc::clone(streams),
        };
        Box::pin(async move { Ok(Box::new(stream) as Box<dyn JournalStream>) })
    }
}

/// A locator whose probe takes 100 ms and whose answer is the helper being there
/// on the connection the probe began on: a connection that dies under the probe
/// finds nothing.
struct Locator {
    helper: AtomicBool,
    link_up: Arc<AtomicBool>,
    /// Counts the connections that came up.
    epoch: AtomicUsize,
    last_probe_epoch: AtomicUsize,
    last_saw_helper: AtomicBool,
}

impl HelperLocator for Locator {
    fn path<'a>(&'a self, _: &'a HostRef) -> BoxFuture<'a, Option<String>> {
        let began = self.epoch.load(Ordering::SeqCst);
        Box::pin(async move {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            let found = self.helper.load(Ordering::SeqCst)
                && self.link_up.load(Ordering::SeqCst)
                && self.epoch.load(Ordering::SeqCst) == began;
            self.last_probe_epoch.store(began, Ordering::SeqCst);
            self.last_saw_helper.store(found, Ordering::SeqCst);
            found.then(|| "/home/me/guard".to_owned())
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fe {
    LinkUp,
    LinkDown,
    /// The link drops and comes back at once: the watch sees one change.
    Flap,
    HelperAppears,
    StreamEnds,
    Restore,
}

const FEEDS: [Fe; 6] = [
    Fe::LinkUp,
    Fe::LinkDown,
    Fe::Flap,
    Fe::HelperAppears,
    Fe::StreamEnds,
    Fe::Restore,
];

async fn settle(by: std::time::Duration) {
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    tokio::time::advance(by).await;
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "one run: the host's parts, the events, and the checks"
)]
async fn feeds_run(sequence: &[Fe]) -> Result<(), String> {
    use tauminus_app::host_links::{IncompleteState, LinkStatus};
    let sessions = Arc::new(AgentSessions::new(
        Arc::new(Fixed),
        Arc::new(SessionManager::new(SessionConfig::default())),
        || HostTime(1),
    ));
    let streams = Arc::new(Streams {
        link_up: AtomicBool::new(false),
        live: AtomicUsize::new(0),
        peak: AtomicUsize::new(0),
        opens: AtomicUsize::new(0),
        close: tokio::sync::Notify::new(),
    });
    let locator = Arc::new(Locator {
        helper: AtomicBool::new(false),
        link_up: Arc::new(AtomicBool::new(false)),
        epoch: AtomicUsize::new(0),
        last_probe_epoch: AtomicUsize::new(usize::MAX),
        last_saw_helper: AtomicBool::new(false),
    });
    let sources = Arc::new(Sources {
        process: None,
        process_every: PROCESS_EVERY,
        helper: Arc::clone(&locator) as Arc<dyn HelperLocator>,
        journal: Some(Arc::new(Source(Arc::clone(&streams)))),
        journal_retry: JOURNAL_RETRY,
        watched: Watched::default(),
    });
    let feeds: Arc<Mutex<std::collections::HashMap<HostId, Feeds>>> = Arc::default();
    let (link, status) = tokio::sync::watch::channel(LinkStatus::Connecting);
    let mut relink = None;
    let mut restored = false;
    let mut tasks = Vec::new();
    for event in sequence {
        match event {
            Fe::Flap => {
                // Down, then up on a new connection, with nothing between.
                streams.close.notify_waiters();
                locator.epoch.fetch_add(1, Ordering::SeqCst);
                streams.link_up.store(true, Ordering::SeqCst);
                locator.link_up.store(true, Ordering::SeqCst);
                link.send_replace(LinkStatus::Reconnecting {
                    attempt: 1,
                    retry_at_ms: 0,
                    reason: "the link stopped answering".into(),
                    class: tauminus_domain::ConnectionErrorClass::Timeout,
                });
                link.send_replace(LinkStatus::StateUnavailable(IncompleteState {
                    reason: "state is being read".into(),
                    tmux: None,
                }));
            }
            Fe::LinkUp | Fe::LinkDown => {
                let up = *event == Fe::LinkUp;
                if up && !streams.link_up.load(Ordering::SeqCst) {
                    locator.epoch.fetch_add(1, Ordering::SeqCst);
                }
                streams.link_up.store(up, Ordering::SeqCst);
                locator.link_up.store(up, Ordering::SeqCst);
                link.send_replace(if up {
                    LinkStatus::StateUnavailable(IncompleteState {
                        reason: "state is being read".into(),
                        tmux: None,
                    })
                } else {
                    LinkStatus::Reconnecting {
                        attempt: 1,
                        retry_at_ms: 0,
                        reason: "the link stopped answering".into(),
                        class: tauminus_domain::ConnectionErrorClass::Timeout,
                    }
                });
                if !up {
                    // A stream dies with its link.
                    streams.close.notify_waiters();
                }
            }
            Fe::HelperAppears => locator.helper.store(true, Ordering::SeqCst),
            Fe::StreamEnds => streams.close.notify_waiters(),
            Fe::Restore => {
                if relink.is_none() {
                    relink = Some(spawn_relink(
                        Arc::clone(&sessions),
                        Arc::clone(&sources),
                        Arc::clone(&feeds),
                        web(),
                        status.clone(),
                    ));
                }
                restored = true;
                let (sessions, sources, feeds, status) = (
                    Arc::clone(&sessions),
                    Arc::clone(&sources),
                    Arc::clone(&feeds),
                    status.clone(),
                );
                tasks.push(tokio::spawn(async move {
                    drive_feeds(&sessions, &sources, &feeds, &web(), status).await;
                }));
            }
        }
        settle(std::time::Duration::from_millis(10)).await;
    }
    // Chained probes (each 100 ms) and the waits between streams (5 s) all run.
    for _ in 0..16 {
        settle(std::time::Duration::from_secs(5)).await;
    }
    let usable = streams.link_up.load(Ordering::SeqCst);
    let live = streams.live.load(Ordering::SeqCst);
    let result = (|| {
        // (c) at most one reader at any time, one feed entry for the host.
        let peak = streams.peak.load(Ordering::SeqCst);
        if peak > 1 {
            return Err(format!("(c) {peak} streams were open at once"));
        }
        if feeds.lock().unwrap().len() > 1 {
            return Err("(c) more than one feed entry".into());
        }
        // A reader is running when the link is usable and the last probe found the
        // helper; with the link down no stream is open.
        if !usable && live != 0 {
            return Err(format!("{live} streams are open with the link down"));
        }
        // Every connection that came up while the feeds were followed was probed.
        if restored
            && usable
            && locator.last_probe_epoch.load(Ordering::SeqCst)
                != locator.epoch.load(Ordering::SeqCst)
        {
            return Err("(c) the connection that is up was never probed".into());
        }
        let probed_helper = locator.last_saw_helper.load(Ordering::SeqCst);
        if restored && usable && probed_helper && live != 1 {
            return Err(format!(
                "no reader though the link is up and the last probe found the helper (live {live})"
            ));
        }
        Ok(())
    })();
    for task in tasks {
        task.abort();
    }
    if let Some(relink) = relink {
        relink.abort();
    }
    for feed in feeds.lock().unwrap().values() {
        for task in [&feed.process, &feed.journal].into_iter().flatten() {
            task.abort();
        }
    }
    result
}

#[test]
fn every_ordering_of_the_link_the_helper_and_the_stream_keeps_one_reader() {
    let mut count = 0;
    for length in 1..=5_u32 {
        for n in 0..FEEDS.len().pow(length) {
            let mut rest = n;
            let sequence: Vec<Fe> = (0..length)
                .map(|_| {
                    let event = FEEDS[rest % FEEDS.len()];
                    rest /= FEEDS.len();
                    event
                })
                .collect();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .start_paused(true)
                .build()
                .unwrap();
            if let Err(why) = runtime.block_on(feeds_run(&sequence)) {
                panic!("{sequence:?}: {why}");
            }
            count += 1;
        }
    }
    assert_eq!(count, 6 + 36 + 216 + 1296 + 7776);
}

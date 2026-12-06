// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The reader of a host's hook journal (ADR 0037, "One journal per host").
//!
//! `tauminus-guard journal` streams the journal over one exec channel per
//! host (D47). The [`Decoder`] turns those bytes into [`JournalItem`]s:
//!
//! - It tracks the position from the header lines and the line lengths, so
//!   a reconnect continues after the last complete line.
//! - A truncated last line waits until it is complete; after a reconnect it
//!   is read again from the stored offset.
//! - A line over 4 KiB, one that does not parse, or one of an agent this
//!   device does not watch is dropped and counted.
//! - A number not above the agent's last is a repeat and is dropped; a
//!   number that skips is lost evidence, passed on as a gap.
//! - A number the helper could not have written is dropped, counted and never
//!   stored: a first line above `MAX_FIRST_SEQ` or a jump of more than
//!   `MAX_SEQ_JUMP` above the last (`tauminus_domain::agent_status`). The
//!   helper numbers each launch from 1, and the launch key is in the
//!   environment of every program the agent starts, so a forged `u64::MAX`
//!   would otherwise turn every later real line into a repeat.
//!
//! What this journal says is advisory. A line is authenticated only by the
//! launch key, which any program that runs as the agent's user can read and
//! write a line with, so hook status is the agent's own word until a source
//! the agent cannot write exists (ADR 0038). It shows a row; it must not by
//! itself unlock an unattended send.
//!
//! [`JournalReader::read`] runs one stream into a channel bounded at
//! [`EVIDENCE_CAPACITY`]. It reads the next bytes only once the items of the
//! last ones are sent, so a full channel holds back the reader and the exec
//! channel, never a hook on the host, which only appends to a file.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use serde::Deserialize;
use tauminus_app::ports::{AgentEventSource, EventSourceError, JournalItem, Replay};
use tauminus_domain::HostRef;
use tauminus_domain::agent_journal::{
    CAUGHT_UP, EVIDENCE_CAPACITY, MAX_LINE, Position, START_CONTINUE, START_RESTART,
};
use tauminus_domain::agent_launch::LaunchToken;
use tauminus_domain::agent_status::{
    Evidence, HookReport, HostTime, InputKind, Outcome, Stamp, hook_seq_in_bounds,
};
use tokio::sync::mpsc;

/// The bounded channel between a reader and its consumer.
#[must_use]
pub fn journal_channel() -> (mpsc::Sender<JournalItem>, mpsc::Receiver<JournalItem>) {
    mpsc::channel(EVIDENCE_CAPACITY)
}

/// The most hook events kept for one launch key that is not watched yet, and the
/// most kept for one host. A key that is watched later gets what is kept for it,
/// so an agent restored after the reader passed its events does not wait for
/// another to arrive. There is no age limit: the caps bound the memory, and an
/// agent blocked at a prompt for an hour is still blocked when it is restored.
pub const KEPT_PER_KEY: usize = 64;
pub const KEPT_PER_HOST: usize = 512;

/// The agent keys this device watches, and the hook events the reader passed for
/// keys it did not watch, kept per host and key within [`KEPT_PER_KEY`] events
/// for a key and [`KEPT_PER_HOST`] for a host. Over the host's cap, the oldest
/// event of the key with the most events goes first, so agents that write a lot
/// cannot push out the one that is blocked. The launcher adds a key before the
/// agent starts, so its first event is never unknown; a key verified after a
/// restart is added with [`Watched::watch_and_take`], which gives back what the
/// reader saw of it on that host, in order, with a [`Replay::Restarted`] at each
/// verified restart of the journal in between, and the same lock decides for each
/// line whether it is watched or kept, so no line falls between the two. An event
/// for a key that is never watched is never accepted into a row: it only waits
/// here.
#[derive(Debug, Clone, Default)]
pub struct Watched(Arc<Mutex<WatchState>>);

#[derive(Debug, Default)]
struct WatchState {
    keys: HashSet<LaunchToken>,
    kept: HashMap<(HostRef, LaunchToken), Kept>,
    /// Counts the keys that began to be kept, so a tie is broken by age.
    began: u64,
    /// Per host, how many readers (decoders) were made: never reset while the app
    /// runs, so no two readers of a host share an epoch.
    epochs: HashMap<HostRef, u64>,
}

#[derive(Debug)]
struct Kept {
    items: std::collections::VecDeque<Replay>,
    /// When the key began to be kept: the order among keys of one size.
    since: u64,
    /// An event of the key was dropped to a cap.
    lost: bool,
}

impl Kept {
    fn push(&mut self, item: Replay) {
        if self.items.len() >= KEPT_PER_KEY {
            self.items.pop_front();
            self.lost = true;
        }
        self.items.push_back(item);
    }
}

impl WatchState {
    /// Brings `host` within [`KEPT_PER_HOST`]: the oldest event of the key with
    /// the most events goes, and the key says it lost one. O(keys of the host)
    /// per event dropped.
    fn trim(&mut self, host: &HostRef) {
        loop {
            let total: usize = self
                .kept
                .iter()
                .filter(|((of, _), _)| of == host)
                .map(|(_, kept)| kept.items.len())
                .sum();
            if total <= KEPT_PER_HOST {
                return;
            }
            let Some(biggest) = self
                .kept
                .iter()
                .filter(|((of, _), _)| of == host)
                .max_by_key(|(_, kept)| (kept.items.len(), std::cmp::Reverse(kept.since)))
                .map(|(key, _)| key.clone())
            else {
                return;
            };
            if let Some(kept) = self.kept.get_mut(&biggest) {
                kept.items.pop_front();
                kept.lost = true;
                if kept.items.is_empty() {
                    self.kept.remove(&biggest);
                }
            }
        }
    }
}

impl Watched {
    fn state(&self) -> std::sync::MutexGuard<'_, WatchState> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn watch(&self, agent: LaunchToken) {
        self.state().keys.insert(agent);
    }

    /// Watches `agent` and returns what the reader of `host` kept for it, oldest
    /// first.
    #[must_use]
    pub fn watch_and_take(&self, host: &HostRef, agent: &LaunchToken) -> Vec<Replay> {
        let mut taken = Vec::new();
        self.watch_and_hand(host, agent, |items| taken = items);
        taken
    }

    /// As [`Self::watch_and_take`], and `hand` runs with what was kept before the
    /// lock is let go. A line of `agent` is accepted (and so passed on to the use
    /// case) only after the key is watched, and the decision for each line is made
    /// under this same lock: what `hand` does with the retained events is done
    /// before any live line of the key can reach the use case, so whatever `hand`
    /// puts in front of the use case's own queue for the key is ahead of every live
    /// line. `hand` must not wait, and must not take this lock.
    pub fn watch_and_hand(
        &self,
        host: &HostRef,
        agent: &LaunchToken,
        hand: impl FnOnce(Vec<Replay>),
    ) {
        let mut state = self.state();
        state.keys.insert(agent.clone());
        let mut taken = Vec::new();
        if let Some(kept) = state.kept.remove(&(host.clone(), agent.clone())) {
            taken.reserve(kept.items.len() + 1);
            if kept.lost {
                taken.push(Replay::Gap);
            }
            taken.extend(kept.items);
        }
        hand(taken);
    }

    /// The epoch of a new reader of `host`: one more than the last, so the restarts
    /// of one reader are never confused with those of another that replaced it
    /// (a host deleted and saved again, a reader that ended and was made anew). A
    /// row keeps what it applied across readers, and compares it with the identity
    /// of each restart. Saturates at `u32::MAX`, which no run reaches.
    #[must_use]
    pub fn next_epoch(&self, host: &HostRef) -> u64 {
        let mut state = self.state();
        let epoch = state.epochs.entry(host.clone()).or_default();
        *epoch = epoch.saturating_add(1).min(u64::from(u32::MAX));
        *epoch
    }

    pub fn forget(&self, agent: &LaunchToken) {
        let mut state = self.state();
        state.keys.remove(agent);
        state.kept.retain(|(_, key), _| key != agent);
    }

    #[must_use]
    pub fn contains(&self, agent: &LaunchToken) -> bool {
        self.state().keys.contains(agent)
    }

    /// Whether `agent` is watched; when it is not, keeps `evidence` for it on
    /// `host`, in the same step. O(keys of the host).
    fn accepts_or_keeps(
        &self,
        host: &HostRef,
        agent: &LaunchToken,
        evidence: Option<(Evidence, u64)>,
    ) -> bool {
        let mut state = self.state();
        if state.keys.contains(agent) {
            return true;
        }
        let Some(evidence) = evidence else {
            return false;
        };
        let state = &mut *state;
        let began = state.began;
        let kept = state
            .kept
            .entry((host.clone(), agent.clone()))
            .or_insert_with(|| Kept {
                items: std::collections::VecDeque::new(),
                since: began,
                lost: false,
            });
        if kept.items.is_empty() {
            state.began += 1;
        }
        kept.push(Replay::Evidence(evidence.0, evidence.1));
        state.trim(host);
        false
    }

    /// The journal of `host` restarted (a verified break): each key with events
    /// kept on that host marks the place, so the events after it get a baseline
    /// of their own. O(keys of the host).
    fn mark_restart(&self, host: &HostRef, restart: u64) {
        let mut state = self.state();
        for ((of, _), kept) in &mut state.kept {
            if of == host
                && kept
                    .items
                    .back()
                    .is_some_and(|last| !matches!(last, Replay::Restarted(_)))
            {
                kept.push(Replay::Restarted(restart));
            }
        }
        state.trim(host);
    }

    /// How many events are kept for keys that are not watched.
    #[must_use]
    pub fn kept(&self) -> usize {
        self.state()
            .kept
            .values()
            .map(|kept| kept.items.len())
            .sum()
    }

    /// How many events are kept on `host`.
    #[must_use]
    pub fn kept_on(&self, host: &HostRef) -> usize {
        self.state()
            .kept
            .iter()
            .filter(|((of, _), _)| of == host)
            .map(|(_, kept)| kept.items.len())
            .sum()
    }
}

/// Lines the reader dropped, by cause. Shared, so a view can read them while
/// the reader runs.
#[derive(Debug, Default)]
pub struct Dropped {
    /// Over [`MAX_LINE`] bytes, the newline included.
    pub too_long: AtomicU64,
    /// Not a header, an event or a marker, or a field out of its bounds.
    pub malformed: AtomicU64,
    /// An agent key this device does not watch.
    pub unknown_agent: AtomicU64,
    /// A number not above the agent's last.
    pub repeated: AtomicU64,
    /// A number past the helper's own counting ([`hook_seq_in_bounds`]): a first
    /// line above `MAX_FIRST_SEQ` or a jump above `MAX_SEQ_JUMP`. Never
    /// stored as the agent's last.
    pub bad_seq: AtomicU64,
}

impl Dropped {
    fn count(counter: &AtomicU64) {
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

/// One event line, as `tauminus-guard status` writes it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EventLine {
    agent: String,
    seq: u64,
    ms: u64,
    event: String,
    #[serde(default)]
    kind: Option<String>,
    // Read so a line with it parses; the tool is for Explain status later.
    #[serde(default)]
    #[expect(dead_code, reason = "the tool name is kept for Explain status (M5-11)")]
    tool: Option<String>,
}

/// A header line.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HeaderLine {
    generation: u64,
    #[expect(dead_code, reason = "checked as part of the header's shape")]
    created_ms: u64,
}

/// What a hook event says (ADR 0037, spike `M5-01`): the events both
/// measured CLIs send. Another event, such as `SubagentStop`, is not
/// evidence. `Stop` ends a turn the agent finished itself; Codex `Interrupt`
/// is the user asking it to stop.
#[must_use]
pub fn hook_report(event: &str, kind: Option<&str>) -> Option<HookReport> {
    let kind = match kind {
        Some("permission") => Some(InputKind::Permission),
        Some("question") => Some(InputKind::Question),
        Some("auth") => Some(InputKind::SignIn),
        _ => None,
    };
    Some(match event {
        "SessionStart" => HookReport::Idle,
        "UserPromptSubmit" | "PreToolUse" | "PostToolUse" => HookReport::Working,
        "PermissionRequest" => HookReport::NeedsInput(kind.or(Some(InputKind::Permission))),
        "Notification" if kind.is_some() => HookReport::NeedsInput(kind),
        "Stop" => HookReport::TurnEnded(Outcome::Completed),
        "Interrupt" => HookReport::Cancelled,
        "SessionEnd" => HookReport::SessionEnded,
        _ => return None,
    })
}

/// Turns the journal stream of one host into items. Keeps the position and
/// each agent's last number across streams.
#[derive(Debug)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "one flag for each fact the decoder keeps about the stream it is reading"
)]
pub struct Decoder {
    host: HostRef,
    watched: Watched,
    dropped: Arc<Dropped>,
    position: Option<Position>,
    last: HashMap<LaunchToken, u64>,
    /// The bytes of a line not complete yet.
    partial: Vec<u8>,
    /// The line being read is over the limit: skip to its end.
    skipping: bool,
    /// Bytes of the line being skipped, for the position.
    skipped: u64,
    /// The next line is the stream's start line.
    at_start: bool,
    /// This reader's epoch (see [`Watched::next_epoch`]).
    epoch: u64,
    /// The first start line of this reader was read: the reader has opened.
    opened: bool,
    /// The reader's open is a break when it has no cursor and is told to continue
    /// (see [`Decoder::open_is_a_break`]).
    open_is_a_break: bool,
    /// How many verified restarts of the journal this reader passed. With the epoch
    /// it makes the identity each line is decoded under and each restart carries.
    restarts: u64,
    /// A restart of the journal was passed (the reader lost lines to a rotation:
    /// a verified break): the first well-formed line of each watched launch
    /// since is its new baseline, at any number, once. See [`Decoder::line`].
    resync: bool,
    /// The launches that took their baseline since that break.
    baselined: HashSet<LaunchToken>,
}

impl Decoder {
    /// Reads the journal of `host`. `from` is the stored position, if any.
    #[must_use]
    pub fn new(host: HostRef, watched: Watched, from: Option<Position>) -> Self {
        let epoch = watched.next_epoch(&host);
        Self {
            host,
            watched,
            dropped: Arc::default(),
            position: from,
            last: HashMap::new(),
            partial: Vec::new(),
            skipping: false,
            skipped: 0,
            at_start: true,
            epoch,
            opened: false,
            open_is_a_break: false,
            restarts: 0,
            resync: false,
            baselined: HashSet::new(),
        }
    }

    /// Makes the decoder's open a break when it has no cursor and the helper says
    /// to continue: the reader has not seen what came before its first line (the
    /// journal may have rotated), so every row of the host is past a gap and takes
    /// the next line as its baseline, as it does for a restart. A reader made with
    /// a cursor resumes exactly where it was, and has no break.
    #[must_use]
    pub const fn open_is_a_break(mut self) -> Self {
        self.open_is_a_break = true;
        self
    }

    /// The position after the last complete line read: what to store, and
    /// where the next stream starts.
    #[must_use]
    pub fn position(&self) -> Option<Position> {
        self.position
    }

    #[must_use]
    pub fn dropped(&self) -> Arc<Dropped> {
        Arc::clone(&self.dropped)
    }

    /// A new stream starts from [`position`](Self::position): a partial line
    /// of the last stream is read again from there.
    pub fn begin(&mut self) {
        self.partial.clear();
        self.skipping = false;
        self.skipped = 0;
        self.at_start = true;
    }

    /// Reads `bytes` and appends what they say to `out`. O(bytes).
    pub fn feed(&mut self, bytes: &[u8], out: &mut Vec<JournalItem>) {
        let mut rest = bytes;
        while !rest.is_empty() {
            let end = rest.iter().position(|&b| b == b'\n');
            let (piece, complete) = match end {
                Some(i) => (&rest[..=i], true),
                None => (rest, false),
            };
            rest = &rest[piece.len()..];
            if self.skipping {
                self.skipped += piece.len() as u64;
                if complete {
                    let length = self.skipped;
                    self.skipping = false;
                    self.skipped = 0;
                    Dropped::count(&self.dropped.too_long);
                    self.advance(length);
                }
                continue;
            }
            if self.partial.len() + piece.len() > MAX_LINE {
                self.skipping = true;
                self.skipped = (self.partial.len() + piece.len()) as u64;
                self.partial.clear();
                if complete {
                    let length = self.skipped;
                    self.skipping = false;
                    self.skipped = 0;
                    Dropped::count(&self.dropped.too_long);
                    self.advance(length);
                }
                continue;
            }
            self.partial.extend_from_slice(piece);
            if complete {
                let line = std::mem::take(&mut self.partial);
                self.line(&line, out);
            }
        }
    }

    fn advance(&mut self, length: u64) {
        if let Some(position) = &mut self.position {
            position.offset = position.offset.saturating_add(length);
        }
    }

    /// A verified restart of the journal: the numbers of what was lost cannot be
    /// told, so the first well-formed line of each launch is its new baseline, and
    /// the restart is counted, marked in what is kept and passed on.
    fn restart(&mut self, out: &mut Vec<JournalItem>) {
        self.at_start = false;
        self.position = None;
        self.last.clear();
        // A verified break: the numbers of what was lost cannot be told, so
        // the first well-formed line of each launch is its new baseline.
        self.resync = true;
        self.baselined.clear();
        self.restarts = self.restarts.saturating_add(1).min(u64::from(u32::MAX));
        let restart = self.identity();
        self.watched.mark_restart(&self.host, restart);
        out.push(JournalItem::Restarted { restart });
    }

    /// The identity of the restarts passed so far: the reader's epoch and the count
    /// of its restarts, in one number that orders by epoch and then by count.
    fn identity(&self) -> u64 {
        (self.epoch << 32) | self.restarts
    }

    /// One complete line, its newline included.
    fn line(&mut self, line: &[u8], out: &mut Vec<JournalItem>) {
        // A restart can also come while following, when the generation
        // after the one being read was rotated away.
        if line == START_RESTART {
            self.opened = true;
            self.restart(out);
            return;
        }
        if self.at_start {
            self.at_start = false;
            let first = !std::mem::replace(&mut self.opened, true);
            if line == START_CONTINUE {
                // A reader that opens with no cursor and is told to continue has
                // not seen what came before its first line: its open is a break,
                // as a restart is. One that opens at the cursor it was given
                // resumes exactly, and there is no break.
                if first && self.open_is_a_break && self.position.is_none() {
                    self.restart(out);
                }
                return;
            }
            // Not a start line, so not the helper's stream: count it.
            Dropped::count(&self.dropped.malformed);
            return;
        }
        if line == CAUGHT_UP {
            if let Some(position) = self.position {
                out.push(JournalItem::CaughtUp { position });
            }
            return;
        }
        let length = line.len() as u64;
        let body = &line[..line.len() - 1];
        if let Ok(header) = serde_json::from_slice::<HeaderLine>(body) {
            self.position = Some(Position {
                generation: header.generation,
                offset: length,
            });
            return;
        }
        self.advance(length);
        let Ok(event) = serde_json::from_slice::<EventLine>(body) else {
            Dropped::count(&self.dropped.malformed);
            return;
        };
        let Ok(agent) = LaunchToken::parse(&event.agent) else {
            Dropped::count(&self.dropped.malformed);
            return;
        };
        // A key that is not watched yet may be watched later (an agent restored after
        // a restart): its events are kept, bounded, for that.
        let kept = hook_report(&event.event, event.kind.as_deref()).map(|report| {
            (
                Evidence::Hook(
                    Stamp {
                        seq: event.seq,
                        at: HostTime(event.ms),
                    },
                    report,
                ),
                self.identity(),
            )
        });
        if !self.watched.accepts_or_keeps(&self.host, &agent, kept) {
            Dropped::count(&self.dropped.unknown_agent);
            return;
        }
        if let Some(&last) = self.last.get(&agent)
            && event.seq <= last
        {
            Dropped::count(&self.dropped.repeated);
            return;
        }
        // Before the number is stored: a line whose number the helper could
        // not have written must not move what later lines are judged by.
        //
        // The one exception is the baseline after a verified break (a restart
        // of the journal, where lines were lost to a rotation and the first
        // retained line of a launch can carry any number): the first line of a
        // launch since the break that is a known event of the helper is taken
        // as its baseline, once, and the bound applies from it. A forger who
        // writes a line right after a real break can be that baseline, and a
        // number near `u64::MAX` then freezes the launch until the next break:
        // the same user can write the journal in any case, so this is advisory
        // status (ADR 0038), and a forger without a break gets nothing.
        let known = hook_report(&event.event, event.kind.as_deref()).is_some();
        let baseline = self.resync && known && !self.baselined.contains(&agent);
        if !baseline && !hook_seq_in_bounds(self.last.get(&agent).copied(), event.seq) {
            Dropped::count(&self.dropped.bad_seq);
            return;
        }
        if baseline {
            self.baselined.insert(agent.clone());
        }
        if let Some(&last) = self.last.get(&agent)
            && event.seq > last.saturating_add(1)
        {
            out.push(JournalItem::Gap {
                agent: agent.clone(),
                last,
                next: event.seq,
            });
        }
        self.last.insert(agent.clone(), event.seq);
        let (Some(report), Some(position)) = (
            hook_report(&event.event, event.kind.as_deref()),
            self.position,
        ) else {
            return;
        };
        out.push(JournalItem::Evidence {
            agent,
            evidence: Evidence::Hook(
                Stamp {
                    seq: event.seq,
                    at: HostTime(event.ms),
                },
                report,
            ),
            position,
            restart: self.identity(),
        });
    }
}

/// Why a read ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadEnd {
    /// The stream ended: the link dropped. Read again after a reconnect.
    Ended,
    /// The consumer dropped its receiver.
    Closed,
    Failed(EventSourceError),
}

impl fmt::Display for ReadEnd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ended => f.write_str("the journal stream ended"),
            Self::Closed => f.write_str("nothing reads the journal any more"),
            Self::Failed(error) => error.fmt(f),
        }
    }
}

/// Reads one host's journal, one stream per connection.
#[derive(Debug)]
pub struct JournalReader {
    host: HostRef,
    decoder: Decoder,
}

impl JournalReader {
    /// `from` is the position stored for this host, if any.
    #[must_use]
    pub fn new(host: HostRef, watched: Watched, from: Option<Position>) -> Self {
        Self {
            decoder: Decoder::new(host.clone(), watched, from).open_is_a_break(),
            host,
        }
    }

    #[must_use]
    pub fn position(&self) -> Option<Position> {
        self.decoder.position()
    }

    #[must_use]
    pub fn dropped(&self) -> Arc<Dropped> {
        self.decoder.dropped()
    }

    /// Opens the stream from the stored position and passes its items on in
    /// order until it ends. After a reconnect, call it again: it continues
    /// after the last complete line, so events written while the link was
    /// down arrive in order and none twice.
    pub async fn read(
        &mut self,
        source: &dyn AgentEventSource,
        to: &mpsc::Sender<JournalItem>,
    ) -> ReadEnd {
        let mut stream = match source.open(&self.host, self.decoder.position()).await {
            Ok(stream) => stream,
            Err(error) => return ReadEnd::Failed(error),
        };
        self.decoder.begin();
        let mut items = Vec::new();
        loop {
            let bytes = match stream.next().await {
                Ok(Some(bytes)) => bytes,
                Ok(None) => return ReadEnd::Ended,
                Err(error) => return ReadEnd::Failed(error),
            };
            self.decoder.feed(&bytes, &mut items);
            for item in items.drain(..) {
                // A full channel waits here, before the next bytes are read.
                if to.send(item).await.is_err() {
                    return ReadEnd::Closed;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;

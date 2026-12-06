// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The [`ScreenModel`] adapter: a tap on each agent pane's session that
//! hands output to a worker task, which keeps the pane's screen and sends
//! evidence.
//!
//! The tap runs on the session pump and never waits. It queues at most
//! [`QUEUE_BYTES`] of output in at most [`QUEUE_MESSAGES`] messages; past
//! that it drops output and marks the loss. The worker hears of it before
//! anything newer: in the queue ahead of the next message that fits, or,
//! when nothing more comes, from a wake-up once it has read the queue. It
//! then sends [`PaneSignal::Gap`] and starts a blank screen. Memory per
//! pane: the queue, plus one [`PaneScreen`].

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use tauminus_app::ports::{OutputTap, PaneSignal, ScreenModel};
use tauminus_domain::agent_status::HostTime;
use tauminus_domain::{HostRef, TerminalSize};
use tokio::runtime::Handle;
use tokio::sync::{Notify, mpsc, watch};
use tokio::time::Instant;
use tracing::debug;

use crate::pane::{PaneScreen, Sequence};
use crate::rules::{Change, RuleBook, RuleBookError, RuleSet};

/// Output bytes queued per pane before the tap drops output: the view's
/// own high watermark, so a pane the view keeps up with never loses any.
pub const QUEUE_BYTES: usize = 256 * 1024;
/// Messages queued per pane: output batches and resizes.
pub const QUEUE_MESSAGES: usize = 64;

/// Screen models for agent panes, sharing one rule book.
#[derive(Debug)]
pub struct AgentScreens {
    book: Arc<RwLock<RuleBook>>,
    /// Bumped on each rule change, so workers evaluate again.
    changed: watch::Sender<u64>,
    sequence: Arc<Sequence>,
    runtime: Handle,
}

impl AgentScreens {
    /// Workers run on `runtime`. Report numbers start from the wall clock in
    /// microseconds, above any a previous run of the app gave out.
    pub fn new(book: RuleBook, runtime: Handle) -> Self {
        let first = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(1, |since| {
                u64::try_from(since.as_micros()).unwrap_or(u64::MAX / 2)
            });
        Self {
            book: Arc::new(RwLock::new(book)),
            changed: watch::Sender::new(0),
            sequence: Arc::new(Sequence::new(first)),
            runtime,
        }
    }

    fn edit<T>(
        &self,
        change: impl FnOnce(&mut RuleBook) -> Result<T, RuleBookError>,
    ) -> Result<T, RuleBookError> {
        let result = change(&mut self.book.write().unwrap_or_else(PoisonError::into_inner));
        if result.is_ok() {
            self.changed.send_modify(|n| *n += 1);
        }
        result
    }

    /// See [`RuleBook::update`]. Live panes use the new set from their next
    /// evaluation.
    pub fn update_rules(&self, src: &str) -> Result<Arc<RuleSet>, RuleBookError> {
        // Parsed before the lock: compiling the patterns can take a while,
        // and every pane's evaluation reads the book.
        let set = RuleSet::parse(src)?;
        self.edit(|book| book.update_with(set))
    }

    /// See [`RuleBook::set_override`].
    pub fn set_override(
        &self,
        host: HostRef,
        agent: &str,
        src: &str,
    ) -> Result<Change, RuleBookError> {
        let set = RuleSet::parse(src)?;
        self.edit(|book| book.set_override_with(host, agent, set))
    }

    /// See [`RuleBook::clear_override`].
    pub fn clear_override(&self, host: &HostRef, agent: &str) -> bool {
        self.edit(|book| Ok(book.clear_override(host, agent)))
            .unwrap_or(false)
    }

    /// The set in use for `agent` on `host`, and whether it is an override.
    pub fn rules_for(&self, host: &HostRef, agent: &str) -> Option<(Arc<RuleSet>, bool)> {
        read(&self.book).rules_for(host, agent)
    }
}

impl ScreenModel for AgentScreens {
    fn watch(
        &self,
        host: &HostRef,
        agent: &str,
        size: TerminalSize,
        signals: mpsc::Sender<PaneSignal>,
    ) -> Arc<dyn OutputTap> {
        self.open(host, agent, size, signals)
    }
}

impl AgentScreens {
    fn open(
        &self,
        host: &HostRef,
        agent: &str,
        size: TerminalSize,
        signals: mpsc::Sender<PaneSignal>,
    ) -> Arc<PaneTap> {
        let (queue, messages) = mpsc::channel(QUEUE_MESSAGES);
        let shared = Arc::new(Shared {
            queued: AtomicUsize::new(0),
            inlet: Mutex::new(Inlet {
                queue: Some(queue),
                lost: false,
                size,
            }),
            wake: Notify::new(),
            agent: Mutex::new(None),
        });
        let worker = Worker {
            pane: PaneScreen::new(size, agent, Arc::clone(&self.sequence)),
            host: host.clone(),
            agent: agent.to_owned(),
            book: Arc::clone(&self.book),
            changed: self.changed.subscribe(),
            messages,
            shared: Arc::clone(&shared),
            signals,
        };
        self.runtime.spawn(worker.run());
        Arc::new(PaneTap { shared })
    }
}

#[derive(Debug)]
enum Message {
    Output(Vec<u8>),
    Resize(TerminalSize),
}

/// One message in the queue.
#[derive(Debug)]
struct Queued {
    /// Output was dropped just before this message: the pane starts over
    /// blank at this size first.
    gap: Option<TerminalSize>,
    message: Message,
}

/// What the tap and the worker share for one pane.
#[derive(Debug)]
struct Shared {
    /// Output bytes in the queue; the worker takes off what it reads.
    queued: AtomicUsize,
    inlet: Mutex<Inlet>,
    /// Tells an idle worker about a loss or a new agent.
    wake: Notify,
    /// The agent id [`OutputTap::set_agent`] set, until the worker takes it.
    /// Kept apart from the queue so that a full queue cannot drop it.
    agent: Mutex<Option<String>>,
}

/// The sending end and the loss, under one lock. The tap queues and marks
/// losses under it, and the worker claims a loss under it, so a loss has
/// one place in the stream: before the next message queued after it, or,
/// when none follows, after every message queued before it.
#[derive(Debug)]
struct Inlet {
    /// `None` once ended.
    queue: Option<mpsc::Sender<Queued>>,
    /// Output was dropped and no gap carries it yet.
    lost: bool,
    /// The latest size, for the gap.
    size: TerminalSize,
}

/// The tap on one agent pane's session. The worker shares [`Shared`] and
/// with it the queue's sender, so the queue closes when the tap ends or
/// when the last handle to it is dropped, whichever comes first.
#[derive(Debug)]
struct PaneTap {
    shared: Arc<Shared>,
}

impl Drop for PaneTap {
    /// A tap dropped without [`OutputTap::end`], as when `set_tap` fails
    /// on a session that already ended: the worker still reads what is
    /// queued and stops.
    fn drop(&mut self) {
        self.end();
    }
}

impl PaneTap {
    /// Queues the message `make` builds, of `bytes` output bytes, carrying
    /// the gap when one is owed, or marks the loss. `make` runs only once
    /// the message has a slot and fits the byte budget, so output that is
    /// dropped is never copied. Never waits on the worker: the lock is held
    /// for O(1) by either side. O(1) plus what `make` costs.
    fn offer(&self, bytes: usize, make: impl FnOnce() -> Message) {
        let shared = &self.shared;
        let mut guard = lock(&shared.inlet);
        // Through a plain reference, so its fields borrow apart.
        let inlet = &mut *guard;
        let Some(queue) = inlet.queue.as_ref() else {
            return;
        };
        let slot = if shared.queued.load(Ordering::Relaxed) + bytes > QUEUE_BYTES {
            None
        } else {
            queue.try_reserve().ok()
        };
        let Some(slot) = slot else {
            inlet.lost = true;
            shared.wake.notify_one();
            return;
        };
        shared.queued.fetch_add(bytes, Ordering::Relaxed);
        let gap = std::mem::take(&mut inlet.lost).then_some(inlet.size);
        slot.send(Queued {
            gap,
            message: make(),
        });
    }
}

impl OutputTap for PaneTap {
    fn output(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.offer(bytes.len(), || Message::Output(bytes.to_vec()));
    }

    fn resize(&self, size: TerminalSize) {
        lock(&self.shared.inlet).size = size;
        self.offer(0, || Message::Resize(size));
    }

    /// Closes the queue: the worker reads what is in it, sends a gap still
    /// owed, and stops.
    fn end(&self) {
        lock(&self.shared.inlet).queue = None;
    }

    /// Hands the worker the agent id for its next turn. O(1); the latest
    /// call wins.
    fn set_agent(&self, agent: &str) {
        *lock(&self.shared.agent) = Some(agent.to_owned());
        self.shared.wake.notify_one();
    }
}

struct Worker {
    pane: PaneScreen,
    host: HostRef,
    agent: String,
    book: Arc<RwLock<RuleBook>>,
    changed: watch::Receiver<u64>,
    messages: mpsc::Receiver<Queued>,
    shared: Arc<Shared>,
    signals: mpsc::Sender<PaneSignal>,
}

impl Worker {
    async fn run(mut self) {
        let mut out = Vec::new();
        let mut book_open = true;
        loop {
            self.take_agent();
            let due = self.pane.due(Instant::now());
            tokio::select! {
                // The deadline first, so a flood of output cannot starve
                // the rules.
                biased;
                () = tokio::time::sleep_until(due.unwrap_or_else(Instant::now)), if due.is_some() => {
                    let rules = read(&self.book).rules_for(&self.host, &self.agent);
                    if let Some(signal) = self.pane.evaluate(Instant::now(), now(), rules.as_ref())
                        && self.signals.send(signal).await.is_err()
                    {
                        return;
                    }
                }
                message = self.messages.recv() => {
                    let Some(message) = message else {
                        // Closed and read to the end: a loss after the
                        // last message still gets its gap.
                        self.claim_loss(&mut out);
                        self.send(&mut out).await;
                        break;
                    };
                    self.apply(message, &mut out);
                    self.claim_loss(&mut out);
                    if !self.send(&mut out).await {
                        return;
                    }
                }
                () = self.shared.wake.notified() => {
                    self.claim_loss(&mut out);
                    if !self.send(&mut out).await {
                        return;
                    }
                }
                changed = self.changed.changed(), if book_open => {
                    if changed.is_err() {
                        book_open = false;
                    } else {
                        self.pane.rules_changed();
                    }
                }
                () = self.signals.closed() => return,
            }
        }
        debug!(agent = %self.agent, "agent pane watch ended");
    }

    /// Switches the pane to the agent the tap was told of, so its rules and
    /// its OSC 7501 check follow, and evaluates again.
    fn take_agent(&mut self) {
        let Some(agent) = lock(&self.shared.agent).take() else {
            return;
        };
        if agent != self.agent {
            self.pane.set_agent(&agent);
            self.agent = agent;
        }
    }

    /// Sends `out`; false when the consumer is gone.
    async fn send(&self, out: &mut Vec<PaneSignal>) -> bool {
        for signal in out.drain(..) {
            if self.signals.send(signal).await.is_err() {
                debug!(agent = %self.agent, "agent pane signals dropped");
                return false;
            }
        }
        true
    }

    /// Takes a loss no queued message carries, once every message queued
    /// before it has been read. The queue is checked under the tap's lock,
    /// so no message can be queued between the check and the claim.
    fn claim_loss(&mut self, out: &mut Vec<PaneSignal>) {
        let size = {
            let mut inlet = lock(&self.shared.inlet);
            if !inlet.lost || !self.messages.is_empty() {
                return;
            }
            inlet.lost = false;
            inlet.size
        };
        self.gap(size, out);
    }

    fn gap(&mut self, size: TerminalSize, out: &mut Vec<PaneSignal>) {
        self.pane.gap(size);
        out.push(PaneSignal::Gap);
    }

    fn apply(&mut self, Queued { gap, message }: Queued, out: &mut Vec<PaneSignal>) {
        if let Some(size) = gap {
            self.gap(size, out);
        }
        match message {
            Message::Output(bytes) => {
                self.shared.queued.fetch_sub(bytes.len(), Ordering::Relaxed);
                self.pane.feed(&bytes, now(), out);
            }
            Message::Resize(size) => self.pane.resize(size),
        }
    }
}

/// Wall clock time in milliseconds, as the domain stamps reports.
fn now() -> HostTime {
    HostTime(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| {
                u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
            }),
    )
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn read(book: &RwLock<RuleBook>) -> std::sync::RwLockReadGuard<'_, RuleBook> {
    book.read().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests;

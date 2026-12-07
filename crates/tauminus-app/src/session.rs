// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tauminus_domain::agent_gate::Refusal;
use tauminus_domain::{
    FlowControl, FlowSignal, OutputBatcher, PROMPT_TAIL, SessionId, SessionMeta, TerminalSize,
    Wants, Watermarks, at_secret_prompt,
};
use thiserror::Error;
use tokio::sync::mpsc::error::TryRecvError;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc};
use tokio::time::Instant;
use tracing::{debug, warn};

use crate::ports::{
    InputDelivery, LaunchError, OutputSink, OutputTap, Secret, TerminalEvent, TerminalInput,
    TerminalStream, Terminator, TransferAnswer, TransferHost,
};

/// Limits and timings for terminal sessions.
#[derive(Debug, Clone, Copy)]
pub struct SessionConfig {
    /// Open sessions allowed at once. Each one holds a pump task and the
    /// adapter's I/O threads or tasks, so the count must be bounded.
    pub max_sessions: usize,
    /// Batch size that is sent without waiting for the flush interval.
    pub flush_bytes: usize,
    /// Under sustained output, the longest time bytes wait in the batcher.
    /// Output after a quiet period is sent at once.
    pub flush_interval: Duration,
    pub watermarks: Watermarks,
    /// How long a closed session waits for its stream to report an exit.
    /// A process that ignores hang-up must not hold a session slot forever.
    pub close_grace: Duration,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            max_sessions: 64,
            flush_bytes: 64 * 1024,
            flush_interval: Duration::from_millis(8),
            watermarks: Watermarks::default(),
            close_grace: Duration::from_secs(2),
        }
    }
}

#[derive(Debug, Error)]
pub enum SessionError {
    #[error("{0} does not exist or has ended")]
    NotFound(SessionId),
    #[error("cannot open more than {max} sessions")]
    LimitReached { max: usize },
    #[error("failed to start session")]
    Launch(#[source] LaunchError),
    #[error("a file transfer runs in this session: Ctrl+C cancels it")]
    Transferring,
}

/// The longest [`SessionManager::close_and_wait`] waits for a permit.
const RELEASE_WAIT: Duration = Duration::from_secs(10);

/// How long the pump of an agent's session holds its first output for the
/// screen model's tap, so the model sees the stream from its first byte, the
/// full redraw of an attach included. A session whose tap never comes shows
/// its output after this and the model starts mid-stream, as before.
pub(crate) const AGENT_TAP_WAIT: Duration = Duration::from_secs(5);

/// A reserved place for one session. Reserve before starting a process or a
/// connection, so a full session table never leaves a stray process behind.
/// Dropping the slot returns it; the pump holds it until the stream ends.
#[derive(Debug)]
pub struct SessionSlot {
    _permit: OwnedSemaphorePermit,
}

/// Runs terminal sessions: routes input and resizes to their streams, and
/// output to their sinks, with batching and flow control.
///
/// The manager does not know how a stream was started. Use cases such as
/// [`crate::LocalShells`] start a stream and [`attach`](Self::attach) it.
///
/// Shared state:
/// - `sessions` maps ids to live sessions under a `std` mutex. The lock is held
///   only to insert, look up, or remove an entry, never across an `.await`.
/// - `slots` bounds live sessions. A session's permit lives in its pump task,
///   so a slot frees only when the stream has actually ended.
/// - Each session's [`SessionControl`] is shared between the manager and the
///   pump through atomics and `Notify`.
///
/// Each pump task owns its batcher and flow control state, so they need no
/// lock.
#[derive(Debug)]
pub struct SessionManager {
    config: SessionConfig,
    next_id: AtomicU64,
    slots: Arc<Semaphore>,
    sessions: Arc<Mutex<HashMap<SessionId, SessionEntry>>>,
    /// Where file transfers ask and keep files; none, and output is shown
    /// as it is.
    transfers: std::sync::OnceLock<Arc<dyn TransferHost>>,
}

#[derive(Debug)]
struct SessionEntry {
    input: mpsc::Sender<TerminalInput>,
    control: Arc<SessionControl>,
    meta: SessionMeta,
}

/// Signals from the manager to one session's pump.
#[derive(Debug, Default)]
struct SessionControl {
    /// Managed input queued or in flight at the physical writer.
    pending_writes: Arc<AtomicUsize>,
    /// The pump has ended and the session's permit is back.
    released: AtomicBool,
    released_wake: Notify,
    /// Acknowledged bytes not yet applied by the pump. A flood of small acks
    /// costs one wake-up.
    acked_bytes: AtomicUsize,
    acked: Notify,
    closed: Notify,
    /// The agent slot of the taps was set: the pump of an agent's session
    /// stops holding its output.
    agent_tap_set: Notify,
    /// A recording and an agent screen model listening to the output.
    tap: TapSlot,
    /// Bytes of output the session has shown.
    received: AtomicU64,
    /// The last of it: the prompt a password fill looks for.
    recent: Mutex<Recent>,
    /// `received` when a password was last filled. 0 at first, which no
    /// fill sees: a fill needs a prompt, so output.
    filled_at: AtomicU64,
    /// The user's answer to an offer, and the offer's number, for the pump.
    transfer_answer: Mutex<Option<(u64, TransferAnswer)>>,
    transfer_answered: Notify,
    /// The number of the offer waiting or being received, set by the
    /// pump; a cancel names the one it was asked for, so one asked as a
    /// transfer ends never stops the next.
    transfer_offer: AtomicU64,
    /// What the waiting offer asks, as `wants_code`; 0 when none waits.
    transfer_waiting: AtomicU8,
    transfer_cancel_offer: AtomicU64,
    transfer_cancel: Notify,
    /// The writer task took what was queued for the host: a send goes on.
    transfer_drained: Arc<Notify>,
    /// Writes that went to the stream: after a transfer stops, a key
    /// typed means what comes next is the shell's.
    inputs: Arc<AtomicU64>,
}

/// Output a session keeps, from its end.
pub const RECENT_OUTPUT: usize = 16 * 1024;

/// The last [`RECENT_OUTPUT`] bytes of output, as a ring: a chunk costs
/// O(min(chunk, `RECENT_OUTPUT`)) and moves nothing already kept.
#[derive(Debug, Default)]
struct Recent {
    /// Held under the output lock so a transfer and the first automatic write
    /// cannot both take ownership of the terminal.
    transferring: bool,
    buf: Vec<u8>,
    /// Where the oldest byte is, once `buf` is full.
    start: usize,
}

impl Recent {
    fn push(&mut self, chunk: &[u8]) {
        if chunk.len() >= RECENT_OUTPUT {
            self.buf.clear();
            self.buf
                .extend_from_slice(&chunk[chunk.len() - RECENT_OUTPUT..]);
            self.start = 0;
            return;
        }
        if self.buf.capacity() == 0 {
            self.buf.reserve_exact(RECENT_OUTPUT);
        }
        let fill = (RECENT_OUTPUT - self.buf.len()).min(chunk.len());
        self.buf.extend_from_slice(&chunk[..fill]);
        let mut rest = &chunk[fill..];
        // At most twice: up to the end, then from the front.
        while !rest.is_empty() {
            let n = (RECENT_OUTPUT - self.start).min(rest.len());
            self.buf[self.start..self.start + n].copy_from_slice(&rest[..n]);
            self.start = (self.start + n) % RECENT_OUTPUT;
            rest = &rest[n..];
        }
    }

    fn moved_on(&self, received: u64, seen: u64) -> bool {
        const MARK: &[u8] = b"\x1b]133;A";
        let Some(gap) = received.checked_sub(seen).filter(|gap| *gap > 0) else {
            return false;
        };
        let Ok(gap) = usize::try_from(gap) else {
            return true;
        };
        if gap > RECENT_OUTPUT {
            return true;
        }
        // A mark that began before `seen` and ends after it counts too.
        let reach = usize::try_from(received)
            .unwrap_or(usize::MAX)
            .min(gap + MARK.len() - 1);
        let after = self.last(reach);
        after[after.len() - gap..].contains(&b'\n')
            || after.windows(MARK.len()).any(|window| window == MARK)
    }

    /// Since the view accepted a completion, only display modes may
    /// change. On a peer write the source may also have echoed all or a
    /// prefix of the suffix it already received.
    fn still_completing(&self, received: u64, seen: u64, mut echo: &[u8]) -> bool {
        let gap = received.saturating_sub(seen);
        if gap > self.buf.len() as u64 {
            return false;
        }
        let bytes = self.last(usize::try_from(gap).unwrap_or(self.buf.len()));
        let mut rest = bytes.as_slice();
        while let Some((&byte, next)) = rest.split_first() {
            if let Some(csi) = rest.strip_prefix(b"\x1b[") {
                let Some(end) = csi.iter().position(|b| (0x40..=0x7e).contains(b)) else {
                    return false;
                };
                let (params, command) = csi.split_at(end);
                let appearance = command[0] == b'm'
                    && params
                        .iter()
                        .all(|b| b.is_ascii_digit() || matches!(b, b';' | b':'));
                let mode = matches!(command[0], b'h' | b'l') && matches!(params, b"?25" | b"?2004");
                if !appearance && !mode {
                    return false;
                }
                rest = &command[1..];
            } else if !byte.is_ascii_control() && echo.first() == Some(&byte) {
                echo = &echo[1..];
                rest = next;
            } else {
                return false;
            }
        }
        true
    }

    /// The last `n` bytes, oldest first. O(n).
    fn last(&self, n: usize) -> Vec<u8> {
        let (newer, older) = self.buf.split_at(self.start);
        let skip = self.buf.len().saturating_sub(n);
        let mut out = Vec::with_capacity(self.buf.len() - skip);
        if skip < older.len() {
            out.extend_from_slice(&older[skip..]);
            out.extend_from_slice(newer);
        } else {
            out.extend_from_slice(&newer[skip - older.len()..]);
        }
        out
    }
}

/// Who listens to a session's output. Each kind has one slot, so a
/// recording and an agent pane's screen model hear the same session
/// without knowing of each other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TapKind {
    Recording,
    /// The screen model of an agent pane (ADR 0037).
    Agent,
}

/// The taps, and whether the pump has ended: a tap put on after that would
/// never be ended, so none goes on.
#[derive(Default)]
struct TapSlot(Mutex<Taps>);

#[derive(Default)]
struct Taps {
    recording: Option<Arc<dyn OutputTap>>,
    agent: Option<Arc<dyn OutputTap>>,
    ended: bool,
}

impl Taps {
    fn slot(&mut self, kind: TapKind) -> &mut Option<Arc<dyn OutputTap>> {
        match kind {
            TapKind::Recording => &mut self.recording,
            TapKind::Agent => &mut self.agent,
        }
    }

    /// Both taps, cloned so they are called outside the lock. O(1).
    fn both(&self) -> [Option<Arc<dyn OutputTap>>; 2] {
        [self.recording.clone(), self.agent.clone()]
    }
}

impl std::fmt::Debug for TapSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let taps = lock(&self.0);
        f.debug_struct("TapSlot")
            .field("recording", &taps.recording.is_some())
            .field("agent", &taps.agent.is_some())
            .field("ended", &taps.ended)
            .finish()
    }
}

impl SessionManager {
    pub fn new(config: SessionConfig) -> Self {
        Self {
            config,
            next_id: AtomicU64::new(1),
            slots: Arc::new(Semaphore::new(config.max_sessions)),
            sessions: Arc::default(),
            transfers: std::sync::OnceLock::new(),
        }
    }

    /// Lets sessions that can carry one take file transfers (ADR 0025),
    /// asking `host`. Sessions attached before are not changed.
    pub fn set_transfer_host(&self, host: Arc<dyn TransferHost>) {
        let _ = self.transfers.set(host);
    }

    /// The user's answer to offer `offer` of session `id`'s host: a
    /// folder to receive into, files to send, or no. An answer to any other
    /// offer (a second click, or one that came after the offer went) is
    /// ignored.
    pub fn answer_transfer(
        &self,
        id: SessionId,
        offer: u64,
        answer: TransferAnswer,
    ) -> Result<(), SessionError> {
        let control = self.control(id)?;
        // Only the offer waiting now: none is kept for one still to come.
        if !lock(&control.recent).transferring
            || control.transfer_offer.load(Ordering::Relaxed) != offer
        {
            return Ok(());
        }
        *lock(&control.transfer_answer) = Some((offer, answer));
        control.transfer_answered.notify_one();
        Ok(())
    }

    /// The offer session `id`'s host made that waits for the user: its
    /// number and what it asks.
    pub fn waiting_offer(&self, id: SessionId) -> Result<Option<(u64, Wants)>, SessionError> {
        let control = self.control(id)?;
        let wants = match control.transfer_waiting.load(Ordering::Acquire) {
            1 => Wants::Receive,
            2 => Wants::Send,
            _ => return Ok(None),
        };
        Ok(Some((
            control.transfer_offer.load(Ordering::Relaxed),
            wants,
        )))
    }

    /// Stops session `id`'s transfer, or declines its offer. Nothing when
    /// none runs.
    pub fn cancel_transfer(&self, id: SessionId) -> Result<(), SessionError> {
        let control = self.control(id)?;
        if lock(&control.recent).transferring {
            Self::cancel(&control);
        }
        Ok(())
    }

    fn cancel(control: &SessionControl) {
        control.transfer_cancel_offer.store(
            control.transfer_offer.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        control.transfer_cancel.notify_one();
    }

    pub fn reserve(&self) -> Result<SessionSlot, SessionError> {
        Arc::clone(&self.slots)
            .try_acquire_owned()
            .map(|permit| SessionSlot { _permit: permit })
            .map_err(|_| SessionError::LimitReached {
                max: self.config.max_sessions,
            })
    }

    /// Starts moving `stream`'s output to `sink` until the stream ends.
    ///
    /// Must be called inside a tokio runtime: it spawns the session's pump.
    pub fn attach(
        &self,
        slot: SessionSlot,
        stream: TerminalStream,
        sink: impl OutputSink,
        meta: SessionMeta,
    ) -> SessionId {
        let TerminalStream {
            input,
            events,
            terminator,
        } = stream;
        let id = SessionId::new(self.next_id.fetch_add(1, Ordering::Relaxed));
        let agent = meta.agent;
        let control = Arc::new(SessionControl::default());
        let transfer = match (meta.transfers, self.transfers.get()) {
            (true, Some(host)) => {
                // The protocol's bytes, in order, without the pump waiting;
                // `pending` counts what is queued, which the transfer
                // bounds, and items of an epoch before the current one are
                // dropped (see `transfer::Wire`).
                let (to_host, mut queued) = mpsc::unbounded_channel::<(u64, Vec<u8>)>();
                let pending = Arc::new(AtomicUsize::new(0));
                let epoch = Arc::new(AtomicU64::new(0));
                let input = input.clone();
                let (sent, current) = (Arc::clone(&pending), Arc::clone(&epoch));
                let drained = Arc::clone(&control.transfer_drained);
                tokio::spawn(async move {
                    while let Some((of, bytes)) = queued.recv().await {
                        let len = bytes.len();
                        if of >= current.load(Ordering::Relaxed)
                            && input.send(TerminalInput::Data(bytes)).await.is_err()
                        {
                            return;
                        }
                        if sent.fetch_sub(len, Ordering::Relaxed).saturating_sub(len)
                            < transfer::LOW
                        {
                            drained.notify_one();
                        }
                    }
                });
                Some(transfer::Transfer::new(
                    id,
                    Arc::clone(host),
                    transfer::Wire {
                        to_host,
                        pending,
                        epoch,
                    },
                    Arc::clone(&control.inputs),
                ))
            }
            _ => None,
        };
        lock(&self.sessions).insert(
            id,
            SessionEntry {
                input,
                control: Arc::clone(&control),
                meta,
            },
        );

        let pump = Pump {
            id,
            events,
            sink,
            control,
            terminator,
            batcher: OutputBatcher::new(self.config.flush_bytes),
            flow: FlowControl::new(self.config.watermarks),
            flush_interval: self.config.flush_interval,
            close_grace: self.config.close_grace,
            last_flush: None,
            closing: false,
            transfer,
            awaiting_tap: agent,
        };
        let registry = Arc::clone(&self.sessions);
        let ending = Arc::clone(&pump.control);
        tokio::spawn(async move {
            pump.run().await;
            // Taken out first: `end` may take a while to write its last lines.
            let taps = {
                let mut taps = lock(&ending.tap.0);
                taps.ended = true;
                [taps.recording.take(), taps.agent.take()]
            };
            for tap in taps.into_iter().flatten() {
                tap.end();
            }
            lock(&registry).remove(&id);
            drop(slot);
            ending.released.store(true, Ordering::Release);
            ending.released_wake.notify_waiters();
            debug!(%id, "session ended");
        });
        debug!(%id, "session opened");
        id
    }

    /// Sends keystrokes or pasted bytes. Waits when the stream's input queue
    /// is full, so a stalled remote slows the caller instead of dropping input.
    pub async fn write(&self, id: SessionId, data: Vec<u8>) -> Result<(), SessionError> {
        self.send(id, TerminalInput::Data(data)).await
    }

    /// An automatic action belongs to the current prompt. If the PTY is busy,
    /// report it immediately instead of retaining bytes (especially Ctrl+C).
    pub(crate) fn try_reserve_input(
        &self,
        id: SessionId,
    ) -> Result<Option<mpsc::OwnedPermit<TerminalInput>>, SessionError> {
        let sender = lock(&self.sessions)
            .get(&id)
            .map(|entry| entry.input.clone())
            .ok_or(SessionError::NotFound(id))?;
        match sender.try_reserve_owned() {
            Ok(permit) => Ok(Some(permit)),
            Err(mpsc::error::TrySendError::Full(_)) => Ok(None),
            Err(mpsc::error::TrySendError::Closed(_)) => Err(SessionError::NotFound(id)),
        }
    }

    pub(crate) fn admit_text(
        &self,
        id: SessionId,
        permit: mpsc::OwnedPermit<TerminalInput>,
        text: String,
        nonblocking: bool,
        check: (crate::ports::BeginWrite, crate::ports::ReportWrite),
    ) -> Result<bool, SessionError> {
        let interrupt = text.contains(char::from(3));
        if self.gate(id, false)? {
            let sessions = lock(&self.sessions);
            let entry = sessions.get(&id).ok_or(SessionError::NotFound(id))?;
            if entry.input.is_closed() {
                return Err(SessionError::NotFound(id));
            }
            let Some(delivery) =
                InputDelivery::reserve(&entry.control.pending_writes, nonblocking, Some(check))
            else {
                return Ok(false);
            };
            if !interrupt {
                entry.control.inputs.fetch_add(1, Ordering::Relaxed);
            }
            permit.send(TerminalInput::Text(text).with_delivery(Some(delivery)));
        }
        Ok(true)
    }

    /// Nothing may reach a session while a transfer runs: keys would go
    /// into the protocol. A write with Ctrl+C in it cancels the transfer
    /// instead, and is not sent.
    fn gate(&self, id: SessionId, interrupt: bool) -> Result<bool, SessionError> {
        let control = self.control(id)?;
        if !lock(&control.recent).transferring {
            return Ok(true);
        }
        if interrupt {
            Self::cancel(&control);
            return Ok(false);
        }
        Err(SessionError::Transferring)
    }

    /// Sends typed or pasted text, which the stream converts to its
    /// shell's character set. Waits as [`Self::write`] does.
    pub async fn write_text(&self, id: SessionId, text: String) -> Result<(), SessionError> {
        self.send(id, TerminalInput::Text(text)).await
    }

    /// Sends a secret as typed text; the stream wipes it once sent.
    pub async fn write_secret(&self, id: SessionId, secret: Secret) -> Result<(), SessionError> {
        self.send(id, TerminalInput::Secret(secret)).await
    }

    /// Bytes of output the session has shown so far, counted as they come,
    /// before they are batched for the view: a view that has parsed fewer
    /// has not seen all of it.
    pub fn received(&self, id: SessionId) -> Result<u64, SessionError> {
        Ok(self.control(id)?.received.load(Ordering::Relaxed))
    }

    /// The last [`PROMPT_TAIL`] bytes of output, and how many came in all.
    /// O(`PROMPT_TAIL`).
    pub fn tail(&self, id: SessionId) -> Result<(Vec<u8>, u64), SessionError> {
        let control = self.control(id)?;
        let recent = lock(&control.recent);
        Ok((
            recent.last(PROMPT_TAIL),
            control.received.load(Ordering::Relaxed),
        ))
    }

    /// Whether the output after its first `seen` bytes holds a line feed
    /// or a prompt mark (OSC 133;A), or more of it came than is kept: the
    /// line the view had when it parsed `seen` bytes may be gone.
    /// O(`RECENT_OUTPUT`).
    pub fn moved_on(&self, id: SessionId, seen: u64) -> Result<bool, SessionError> {
        let control = self.control(id)?;
        let recent = lock(&control.recent);
        Ok(recent.moved_on(control.received.load(Ordering::Relaxed), seen))
    }

    /// Hold every participating pane's output at one point through the
    /// nonblocking first write. A source prompt can reach the pump before
    /// the renderer tells us its input epoch changed.
    pub(crate) fn start_guarded_input(
        &self,
        target: SessionId,
        guards: &[crate::agents::InputGuard],
        source_echo: &[u8],
        start: impl FnOnce() -> std::task::Poll<bool>,
    ) -> Result<(), Refusal> {
        let mut panes = Vec::with_capacity(guards.len() + 1);
        panes.push((target, None));
        panes.extend(guards.iter().map(|guard| (guard.session, guard.seen)));
        // Lock each ring once, in session order. The oldest seen offset
        // covers all line guards for the same pane.
        panes.sort_unstable_by_key(|&(id, seen)| (id, seen.unwrap_or(u64::MAX)));
        panes.dedup_by_key(|(id, _)| *id);

        let sessions = lock(&self.sessions);
        let mut outputs = Vec::with_capacity(panes.len());
        for (id, seen) in panes {
            let entry = sessions.get(&id).ok_or(Refusal::Retargeted)?;
            let recent = lock(&entry.control.recent);
            if recent.transferring {
                return Err(Refusal::Transferring);
            }
            let received = entry.control.received.load(Ordering::Relaxed);
            let echo = if id == target { &[][..] } else { source_echo };
            if seen.is_some_and(|seen| !recent.still_completing(received, seen, echo)) {
                return Err(Refusal::PromptMoved);
            }
            outputs.push(recent);
        }
        if outputs
            .iter()
            .any(|recent| at_secret_prompt(&recent.last(PROMPT_TAIL)))
        {
            return Err(Refusal::SecretPrompt);
        }
        match start() {
            std::task::Poll::Ready(true) => Ok(()),
            std::task::Poll::Ready(false) => Err(Refusal::Failed),
            std::task::Poll::Pending => Err(Refusal::Busy),
        }
    }

    /// The last [`RECENT_OUTPUT`] bytes of output, kept in memory only.
    /// O(`RECENT_OUTPUT`).
    pub fn recent(&self, id: SessionId) -> Result<Vec<u8>, SessionError> {
        Ok(lock(&self.control(id)?.recent).last(RECENT_OUTPUT))
    }

    /// Marks the output so far as filled at: `false` when it was already,
    /// with nothing shown since, so one prompt is filled once.
    pub fn mark_filled(&self, id: SessionId, at: u64) -> Result<bool, SessionError> {
        let control = self.control(id)?;
        Ok(control.filled_at.swap(at, Ordering::Relaxed) != at)
    }

    pub async fn resize(&self, id: SessionId, size: TerminalSize) -> Result<(), SessionError> {
        self.send(id, TerminalInput::Resize(size)).await?;
        if let Ok(control) = self.control(id) {
            let taps = lock(&control.tap.0).both();
            for tap in taps.into_iter().flatten() {
                tap.resize(size);
            }
        }
        Ok(())
    }

    /// Records that the view has processed `bytes` of output.
    pub fn acknowledge(&self, id: SessionId, bytes: usize) -> Result<(), SessionError> {
        let control = self.control(id)?;
        control.acked_bytes.fetch_add(bytes, Ordering::Relaxed);
        control.acked.notify_one();
        Ok(())
    }

    /// Puts `tap` in the session's `kind` slot, or takes it off with
    /// `None`, returning the one it replaces; that one hears nothing more
    /// but is not ended, which is the caller's to do. The other slot is left
    /// alone.
    pub fn set_tap(
        &self,
        id: SessionId,
        kind: TapKind,
        tap: Option<Arc<dyn OutputTap>>,
    ) -> Result<Option<Arc<dyn OutputTap>>, SessionError> {
        let control = self.control(id)?;
        let mut taps = lock(&control.tap.0);
        if taps.ended {
            return Err(SessionError::NotFound(id));
        }
        let replaced = std::mem::replace(taps.slot(kind), tap);
        if matches!(kind, TapKind::Agent) {
            // After the tap is in place, under the lock, so what the pump
            // reads next is tapped from its first byte.
            control.agent_tap_set.notify_one();
        }
        Ok(replaced)
    }

    /// Tells the session's agent tap which agent CLI its pane runs (see
    /// [`OutputTap::set_agent`]). The tap stays in its slot and the stream
    /// is untouched; nothing happens when the session has no agent tap or is
    /// gone. O(1): the tap is cloned under the lock and called outside it.
    pub fn set_agent_of_tap(&self, id: SessionId, agent: &str) {
        let Ok(control) = self.control(id) else {
            return;
        };
        let tap = lock(&control.tap.0).agent.clone();
        if let Some(tap) = tap {
            tap.set_agent(agent);
        }
    }

    /// Ends the session. The stream is terminated even while output is
    /// paused; output already in flight and the exit notification still
    /// reach the sink.
    pub fn close(&self, id: SessionId) -> Result<(), SessionError> {
        let entry = lock(&self.sessions)
            .remove(&id)
            .ok_or(SessionError::NotFound(id))?;
        entry.control.closed.notify_one();
        Ok(())
    }

    /// Ends the session and waits until its pump has ended and its permit is
    /// back, so a replacement that reserves next cannot meet the limit
    /// because the old session is still winding down. Waits at most
    /// [`RELEASE_WAIT`]; a session that does not end by then is left to its
    /// close grace and this returns.
    ///
    /// # Errors
    /// [`SessionError::NotFound`] when no such session is open.
    pub async fn close_and_wait(&self, id: SessionId) -> Result<(), SessionError> {
        let control = lock(&self.sessions)
            .get(&id)
            .map(|entry| Arc::clone(&entry.control))
            .ok_or(SessionError::NotFound(id))?;
        self.close(id)?;
        let released = async {
            loop {
                let woken = control.released_wake.notified();
                if control.released.load(Ordering::Acquire) {
                    return;
                }
                woken.await;
            }
        };
        let _ = tokio::time::timeout(RELEASE_WAIT, released).await;
        Ok(())
    }

    /// Ends every session, for example when the webview reloads and no view
    /// can attach to them again.
    pub fn close_all(&self) -> usize {
        let entries: Vec<SessionEntry> = lock(&self.sessions).drain().map(|(_, e)| e).collect();
        for entry in &entries {
            entry.control.closed.notify_one();
        }
        entries.len()
    }

    pub fn meta(&self, id: SessionId) -> Result<SessionMeta, SessionError> {
        lock(&self.sessions)
            .get(&id)
            .map(|entry| entry.meta.clone())
            .ok_or(SessionError::NotFound(id))
    }

    pub fn open_count(&self) -> usize {
        lock(&self.sessions).len()
    }

    fn control(&self, id: SessionId) -> Result<Arc<SessionControl>, SessionError> {
        lock(&self.sessions)
            .get(&id)
            .map(|entry| Arc::clone(&entry.control))
            .ok_or(SessionError::NotFound(id))
    }

    async fn send(&self, id: SessionId, message: TerminalInput) -> Result<(), SessionError> {
        // Keys typed together come in one write: a Ctrl+C among them counts.
        let interrupt = match &message {
            TerminalInput::Data(bytes) => bytes.contains(&0x03),
            TerminalInput::Text(text) => text.contains('\u{3}'),
            TerminalInput::Secret(_)
            | TerminalInput::SecretBytes(_)
            | TerminalInput::ControlLine(_)
            | TerminalInput::Resize(_) => false,
            TerminalInput::Pending(..) => unreachable!("tracking is attached below"),
        };
        if !matches!(message, TerminalInput::Resize(_)) {
            if !self.gate(id, interrupt)? {
                return Ok(());
            }
            // Ctrl+C, pressed again and again to stop a transfer, says
            // nothing of what comes next.
            if !interrupt {
                self.control(id)?.inputs.fetch_add(1, Ordering::Relaxed);
            }
        }
        let (input, delivery) = {
            let sessions = lock(&self.sessions);
            let entry = sessions.get(&id).ok_or(SessionError::NotFound(id))?;
            (
                entry.input.clone(),
                InputDelivery::reserve(&entry.control.pending_writes, false, None),
            )
        };
        input
            .send(message.with_delivery(delivery))
            .await
            .map_err(|_| SessionError::NotFound(id))
    }
}

/// What a waiting offer asks, as `SessionControl::transfer_waiting` keeps
/// it.
fn wants_code(waiting: Option<(u64, Wants)>) -> u8 {
    match waiting {
        None => 0,
        Some((_, Wants::Receive)) => 1,
        Some((_, Wants::Send)) => 2,
    }
}

/// A poisoned lock only means another thread panicked while holding it. The
/// map holds no invariant that a panic can break halfway, so keep using it.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Moves one session's output from the stream to the sink.
struct Pump<S> {
    id: SessionId,
    events: mpsc::Receiver<TerminalEvent>,
    sink: S,
    control: Arc<SessionControl>,
    terminator: Box<dyn Terminator>,
    batcher: OutputBatcher,
    flow: FlowControl,
    flush_interval: Duration,
    close_grace: Duration,
    last_flush: Option<Instant>,
    /// Set once the session is closed. A closing session drains its stream
    /// regardless of flow control, so the stream's reader can never block
    /// forever on a queue nobody reads.
    closing: bool,
    /// File transfers, where the session can carry one.
    transfer: Option<transfer::Transfer>,
    /// An agent's session holds its output until its screen model's tap is
    /// in, or [`AGENT_TAP_WAIT`] passed, or the session closed.
    awaiting_tap: bool,
}

enum Step {
    Continue,
    Stop,
}

impl<S: OutputSink> Pump<S> {
    async fn run(mut self) {
        // One timer, re-armed with `reset`, instead of a new future per loop.
        let timer = tokio::time::sleep(Duration::ZERO);
        tokio::pin!(timer);
        let mut timer_armed = false;
        let grace = tokio::time::sleep(Duration::ZERO);
        tokio::pin!(grace);
        // While files come: nothing from the host for a while.
        let idle = tokio::time::sleep(Duration::ZERO);
        tokio::pin!(idle);
        // An agent's session waits for its screen model's tap.
        let tap_wait = tokio::time::sleep(AGENT_TAP_WAIT);
        tokio::pin!(tap_wait);

        loop {
            let step = tokio::select! {
                biased;
                () = self.control.closed.notified(), if !self.closing => {
                    self.closing = true;
                    self.awaiting_tap = false;
                    self.terminator.terminate();
                    grace.as_mut().reset(Instant::now() + self.close_grace);
                    Step::Continue
                }
                () = self.control.agent_tap_set.notified(), if self.awaiting_tap => {
                    self.awaiting_tap = false;
                    Step::Continue
                }
                () = &mut tap_wait, if self.awaiting_tap => {
                    warn!(id = %self.id, "no screen model tap came; showing the output");
                    self.awaiting_tap = false;
                    Step::Continue
                }
                () = &mut grace, if self.closing => {
                    warn!(id = %self.id, "stream ignored termination; killing it and releasing the session");
                    self.terminator.kill();
                    self.finish(None);
                    Step::Stop
                }
                () = self.control.transfer_answered.notified(), if self.offered() => {
                    let answer = lock(&self.control.transfer_answer).take();
                    let shown = match (self.transfer.as_mut(), answer) {
                        (Some(transfer), Some((offer, answer))) => transfer.answer(offer, answer),
                        _ => Vec::new(),
                    };
                    self.rearm(idle.as_mut());
                    self.after_transfer(shown)
                }
                () = self.control.transfer_cancel.notified(), if self.transfer_busy() => {
                    let asked = self.control.transfer_cancel_offer.load(Ordering::Relaxed);
                    let shown = match self.transfer.as_mut() {
                        Some(transfer) if transfer.offer() == asked => transfer.cancel(),
                        _ => Vec::new(),
                    };
                    self.rearm(idle.as_mut());
                    self.after_transfer(shown)
                }
                () = self.control.transfer_drained.notified(), if self.transfer_sending() => {
                    let shown = self.transfer.as_mut().map(transfer::Transfer::drained).unwrap_or_default();
                    self.rearm(idle.as_mut());
                    self.after_transfer(shown)
                }
                () = &mut idle, if self.transfer_deadline().is_some() => {
                    let shown = self.transfer.as_mut().map(transfer::Transfer::timeout).unwrap_or_default();
                    self.rearm(idle.as_mut());
                    self.after_transfer(shown)
                }
                () = self.control.acked.notified() => {
                    let acked = self.control.acked_bytes.swap(0, Ordering::Relaxed);
                    if self.flow.record_ack(acked) == FlowSignal::Resume {
                        debug!(id = %self.id, "output resumed");
                    }
                    Step::Continue
                }
                () = &mut timer, if timer_armed => {
                    timer_armed = false;
                    self.flush()
                }
                // While paused, events stay in the bounded channel. The adapter's
                // reader then blocks, and the remote process blocks on its
                // terminal write.
                event = self.events.recv(), if self.accepting() && !self.awaiting_tap => {
                    let step = self.absorb_burst(event);
                    self.rearm(idle.as_mut());
                    if matches!(step, Step::Continue) && !self.batcher.is_empty() {
                        match self.flush_deadline() {
                            None => self.flush(),
                            Some(deadline) => {
                                timer.as_mut().reset(deadline);
                                timer_armed = true;
                                Step::Continue
                            }
                        }
                    } else {
                        step
                    }
                }
            };
            if matches!(step, Step::Stop) {
                return;
            }
        }
    }

    fn accepting(&self) -> bool {
        self.closing || !self.flow.is_paused()
    }

    fn offered(&self) -> bool {
        self.transfer
            .as_ref()
            .is_some_and(transfer::Transfer::offered)
    }

    fn transfer_deadline(&self) -> Option<Duration> {
        self.transfer
            .as_ref()
            .and_then(transfer::Transfer::deadline)
    }

    /// Restarts the transfer's timer from now, while it has one; a send's
    /// is fixed by when the host last moved it on.
    fn rearm(&self, idle: std::pin::Pin<&mut tokio::time::Sleep>) {
        if let Some(at) = self.transfer.as_ref().and_then(transfer::Transfer::due) {
            idle.reset(Instant::from_std(at));
        } else if let Some(after) = self.transfer_deadline() {
            idle.reset(Instant::now() + after);
        }
    }

    fn transfer_sending(&self) -> bool {
        self.transfer
            .as_ref()
            .is_some_and(transfer::Transfer::sending)
    }

    fn transfer_busy(&self) -> bool {
        self.transfer.as_ref().is_some_and(transfer::Transfer::busy)
    }

    /// Shows what a transfer gave back, and says whether keys may go in.
    fn after_transfer(&mut self, shown: Vec<u8>) -> Step {
        if let Some(transfer) = &mut self.transfer {
            self.control
                .transfer_offer
                .store(transfer.offer(), Ordering::Relaxed);
            self.control
                .transfer_waiting
                .store(wants_code(transfer.waiting()), Ordering::Release);
            lock(&self.control.recent).transferring = transfer.busy();
            transfer.announce();
        }
        if shown.is_empty() {
            return Step::Continue;
        }
        let step = self.show(shown);
        if matches!(step, Step::Continue) {
            self.flush()
        } else {
            step
        }
    }

    /// Handles `first` and every event already queued behind it, so a burst
    /// of small reads becomes one batch instead of one IPC message per read.
    fn absorb_burst(&mut self, first: Option<TerminalEvent>) -> Step {
        let mut next = first;
        loop {
            let step = match next {
                Some(TerminalEvent::Output(chunk)) => self.absorb_output(chunk),
                Some(TerminalEvent::Exited { code }) => {
                    self.finish(code);
                    Step::Stop
                }
                Some(TerminalEvent::Lost) => {
                    self.flush_output();
                    self.sink.send_lost();
                    Step::Stop
                }
                // In order with the output: the screen before it goes first.
                Some(TerminalEvent::Drawn) => {
                    let step = self.flush();
                    if !matches!(step, Step::Stop) {
                        self.sink.send_drawn();
                    }
                    step
                }
                // No exit report (a close, or the stream is gone): the pane shows the session
                // as closed, as it did for an exit without a status.
                Some(TerminalEvent::Closed) | None => {
                    self.finish(None);
                    Step::Stop
                }
            };
            if matches!(step, Step::Stop) || !self.accepting() {
                return step;
            }
            next = match self.events.try_recv() {
                Ok(event) => Some(event),
                Err(TryRecvError::Empty) => return Step::Continue,
                Err(TryRecvError::Disconnected) => None,
            };
        }
    }

    fn absorb_output(&mut self, chunk: Vec<u8>) -> Step {
        // A closed session keeps draining so the reader never blocks forever,
        // but once the view is behind, the rest is discarded: a process that
        // ignores hang-up must not flood the webview during the grace period.
        if self.closing && self.flow.is_paused() {
            return Step::Continue;
        }
        // A transfer's bytes go to the files, not to the view, the
        // recording, or the recent ring.
        let chunk = match self.transfer.as_mut() {
            Some(transfer) if !self.closing => {
                let shown = transfer.absorb(chunk);
                self.control
                    .transfer_offer
                    .store(transfer.offer(), Ordering::Relaxed);
                self.control
                    .transfer_waiting
                    .store(wants_code(transfer.waiting()), Ordering::Release);
                lock(&self.control.recent).transferring = transfer.busy();
                transfer.announce();
                shown
            }
            // Closing mid-transfer: the rest of the files goes nowhere.
            Some(transfer) if !transfer.idle() => return Step::Continue,
            _ => chunk,
        };
        self.show(chunk)
    }

    /// Output the view is to show: counted, kept in the recent ring, and
    /// batched.
    fn show(&mut self, chunk: Vec<u8>) -> Step {
        if chunk.is_empty() {
            return Step::Continue;
        }
        {
            // Counted under the ring's lock, so a reader of both sees the
            // same output.
            let mut recent = lock(&self.control.recent);
            self.control
                .received
                .fetch_add(chunk.len() as u64, Ordering::Relaxed);
            recent.push(&chunk);
        }
        for batch in self.batcher.push(chunk) {
            if matches!(self.deliver(batch), Step::Stop) {
                return Step::Stop;
            }
        }
        Step::Continue
    }

    /// `None` means flush now: the last flush was long enough ago that this
    /// output is likely interactive, such as a keystroke echo.
    fn flush_deadline(&self) -> Option<Instant> {
        let last = self.last_flush?;
        let deadline = last + self.flush_interval;
        (deadline > Instant::now()).then_some(deadline)
    }

    fn flush(&mut self) -> Step {
        match self.batcher.take() {
            Some(batch) => self.deliver(batch),
            None => Step::Continue,
        }
    }

    /// What the view is about to get, for a recording and an agent pane's
    /// screen model. O(1) under the lock; the taps run outside it.
    fn tap(&self, batch: &[u8]) {
        let taps = lock(&self.control.tap.0).both();
        for tap in taps.into_iter().flatten() {
            tap.output(batch);
        }
    }

    fn deliver(&mut self, batch: Vec<u8>) -> Step {
        self.tap(&batch);
        let len = batch.len();
        self.last_flush = Some(Instant::now());
        if self.sink.send_output(batch).is_err() {
            warn!(id = %self.id, "view closed; terminating session");
            self.terminator.terminate();
            return Step::Stop;
        }
        if self.flow.record_sent(len) == FlowSignal::Pause {
            debug!(id = %self.id, in_flight = self.flow.in_flight(), "output paused");
        }
        Step::Continue
    }

    fn finish(&mut self, code: Option<u32>) {
        self.flush_output();
        self.sink.send_exit(code);
    }

    fn flush_output(&mut self) {
        if let Some(batch) = self.batcher.take() {
            self.tap(&batch);
            let _ = self.sink.send_output(batch);
        }
    }
}

mod transfer;

#[cfg(test)]
mod tests;

// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Attach, create, rename and end by key (spec 6.4, 10-R2, ADR 0044).
//!
//! Every action is check, then act, and the act repeats the check inside the
//! server's own queue ([`verified_tmux_attach`], [`Guarded`]). A server that
//! restarts between the two answers `MISMATCH` and nothing happens.
//!
//! Open keys: one client holds a key at a time. [`TmuxSessions::attach`]
//! claims the key before it connects, so two attaches that overlap cannot
//! both open a client, and a key whose client ended is free again without
//! anyone telling the table. Each claim and lookup is O(1).

use super::*;
use crate::ports::SshConnection;

/// What holds a key.
#[derive(Debug, Clone, Copy)]
pub(super) enum Slot {
    /// An attach is under way: the claim that started it.
    Opening(u64),
    Control(ControlId),
    Pty(SessionId),
}

/// An attach to ask for.
#[derive(Debug, Clone)]
pub struct AttachRequest {
    pub key: SessionKey,
    /// The creation second kept beside the key, `None` only for a session
    /// this run created.
    pub witness: Option<u64>,
    pub size: TerminalSize,
}

/// How an attached session reaches the view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachedHow {
    /// A control client: the view shows each window's pane with
    /// `attach_pane`.
    Control(Opened),
    /// tmux's own client: one session streams to the sink given to attach.
    Pty(SessionId),
}

/// A session attached, with the key and witness the host just confirmed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attached {
    pub key: SessionKey,
    pub witness: u64,
    pub how: AttachedHow,
    /// For a Herdr terminal: its name and space, from the record the check
    /// verified. None for a tmux session.
    pub origin: Option<HerdrOrigin>,
    /// The session may mark where its first screen is complete
    /// ([`TerminalEvent::Drawn`]). A client that cannot say it (tmux before
    /// 3.2 on a PTY, a Herdr client) marks nothing. Even when true the mark
    /// may never come: tmux writes no synchronized-output marks to a client
    /// whose terminal-overrides take `Sync` away, and nothing on the stream
    /// tells that apart from a slow redraw. A pane waiting for a fresh screen
    /// therefore offers the person to take input once the attach's own
    /// output is shown, and a mark that comes opens it by itself.
    pub first_screen_mark: bool,
}

/// A Herdr terminal's name and the space its label names, as its verified
/// record says them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HerdrOrigin {
    pub session: String,
    pub space: Option<String>,
}

/// What a create got to, which outlives the call: a cancellation drops the
/// call, and what it knew is read from here. The caller owns it.
#[derive(Debug, Default)]
pub struct CreateProgress {
    /// The request was handed to the channel: the session may exist.
    sent: Arc<AtomicBool>,
    /// The host confirmed the session: its identity.
    made: StdMutex<Option<TmuxSessionIdentity>>,
}

impl CreateProgress {
    /// The create request went out and no identity came back: whether the
    /// session exists is not known.
    #[must_use]
    pub fn unconfirmed(&self) -> bool {
        self.sent.load(Ordering::SeqCst) && lock(&self.made).is_none()
    }

    /// The key and witness of the session the host confirmed, if it did.
    #[must_use]
    pub fn made(&self) -> Option<(SessionKey, u64)> {
        lock(&self.made)
            .as_ref()
            .map(|i| (i.key.clone(), i.created_seconds))
    }
}

/// What an End did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndOutcome {
    /// The server ran the kill. The record stays until a scan confirms.
    Requested,
    /// No server runs: the session is gone, and this call killed nothing.
    AlreadyGone,
}

/// A held claim on a key. Dropped before [`Claim::finish`], it frees the key:
/// a failed or cancelled attach leaves nothing behind.
pub(super) struct Claim<'a> {
    owner: &'a TmuxSessions,
    key: SessionKey,
    token: u64,
    settled: bool,
}

impl Claim<'_> {
    pub(super) fn finish(mut self, slot: Slot) {
        lock(&self.owner.open).insert(self.key.clone(), slot);
        self.settled = true;
    }
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        let mut open = lock(&self.owner.open);
        if matches!(open.get(&self.key), Some(Slot::Opening(t)) if *t == self.token) {
            open.remove(&self.key);
        }
    }
}

/// Most bytes held before the acknowledgement. A full redraw of a large
/// session is far below this; it only stops a host that floods the channel.
const MAX_BEFORE_ACKNOWLEDGEMENT: usize = 4 * 1024 * 1024;

/// How long the acknowledgement may take, from the first byte of output.
const ACKNOWLEDGEMENT_TIME: Duration = if cfg!(test) {
    Duration::from_millis(400)
} else {
    Duration::from_secs(10)
};

impl TmuxSessions {
    fn is_live(&self, slot: Slot) -> bool {
        match slot {
            Slot::Opening(_) => true,
            Slot::Control(id) => lock(&self.controls)
                .get(&id)
                .is_some_and(|c| !c.outgoing.is_closed() && !c.closing.load(Ordering::SeqCst)),
            Slot::Pty(id) => self.sessions.meta(id).is_ok(),
        }
    }

    /// Takes `key` for one attach, or says it is held. A held slot whose
    /// client ended counts as free. O(1).
    pub(super) fn claim(&self, key: &SessionKey) -> Result<Claim<'_>, TmuxError> {
        let mut open = lock(&self.open);
        if let Some(slot) = open.get(key).copied() {
            if self.is_live(slot) {
                return Err(TmuxError::AlreadyOpen);
            }
            open.remove(key);
        }
        let token = self.claims.fetch_add(1, Ordering::Relaxed);
        open.insert(key.clone(), Slot::Opening(token));
        Ok(Claim {
            owner: self,
            key: key.clone(),
            token,
            settled: false,
        })
    }

    /// Whether a client holds `key` now.
    #[must_use]
    pub fn is_open(&self, key: &SessionKey) -> bool {
        lock(&self.open)
            .get(key)
            .copied()
            .is_some_and(|slot| self.is_live(slot))
    }

    /// Attaches the session `request.key` names, after the host's server
    /// confirmed its instance, its id and its creation second. Control mode
    /// when the session allows it, else tmux's own client on a PTY that
    /// streams to `sink`; the choice is made again at every attach.
    ///
    /// Never runs `new-session`. A key that is open already is refused with
    /// [`TmuxError::AlreadyOpen`] before any channel opens.
    ///
    /// # Errors
    /// [`TmuxError::Changed`] when the instance, the id or the witness differ,
    /// [`TmuxError::CheckFailed`] when the host could not be asked.
    #[expect(clippy::too_many_arguments, reason = "one attach, one connection")]
    pub async fn attach(
        &self,
        dial: DialPermit<'_>,
        login: &Login,
        request: AttachRequest,
        prompter: Arc<dyn Prompter>,
        topology: impl TopologySink,
        sink: impl OutputSink,
        access: &SshHosts,
    ) -> Result<Attached, TmuxError> {
        if request.key.host != HostRef::Saved(login.host.clone()) {
            return Err(TmuxError::WrongHost);
        }
        let claim = self.claim(&request.key)?;
        let revoked = dial.revoked();
        let connection = dial
            .connect(login, prompter, Arc::clone(&login.credentials), false)
            .await?;
        let attach = self.attach_on(&connection, login, request, topology, sink, access);
        tokio::select! {
            biased;
            () = revoked => Err(ConnectError::HostDisabled.into()),
            () = login.sign_in_changed() => Err(ConnectError::LoginChanged.into()),
            result = attach => {
                let attached = result?;
                claim.finish(match &attached.how {
                    AttachedHow::Control(opened) => Slot::Control(opened.control),
                    AttachedHow::Pty(session) => Slot::Pty(*session),
                });
                Ok(attached)
            }
        }
    }

    /// Makes a detached session and attaches it. Never `-A`: a name that
    /// exists fails with [`TmuxError::NameTaken`].
    ///
    /// # Errors
    /// [`TmuxError::TooOld`] before tmux 3.2, [`TmuxError::NameTaken`], and
    /// the errors of [`attach`](Self::attach).
    #[expect(clippy::too_many_arguments, reason = "one create, one connection")]
    pub async fn create(
        &self,
        dial: DialPermit<'_>,
        login: &Login,
        name: &SessionName,
        folder: Option<&str>,
        token: &str,
        size: TerminalSize,
        prompter: Arc<dyn Prompter>,
        topology: impl TopologySink,
        sink: impl OutputSink,
        access: &SshHosts,
        progress: &CreateProgress,
    ) -> Result<Attached, TmuxError> {
        // A request the host would refuse goes nowhere, not even to look.
        crate::host_access::check_create_request(token, folder)?;
        let revoked = dial.revoked();
        let connection = dial
            .connect(login, prompter, Arc::clone(&login.credentials), false)
            .await?;
        // Set once the host confirmed the session exists. Every failure after
        // that point carries it, so a retry attaches and never creates again.
        let made = &progress.made;
        // Set the moment the request is handed to the channel, by the
        // operation, and read by the race below when it loses.
        let sent = Arc::clone(&progress.sent);
        let create = async {
            // Before anything is made, look for what an earlier try with this
            // token made and lost the reply of: a session that exists is
            // attached, and only one verified absent is created. A host that
            // cannot be asked gives an error and no create.
            let found = access
                .find_created_tmux_session(&login.host, &connection, token)
                .await?;
            let identity = match found {
                Some(identity) => identity,
                None => match access
                    .create_tmux_session(&login.host, &connection, name, folder, token, &sent)
                    .await
                {
                    Ok(identity) => identity,
                    // The reply was lost or cannot be read: the session may
                    // exist. Ask again; what cannot be settled stays the error.
                    Err(
                        error @ (TmuxError::CheckFailed(_)
                        | TmuxError::Refused(_)
                        | TmuxError::Unconfirmed),
                    ) => {
                        match access
                            .find_created_tmux_session(&login.host, &connection, token)
                            .await
                        {
                            Ok(Some(identity)) => identity,
                            _ => return Err(error),
                        }
                    }
                    Err(error) => return Err(error),
                },
            };
            *lock(made) = Some(identity.clone());
            // The create is settled. What follows is an attach, which names
            // its own interruption and keeps the key, so a revocation from
            // here on is not "unconfirmed": the session is known.
            sent.store(false, Ordering::SeqCst);
            let claim = self.claim(&identity.key)?;
            let request = AttachRequest {
                key: identity.key,
                witness: Some(identity.created_seconds),
                size,
            };
            let attached = self
                .attach_on(&connection, login, request, topology, sink, access)
                .await?;
            claim.finish(match &attached.how {
                AttachedHow::Control(opened) => Slot::Control(opened.control),
                AttachedHow::Pty(session) => Slot::Pty(*session),
            });
            Ok(attached)
        };
        let result = interruptible(&sent, revoked, login, create).await;
        match (result, lock(made).clone()) {
            (Err(cause), Some(identity)) => Err(TmuxError::Created {
                key: identity.key,
                witness: identity.created_seconds,
                cause: Box::new(cause),
            }),
            (result, _) => result,
        }
    }

    /// Renames the session in the server that holds it. The server evaluates
    /// the key and the witness, so another session never takes the name.
    ///
    /// # Errors
    /// [`TmuxError::Changed`] with [`Change::Mismatch`] when the guard failed,
    /// [`TmuxError::Unconfirmed`] when the answer is not one of the documented
    /// ones.
    #[expect(clippy::too_many_arguments, reason = "one rename, one connection")]
    pub async fn rename(
        &self,
        dial: DialPermit<'_>,
        login: &Login,
        key: &SessionKey,
        witness: u64,
        name: SessionName,
        prompter: Arc<dyn Prompter>,
        access: &SshHosts,
    ) -> Result<(), TmuxError> {
        let acted = self
            .guarded(
                dial,
                login,
                key,
                witness,
                Guarded::Rename(name),
                prompter,
                access,
            )
            .await?;
        match acted {
            Acted::Done => Ok(()),
            Acted::Mismatch => Err(TmuxError::Changed(Change::Mismatch)),
            Acted::NoServer => Err(TmuxError::Changed(Change::NotRunning)),
            Acted::Unclear => Err(TmuxError::Unconfirmed),
        }
    }

    /// Ends the session in the server that holds it, bound to the verified
    /// instance and witness, in one invocation. A call whose outcome is not
    /// one of the documented ones is never repeated: the view shows "not
    /// confirmed" and a scan decides.
    ///
    /// # Errors
    /// [`TmuxError::Changed`] with [`Change::Mismatch`]: nothing was ended.
    /// [`TmuxError::Unconfirmed`]: the command may or may not have run.
    pub async fn end(
        &self,
        dial: DialPermit<'_>,
        login: &Login,
        key: &SessionKey,
        witness: u64,
        prompter: Arc<dyn Prompter>,
        access: &SshHosts,
    ) -> Result<EndOutcome, TmuxError> {
        let acted = self
            .guarded(dial, login, key, witness, Guarded::End, prompter, access)
            .await?;
        match acted {
            Acted::Done => Ok(EndOutcome::Requested),
            Acted::NoServer => Ok(EndOutcome::AlreadyGone),
            Acted::Mismatch => Err(TmuxError::Changed(Change::Mismatch)),
            Acted::Unclear => Err(TmuxError::Unconfirmed),
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "one guarded command on one lease"
    )]
    async fn guarded(
        &self,
        dial: DialPermit<'_>,
        login: &Login,
        key: &SessionKey,
        witness: u64,
        action: Guarded,
        prompter: Arc<dyn Prompter>,
        access: &SshHosts,
    ) -> Result<Acted, TmuxError> {
        if key.host != HostRef::Saved(login.host.clone()) {
            return Err(TmuxError::WrongHost);
        }
        let revoked = dial.revoked();
        let connection = dial
            .connect(login, prompter, Arc::clone(&login.credentials), false)
            .await?;
        let identity = TmuxSessionIdentity {
            key: key.clone(),
            created_seconds: witness,
        };
        let sent = Arc::new(AtomicBool::new(false));
        interruptible(
            &sent,
            revoked,
            login,
            access.run_guarded_tmux(&login.host, &connection, &identity, &action, &sent),
        )
        .await
    }

    async fn attach_on(
        &self,
        connection: &Arc<dyn SshConnection>,
        login: &Login,
        request: AttachRequest,
        topology: impl TopologySink,
        sink: impl OutputSink,
        access: &SshHosts,
    ) -> Result<Attached, TmuxError> {
        let probe = access
            .probe_tmux_session(&login.host, connection, &request.key, request.witness)
            .await?;
        let (key, created) = (request.key.clone(), probe.created);
        match self
            .attach_probed(connection, login, request, probe, topology, sink)
            .await
        {
            Err(
                error @ (TmuxError::AttachUnavailable(_)
                | TmuxError::Ended
                | TmuxError::NotStarted
                | TmuxError::Changed(Change::Mismatch)),
            ) => {
                // The client did not come up after a probe that found the
                // session. Ask once more: only a server that is gone, or not
                // the same, or a session that ended, is evidence of that.
                // Anything the check cannot settle stays the plain failure
                // and offers Try again.
                match access
                    .probe_tmux_session(&login.host, connection, &key, Some(created))
                    .await
                {
                    Err(
                        evidence @ TmuxError::Changed(
                            Change::NotRunning
                            | Change::Gone
                            | Change::InstanceChanged
                            | Change::WitnessChanged,
                        ),
                    ) => Err(evidence),
                    _ => Err(error),
                }
            }
            other => other,
        }
    }

    async fn attach_probed(
        &self,
        connection: &Arc<dyn SshConnection>,
        login: &Login,
        request: AttachRequest,
        probe: tauminus_domain::Probe,
        topology: impl TopologySink,
        sink: impl OutputSink,
    ) -> Result<Attached, TmuxError> {
        let identity = TmuxSessionIdentity {
            key: request.key.clone(),
            created_seconds: probe.created,
        };
        let utf8 = login.target.session.encoding == Encoding::Utf8;
        let attached = |how, first_screen_mark| Attached {
            key: request.key.clone(),
            witness: probe.created,
            how,
            origin: None,
            first_screen_mark,
        };
        if choose_path(probe.version, utf8, &probe.window_panes) == AttachPath::Control {
            let command = verified_tmux_attach(&identity, Attach::Control).ok_or_else(|| {
                TmuxError::CheckFailed("The session identity is not a tmux one.".into())
            })?;
            let stream = tokio::time::timeout(ANSWER, connection.open_control(&command))
                .await
                .map_err(|_| TmuxError::CheckFailed("The host did not answer.".into()))??;
            match self
                .open_client(login, request.size, topology, stream, true)
                .await
            {
                Ok(opened) => return Ok(attached(AttachedHow::Control(opened), true)),
                // A window was split, or tmux changed its mind about the
                // version, between the probe and the attach: the session
                // opens with tmux's own client, again verified.
                Err(TmuxError::Split | TmuxError::Version(_)) => {}
                Err(error) => return Err(error),
            }
        }
        let nonce = attach_nonce();
        // tmux 3.2 and later mark where the client's redraw ends.
        let sync = probe.version.is_some_and(|v| v >= TmuxVersion::MIN);
        let command = verified_tmux_attach(
            &identity,
            Attach::Pty {
                utf8,
                nonce: &nonce,
                sync,
            },
        )
        .ok_or_else(|| TmuxError::CheckFailed("The session identity is not a tmux one.".into()))?;
        let slot = self.sessions.reserve()?;
        let mut options = login.target.session.clone();
        options.command = Some(command);
        let stream = tokio::time::timeout(ANSWER, connection.open_shell(request.size, &options))
            .await
            .map_err(|_| TmuxError::CheckFailed("The host did not answer.".into()))??;
        let (stream, marked) = confirm_client(
            stream,
            &attach_acknowledgement(&nonce),
            &attach_refusal(&nonce),
            sync.then(|| attach_start(&nonce)).as_deref(),
        )
        .await?;
        let session = self.sessions.attach(
            slot,
            stream,
            sink,
            SessionMeta {
                kind: SessionKind::Ssh,
                host: Some(login.saved()),
                transfers: false,
            },
        );
        Ok(attached(AttachedHow::Pty(session), marked))
    }
}

/// Runs `operation` against the revocation of its host and the change of its
/// login. `sent` is the operation's own dispatch cell: once the request was
/// handed to the channel the command may have run, so losing the race to a
/// revocation then is [`TmuxError::Unconfirmed`], never `HostDisabled` or
/// `LoginChanged`, which say that nothing happened. Before the dispatch they
/// are what they say. The cell is shared, so the branch that wins cannot
/// forget what the operation did. ADR 0044, "Interrupted End".
async fn interruptible<T>(
    sent: &AtomicBool,
    revoked: impl Future<Output = ()>,
    login: &Login,
    operation: impl Future<Output = Result<T, TmuxError>>,
) -> Result<T, TmuxError> {
    let interrupted = |cause: ConnectError| {
        if sent.load(Ordering::SeqCst) {
            TmuxError::Unconfirmed
        } else {
            cause.into()
        }
    };
    tokio::select! {
        biased;
        () = revoked => Err(interrupted(ConnectError::HostDisabled)),
        () = login.sign_in_changed() => Err(interrupted(ConnectError::LoginChanged)),
        result = operation => result,
    }
}

/// Ends a stream that was never handed on.
pub(super) struct Unconfirmed(pub(super) Option<Box<dyn Terminator>>);

impl Drop for Unconfirmed {
    fn drop(&mut self) {
        if let Some(terminator) = self.0.take() {
            terminator.terminate();
        }
    }
}

/// Waits for this attempt's own word from the guarded command on a PTY: the
/// acknowledgement the server's shell writes to this terminal after the
/// attach succeeded (`acknowledgement`), or the refusal it writes when the
/// guard failed (`refusal`). Both carry the attempt's nonce, so a greeting, an
/// echo, an escape sequence or another client's output decides nothing. The
/// nonce is in the host's process list while the command runs, so another
/// account there could forge the marker: it is not authentication. It tells
/// this attempt's outcome apart from accidental output, and tmux enforces the
/// guard.
///
/// The acknowledgement is written by a process of its own, after tmux began
/// to draw, so a full redraw may come first and is no sign of failure. What
/// comes before is held, up to [`MAX_BEFORE_ACKNOWLEDGEMENT`] bytes, which
/// exists to stop a flood and not to judge a redraw, and for at most
/// [`ACKNOWLEDGEMENT_TIME`] from the first byte. Each chunk is searched
/// together with the tail of the held bytes, so a marker split across chunks
/// is found. Confirmed, everything but the marker goes on to the view in
/// order; refused, or failed, none of it is shown.
///
/// With `start`, the marker the outer shell writes right before it runs a
/// client that has the `sync` feature, the stream marks its first screen
/// ([`TerminalEvent::Drawn`]) right where tmux ends its redraw
/// ([`RedrawEnd`]), which may be before or after the acknowledgement. Only
/// what follows the start is searched: a banner or a shell's startup output
/// before tmux ran may hold a synchronized pair of its own. The start
/// marker is not shown. Gives whether the stream marks its first screen:
/// not without `start` (an older tmux says nowhere where its redraw ends),
/// nor when no start came before the acknowledgement.
///
/// # Errors
/// [`Change::Mismatch`] for the refusal, [`TmuxError::AttachUnavailable`] for
/// a stream that ends, stays silent, runs out of time or bytes, or floods.
pub(super) async fn confirm_client(
    stream: TerminalStream,
    acknowledgement: &[u8],
    refusal: &[u8],
    start: Option<&[u8]>,
) -> Result<(TerminalStream, bool), TmuxError> {
    let TerminalStream {
        input,
        mut events,
        terminator,
    } = stream;
    let guard = Unconfirmed(Some(terminator));
    let mut held: Vec<u8> = Vec::new();
    let marker = acknowledgement;
    let mut deadline: Option<tokio::time::Instant> = None;
    let greeting_end;
    loop {
        // Before the first byte the host has ANSWER to say anything; from it
        // on, the acknowledgement has the budget.
        let wait = deadline.map_or(ANSWER, |d| {
            d.saturating_duration_since(tokio::time::Instant::now())
        });
        let event = tokio::time::timeout(wait, events.recv())
            .await
            .map_err(|_| TmuxError::AttachUnavailable("tmux did not answer.".into()))?;
        match event {
            Some(TerminalEvent::Output(bytes)) => {
                deadline.get_or_insert_with(|| tokio::time::Instant::now() + ACKNOWLEDGEMENT_TIME);
                // The last bytes of what is held may start a marker that this
                // chunk finishes: search from there.
                let from = held
                    .len()
                    .saturating_sub(marker.len().max(refusal.len()).saturating_sub(1));
                held.extend_from_slice(&bytes);
                // This attempt's own refusal, wherever it is: a greeting that
                // starts with the word is nothing, the nonce is the proof.
                if find(&held[from..], refusal).is_some() {
                    return Err(TmuxError::Changed(Change::Mismatch));
                }
                if let Some(at) = find(&held[from..], marker) {
                    greeting_end = from + at;
                    break;
                }
                if held.len() > MAX_BEFORE_ACKNOWLEDGEMENT {
                    return Err(TmuxError::AttachUnavailable(
                        "tmux sent too much before it attached.".into(),
                    ));
                }
            }
            // Not sent before the acknowledgement; the client's own is below.
            Some(TerminalEvent::Drawn) => {}
            // The link dropped, which is not the person cancelling.
            Some(TerminalEvent::Lost) => {
                return Err(TmuxError::CheckFailed(
                    "The connection to the host was lost before tmux attached.".into(),
                ));
            }
            // Ended before it said so: a diagnostic is not an attach.
            Some(TerminalEvent::Exited { .. } | TerminalEvent::Closed) | None => {
                return Err(TmuxError::AttachUnavailable(
                    "tmux ended before it attached.".into(),
                ));
            }
        }
    }
    // Decided: what came before the acknowledgement and what followed it go
    // on to the view, the acknowledgement itself not. tmux's output begins
    // at the start marker, which is not shown either: only from there on is
    // a redraw's end looked for.
    let after = greeting_end + marker.len();
    let started =
        start.and_then(|start| find(&held[..greeting_end], start).map(|at| (at, at + start.len())));
    let (login, mut shown) = match started {
        Some((at, end)) => (held[..at].to_vec(), held[end..greeting_end].to_vec()),
        None => (Vec::new(), held[..greeting_end].to_vec()),
    };
    shown.extend_from_slice(&held[after..]);
    let scoped = started.is_some();
    let mut guard = guard;
    let terminator = guard.0.take();
    let (forward, relayed) = mpsc::channel(64);
    tokio::spawn(async move {
        if !login.is_empty() && forward.send(TerminalEvent::Output(login)).await.is_err() {
            return;
        }
        let mut redraw = scoped.then(RedrawEnd::default);
        if !shown.is_empty() && !relay(&forward, &mut redraw, shown).await {
            return;
        }
        while let Some(event) = events.recv().await {
            let sent = match event {
                TerminalEvent::Output(bytes) => relay(&forward, &mut redraw, bytes).await,
                other => forward.send(other).await.is_ok(),
            };
            if !sent {
                return;
            }
        }
    });
    Ok((
        TerminalStream {
            input,
            events: relayed,
            terminator: terminator.unwrap_or_else(|| Box::new(NoTerminator)),
        },
        scoped,
    ))
}

/// Where `needle` first occurs in `haystack`. O(n m).
fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Synchronized-output starts and ends, in both forms tmux has written: a
/// DCS (`ESC P = 1 s ESC \`, tmux 3.2 and 3.3) and mode 2026.
const SYNC_STARTS: [&[u8]; 2] = [b"\x1bP=1s\x1b\\", b"\x1b[?2026h"];
const SYNC_ENDS: [&[u8]; 2] = [b"\x1bP=2s\x1b\\", b"\x1b[?2026l"];
const SYNC_LONGEST: usize = 8;

/// Finds where tmux's own client ends the redraw it draws on attach: the
/// first synchronized-output end after a start. tmux brackets a client's
/// full redraw with them once the client has the `sync` feature, starts that
/// redraw only once what it queued before has gone out, and writes no pane
/// update to a client whose redraw is pending. So the first end is that of
/// the first screen, in the terminal's own byte order, wherever the
/// acknowledgement falls. Each chunk is searched with the tail of the last,
/// so a mark split across chunks is found. O(n) per chunk.
#[derive(Default)]
pub(super) struct RedrawEnd {
    started: bool,
    tail: Vec<u8>,
}

impl RedrawEnd {
    /// Feeds the next chunk: the offset in it right after the redraw's end,
    /// once it is there.
    pub(super) fn feed(&mut self, chunk: &[u8]) -> Option<usize> {
        let mut seen = std::mem::take(&mut self.tail);
        let skip = seen.len();
        seen.extend_from_slice(chunk);
        let mut from = 0;
        if !self.started
            && let Some((at, len)) = first_of(&seen, &SYNC_STARTS)
        {
            self.started = true;
            from = at + len;
        }
        if self.started
            && let Some((at, len)) = first_of(&seen[from..], &SYNC_ENDS)
        {
            return Some((from + at + len).saturating_sub(skip));
        }
        let keep = seen.len().saturating_sub(SYNC_LONGEST - 1);
        self.tail = seen.split_off(keep);
        None
    }
}

/// The first of `needles` in `haystack`: where, and its length.
fn first_of(haystack: &[u8], needles: &[&[u8]]) -> Option<(usize, usize)> {
    needles
        .iter()
        .filter_map(|needle| find(haystack, needle).map(|at| (at, needle.len())))
        .min()
}

/// Sends `bytes` on, and the first screen's mark right after the redraw's
/// end when it is in them. `false` once the view is gone.
async fn relay(
    forward: &mpsc::Sender<TerminalEvent>,
    redraw: &mut Option<RedrawEnd>,
    bytes: Vec<u8>,
) -> bool {
    let Some(end) = redraw.as_mut().and_then(|r| r.feed(&bytes)) else {
        return forward.send(TerminalEvent::Output(bytes)).await.is_ok();
    };
    *redraw = None;
    let (screen, rest) = bytes.split_at(end);
    forward
        .send(TerminalEvent::Output(screen.to_vec()))
        .await
        .is_ok()
        && forward.send(TerminalEvent::Drawn).await.is_ok()
        && (rest.is_empty()
            || forward
                .send(TerminalEvent::Output(rest.to_vec()))
                .await
                .is_ok())
}

/// A nonce for one attach: 128 bits from the process's randomly keyed
/// hasher, a counter and the clock. It is sent to the host inside the command,
/// where it can be read, and never reused.
fn attach_nonce() -> String {
    use std::fmt::Write as _;
    use std::hash::{BuildHasher as _, Hasher as _};
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let count = COUNT.fetch_add(1, Ordering::Relaxed);
    let mut out = String::with_capacity(32);
    for lane in 0_u8..2 {
        let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
        hasher.write_u8(lane);
        hasher.write_u64(count);
        hasher.write_u128(nanos);
        let _ = write!(out, "{:016x}", hasher.finish());
    }
    out
}

pub(super) struct NoTerminator;

impl Terminator for NoTerminator {
    fn terminate(&self) {}
}

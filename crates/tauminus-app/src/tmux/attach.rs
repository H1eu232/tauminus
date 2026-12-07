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

use super::screen_check::{Piece, SIGNAL_WAIT, Scan, ScreenCheck, Sentinel};
use super::*;
use crate::host_access::AgentMarks;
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
    /// The session runs an agent: it attaches with agent forwarding off whatever
    /// the host's setting, and every stream of it is flagged so no password is
    /// filled into it (spec 27-R8, ADR 0038). Control mode carries it where it
    /// can (the agent's pane is a stream of its own, told by its launch tag),
    /// and tmux's own client on a PTY where it cannot. The backend decides this
    /// from its records of agent sessions, never from the view.
    pub agent: bool,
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
    /// The session itself carries `TAUMINUS_AGENT`: a start made it, by this app
    /// or an earlier run. This is the one fact that lets a PTY stream of the
    /// session own a record by the session's key. A session that is protected as
    /// an agent's only because a tagged pane sits in it (a pane moved in from
    /// another session) is not marked: it owns nothing, and the pane's own
    /// record, if it has one, keeps following the pane.
    pub session_marked: bool,
    /// The launch key the session's own marker holds: a start sets
    /// `TAUMINUS_AGENT` to the key of the agent it made. `None` when the marker is
    /// absent or holds anything but a key. The restart discovery binds a pane to
    /// the session only when the pane's tag has this key.
    pub session_key: Option<tauminus_domain::agent_launch::LaunchToken>,
    /// The agent CLI the session's own `TAUMINUS_AGENT_CLI` names: a start sets it
    /// to the closed id of the CLI it launched. `None` for a session an earlier
    /// version started, and for anything in the variable that is not one id of the
    /// closed list. The restart discovery gives it to the restored row.
    pub session_cli: Option<tauminus_domain::agent_launch::AgentCli>,
    /// The panes of the session that are an agent's launch pane at the attach: a
    /// tag `<launch key>:<pid>` whose pid is the pane's own process, with the
    /// attached session as the server's. Read in the same listing as the tags. A
    /// PTY shows whichever window is selected, so this says nothing of what the
    /// stream shows: it is used only to tell a marked session that still holds its
    /// agent from one that holds a shell (the restart discovery).
    pub launches: Vec<PaneLaunch>,
    /// For a Herdr terminal: its name and space, from the record the check
    /// verified. None for a tmux session.
    pub origin: Option<HerdrOrigin>,
    /// The session may mark where its first screen is complete
    /// ([`TerminalEvent::Drawn`]). A client that cannot say it (tmux before
    /// 3.2 on a PTY, a Herdr client) marks nothing. Even when true the mark
    /// may never come: tmux writes no synchronized-output marks to a client
    /// whose terminal-overrides take `Sync` away, and nothing on the stream
    /// tells that apart from a slow redraw. A pane waiting for a fresh screen
    /// keeps its lock until the mark, or until its [`ScreenProof`] verifies
    /// that a whole screen is in. A client with neither stays read only in
    /// that pane.
    pub first_screen_mark: bool,
    /// How the view can verify a whole screen when the mark does not come.
    pub proof: ScreenProof,
}

/// How a view verifies that a client's whole screen is in, besides the
/// client's own mark. A tmux client and a Herdr client each have at most
/// one way, so this is one value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenProof {
    /// Nothing besides the mark: a control client, or a client whose shell
    /// named no terminal.
    None,
    /// tmux's own client on a PTY that a screen check can ask for a complete
    /// screen ([`TmuxSessions::check_screen`]): the stream then marks it
    /// ([`TerminalEvent::Drawn`]) when tmux's token comes. A Herdr client
    /// cannot be asked: its core writes nothing to a viewer that ends a
    /// paint.
    Check,
    /// A Herdr client whose terminal's screen can be read as its core paints
    /// it for a new observer ([`TmuxSessions::read_herdr_screen`]). The view
    /// compares that screen with its own: a match verifies a whole screen,
    /// at a time after the read was asked for.
    Read,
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
                    .create_tmux_session(
                        &login.host,
                        &connection,
                        name,
                        folder,
                        token,
                        None,
                        login.target.session.shell.as_ref(),
                        &sent,
                        None,
                    )
                    .await
                {
                    Ok((identity, _)) => identity,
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
                agent: false,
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
        let result = interruptible(&sent, revoked, login.sign_in_changed(), create).await;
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
            login.sign_in_changed(),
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
        // An agent's session is told by its marker and by its panes' tags, read
        // in one listing whether or not this run started it: the backend's
        // records are in memory and a restart empties them, and a pane that the
        // launch wrapper tagged keeps its tag when tmux moves it into another
        // session (`move-pane`, `join-pane`, `break-pane`), where the session's
        // own marker is not. Any tagged pane makes the whole attach an agent's
        // (no fill into any pane of the session, and the agent flag on every
        // stream), whichever way it is carried. A pane that no launch wrapper tagged is a plain pane
        // wherever it is, and an agent a user started in it by hand cannot be told
        // from a shell: it gets the plain pane's rules. The read is of the panes
        // at the attach: a pane joined into a session that a PTY client already
        // shows is not seen until the next attach, since that client is one
        // terminal and the app has no per-pane view of it. A control client reads
        // each pane's tag as the pane is registered (`attach_window`), so it sees
        // a join.
        let identity = TmuxSessionIdentity {
            key: request.key.clone(),
            created_seconds: probe.created,
        };
        let marks = access
            .agent_marks(&login.host, connection, &identity)
            .await?;
        let request = AttachRequest {
            agent: request.agent || marks.agent(),
            ..request
        };
        match self
            .attach_probed(connection, login, request, probe, &marks, topology, sink)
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

    #[expect(
        clippy::too_many_arguments,
        reason = "one attach and what its probe and its marks found"
    )]
    async fn attach_probed(
        &self,
        connection: &Arc<dyn SshConnection>,
        login: &Login,
        request: AttachRequest,
        probe: tauminus_domain::Probe,
        marks: &AgentMarks,
        topology: impl TopologySink,
        sink: impl OutputSink,
    ) -> Result<Attached, TmuxError> {
        let identity = TmuxSessionIdentity {
            key: request.key.clone(),
            created_seconds: probe.created,
        };
        let utf8 = login.target.session.encoding == Encoding::Utf8;
        let attached = |how, first_screen_mark, proof| Attached {
            key: request.key.clone(),
            witness: probe.created,
            how,
            session_marked: marks.session,
            session_key: marks
                .session_key
                .as_deref()
                .and_then(|key| tauminus_domain::agent_launch::LaunchToken::parse(key).ok()),
            session_cli: marks.session_cli,
            launches: marks
                .launches
                .iter()
                .filter_map(|(key, pane)| {
                    Some(PaneLaunch {
                        server: request.key.clone(),
                        agent: tauminus_domain::agent_launch::LaunchToken::parse(key).ok()?,
                        pane: *pane,
                    })
                })
                .collect(),
            origin: None,
            first_screen_mark,
            proof,
        };
        // Control mode when the session allows it, an agent's session too: each pane
        // a control client shows is a stream of its own, bound to that pane, so
        // the agent's pane can be told by its launch tag and joins its record, and
        // an agent session is not one full tmux view that shows whichever window
        // is selected. Where control mode is not possible (tmux before 3.2, a
        // character set that is not UTF-8, a window split in panes) tmux's own
        // client on a PTY carries it, protected and with no screen status.
        if choose_path(probe.version, utf8, &probe.window_panes) == AttachPath::Control {
            let command = verified_tmux_attach(
                &identity,
                Attach::Control {
                    agent: request.agent,
                },
            )
            .ok_or_else(|| {
                TmuxError::CheckFailed("The session identity is not a tmux one.".into())
            })?;
            let stream = tokio::time::timeout(ANSWER, connection.open_control(&command))
                .await
                .map_err(|_| TmuxError::CheckFailed("The host did not answer.".into()))??;
            match self
                .open_client(login, request.size, topology, stream, true, request.agent)
                .await
            {
                Ok(opened) => {
                    self.set_server(opened.control, request.key.clone());
                    return Ok(attached(
                        AttachedHow::Control(opened),
                        true,
                        ScreenProof::None,
                    ));
                }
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
                agent: request.agent,
            },
        )
        .ok_or_else(|| TmuxError::CheckFailed("The session identity is not a tmux one.".into()))?;
        let slot = self.sessions.reserve()?;
        let stream = open_client_shell(connection, login, &request, command).await?;
        let confirmed = confirm_client(
            stream,
            &attach_acknowledgement(&nonce),
            &attach_refusal(&nonce),
            Some(&attach_start(&nonce)),
            sync,
        )
        .await?;
        let session = self.sessions.attach(
            slot,
            confirmed.stream,
            sink,
            SessionMeta {
                kind: SessionKind::Ssh,
                host: Some(login.saved()),
                transfers: false,
                agent: request.agent,
                // Whatever the attach found, this client shows whichever pane is
                // active later: see `SessionMeta::tmux_client`.
                tmux_client: true,
                software_flow: false,
            },
        );
        let proof = self.keep_check(session, identity, confirmed.client);
        Ok(attached(AttachedHow::Pty(session), confirmed.marked, proof))
    }

    /// Keeps the screen check of a PTY client whose start marker named its
    /// terminal, and forgets those whose stream ended. [`ScreenProof::Check`]
    /// when `session` has one. O(n) in the clients open.
    fn keep_check(
        &self,
        session: SessionId,
        identity: TmuxSessionIdentity,
        client: Option<(String, Arc<Sentinel>)>,
    ) -> ScreenProof {
        let Some((tty, sentinel)) = client else {
            return ScreenProof::None;
        };
        let mut checks = lock(&self.checks);
        checks.retain(|_, check| !check.ended());
        checks.insert(session, Arc::new(ScreenCheck::new(identity, tty, sentinel)));
        ScreenProof::Check
    }

    /// Asks tmux to draw the whole screen of `session`'s client again and
    /// marks it drawn once a title only tmux can write comes after all of
    /// that redraw ([`screen_check`](super::screen_check)): it reads which
    /// title options the session sets itself, sets the first nonce with the
    /// redraw, and the second once the stream showed the first. A title that
    /// does not come within [`SIGNAL_WAIT`] ends the check with nothing
    /// marked, and the caller asks again. Whatever happens after the first
    /// nonce was sent, the title options are put back as they were. Checks
    /// of one tmux session take turns, as its title options are the
    /// session's. Only the latest check's nonces count. Runs on
    /// `connection`, the live one of the session's host, each invocation
    /// carrying the server's and the session's identity.
    ///
    /// # Errors
    /// [`TmuxError::Refused`] when `session` is no PTY client with a check,
    /// [`TmuxError::Changed`] when the server or the session is not the one
    /// attached, [`TmuxError::CheckFailed`] when the host could not be asked.
    pub async fn check_screen(
        &self,
        connection: &Arc<dyn SshConnection>,
        login: &Login,
        session: SessionId,
        access: &SshHosts,
    ) -> Result<(), TmuxError> {
        let check = {
            let checks = lock(&self.checks);
            checks
                .get(&session)
                .filter(|check| !check.ended())
                .cloned()
                .ok_or_else(|| TmuxError::Refused("this terminal has no screen check".into()))?
        };
        if check.identity.key.host != HostRef::Saved(login.host.clone()) {
            return Err(TmuxError::WrongHost);
        }
        let turn = {
            let mut turns = lock(&self.title_turns);
            turns.retain(|_, turn| Arc::strong_count(turn) > 1);
            Arc::clone(turns.entry(check.identity.key.clone()).or_default())
        };
        let _turn = turn.lock().await;
        let options = access
            .title_options(&login.host, connection, &check.identity)
            .await?;
        let armed = check.arm();
        let run = async |action: Guarded| {
            let sent = Arc::new(AtomicBool::new(false));
            access
                .run_guarded_tmux(&login.host, connection, &check.identity, &action, &sent)
                .await
        };
        let signal = |index: usize| Guarded::TitleSignal {
            tty: check.tty.clone(),
            nonce: armed.nonces[index].clone(),
            save: (index == 0).then_some(options),
        };
        let signalled: Result<Result<(), TmuxError>, TmuxError> = async {
            match run(signal(0)).await? {
                Acted::Done | Acted::Unclear => {}
                // The guard failed: nothing was set, nothing to put back.
                Acted::Mismatch => return Ok(Err(TmuxError::Changed(Change::Mismatch))),
                Acted::NoServer => return Ok(Err(TmuxError::Changed(Change::NotRunning))),
            }
            // The second nonce goes once the first's title came: its own
            // title then comes after all of the first one's redraw.
            if check
                .sentinel
                .wait_found(armed.generation, 1, SIGNAL_WAIT)
                .await
            {
                run(signal(1)).await?;
                check
                    .sentinel
                    .wait_found(armed.generation, 2, SIGNAL_WAIT)
                    .await;
            }
            Ok(Ok(()))
        }
        .await;
        let signalled = match signalled {
            Ok(Err(unchanged)) => return Err(unchanged),
            Ok(Ok(())) => Ok(()),
            Err(error) => Err(error),
        };
        let restored = run(Guarded::TitleRestore).await;
        signalled?;
        match restored? {
            // A restore whose result is not known left the kept values in
            // the session: the next check keeps those, not its own, and puts
            // them back.
            Acted::Done | Acted::Unclear => Ok(()),
            Acted::Mismatch => Err(TmuxError::Changed(Change::Mismatch)),
            Acted::NoServer => Err(TmuxError::Changed(Change::NotRunning)),
        }
    }
}

/// Runs `operation` against the revocation of its host and the change of its
/// login. `sent` is the operation's own dispatch cell: once the request was
/// handed to the channel the command may have run, so losing the race to a
/// revocation then is [`TmuxError::Unconfirmed`], never `HostDisabled` or
/// `LoginChanged`, which say that nothing happened. Before the dispatch they
/// are what they say. The cell is shared, so the branch that wins cannot
/// forget what the operation did. ADR 0044, "Interrupted End".
pub(crate) async fn interruptible<T>(
    sent: &AtomicBool,
    revoked: impl Future<Output = ()>,
    sign_in_changed: impl Future<Output = ()>,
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
        () = sign_in_changed => Err(interrupted(ConnectError::LoginChanged)),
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
/// `start` is the marker the outer shell writes right before it runs tmux.
/// Once it came, only tmux's own output goes on to the view: what the login
/// printed before it (a banner, a shell's startup output) is not the
/// session, and is dropped, as a Herdr client's is. The start marker is not
/// shown. With `sync`, a client that has the `sync` feature, the stream also
/// marks its first screen ([`TerminalEvent::Drawn`]) right where tmux ends
/// its redraw ([`RedrawEnd`]), which may be before or after the
/// acknowledgement; only what follows the start is searched, so a banner's
/// own synchronized pair is nothing. Gives whether the stream marks its
/// first screen: not without `sync` (an older tmux says nowhere where its
/// redraw ends), nor when no start came before the acknowledgement.
///
/// # Errors
/// [`Change::Mismatch`] for the refusal, [`TmuxError::AttachUnavailable`] for
/// a stream that ends, stays silent, runs out of time or bytes, or floods.
pub(super) async fn confirm_client(
    stream: TerminalStream,
    acknowledgement: &[u8],
    refusal: &[u8],
    start: Option<&[u8]>,
    sync: bool,
) -> Result<Confirmed, TmuxError> {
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
    // at the start marker: what the login printed before it is not shown,
    // nor the marker, and only from there on is a redraw's end looked for.
    let after = greeting_end + marker.len();
    let started = start.and_then(|start| started_client(&held[..greeting_end], start));
    let mut shown = match &started {
        Some((end, _)) => held[*end..greeting_end].to_vec(),
        None => held[..greeting_end].to_vec(),
    };
    shown.extend_from_slice(&held[after..]);
    let scoped = sync && started.is_some();
    let tty = started.and_then(|(_, tty)| tty);
    let sentinel = Arc::new(Sentinel::default());
    let mut guard = guard;
    let terminator = guard.0.take();
    let (forward, relayed) = mpsc::channel(64);
    tokio::spawn(relay_client(
        events,
        forward,
        shown,
        scoped,
        Arc::clone(&sentinel),
    ));
    Ok(Confirmed {
        stream: TerminalStream {
            input,
            events: relayed,
            terminator: terminator.unwrap_or_else(|| Box::new(NoTerminator)),
        },
        marked: scoped,
        client: tty.map(|tty| (tty, sentinel)),
    })
}

/// Opens the shell that runs tmux's own client, `command`: with the login's
/// session options, and with no forwarded agent for an agent's session.
async fn open_client_shell(
    connection: &Arc<dyn SshConnection>,
    login: &Login,
    request: &AttachRequest,
    command: String,
) -> Result<TerminalStream, TmuxError> {
    let mut options = if request.agent {
        crate::ssh::agent_options(&login.target.session)
    } else {
        login.target.session.clone()
    };
    options.command = Some(command);
    Ok(
        tokio::time::timeout(ANSWER, connection.open_shell(request.size, &options))
            .await
            .map_err(|_| TmuxError::CheckFailed("The host did not answer.".into()))??,
    )
}

/// Passes a confirmed client's stream on to the view: `shown` first, then
/// what follows, with the first screen's end marked when `scoped`, and a
/// screen check's token, once found, replaced by the mark.
async fn relay_client(
    mut events: mpsc::Receiver<TerminalEvent>,
    forward: mpsc::Sender<TerminalEvent>,
    shown: Vec<u8>,
    scoped: bool,
    sentinel: Arc<Sentinel>,
) {
    let mut redraw = scoped.then(RedrawEnd::default);
    let mut scan = Scan::default();
    let _ended = Ended(&sentinel);
    if !shown.is_empty() && !pass(&forward, &mut redraw, &mut scan, &sentinel, shown).await {
        return;
    }
    loop {
        // Bytes held back as the start of a token go on if nothing follows
        // them soon: a pause in the output is no token.
        let event = if scan.holding() {
            if let Ok(event) = tokio::time::timeout(TOKEN_PAUSE, events.recv()).await {
                event
            } else {
                let held = scan.flush().unwrap_or_default();
                if !relay(&forward, &mut redraw, held).await {
                    return;
                }
                continue;
            }
        } else {
            events.recv().await
        };
        let Some(event) = event else { return };
        let sent = match event {
            TerminalEvent::Output(bytes) => {
                pass(&forward, &mut redraw, &mut scan, &sentinel, bytes).await
            }
            other => {
                let held = scan.flush().unwrap_or_default();
                relay(&forward, &mut redraw, held).await && forward.send(other).await.is_ok()
            }
        };
        if !sent {
            return;
        }
    }
}

/// A client confirmed on its PTY.
pub(super) struct Confirmed {
    pub(super) stream: TerminalStream,
    /// The stream marks its first screen ([`TerminalEvent::Drawn`]).
    pub(super) marked: bool,
    /// The client's terminal, as its shell named it in the start marker, and
    /// the sentinel its stream's reader checks: a screen check can ask for a
    /// complete screen. `None` when no start marker named a terminal.
    pub(super) client: Option<(String, Arc<Sentinel>)>,
}

/// How long bytes held back as a token's possible start wait for the rest.
const TOKEN_PAUSE: Duration = Duration::from_millis(50);

/// Marks the sentinel ended when its reader stops, however it stops.
struct Ended<'a>(&'a Sentinel);

impl Drop for Ended<'_> {
    fn drop(&mut self) {
        self.0.end();
    }
}

/// Where tmux's output begins after the start marker (`start`, then `;`,
/// the client's terminal and BEL), and that terminal when it is a plain
/// device path. A marker with no terminal ends at BEL right after `start`.
fn started_client(held: &[u8], start: &[u8]) -> Option<(usize, Option<String>)> {
    let at = find(held, start)? + start.len();
    let rest = &held[at..];
    let bell = rest.iter().take(128).position(|&b| b == 0x07)?;
    let tty = rest[..bell]
        .strip_prefix(b";")
        .and_then(|tty| std::str::from_utf8(tty).ok())
        .filter(|tty| crate::host_access::client_tty_ok(tty))
        .map(str::to_owned);
    Some((at + bell + 1, tty))
}

/// Passes `bytes` on through the screen check's scan, then the redraw's.
async fn pass(
    forward: &mpsc::Sender<TerminalEvent>,
    redraw: &mut Option<RedrawEnd>,
    scan: &mut Scan,
    sentinel: &Sentinel,
    bytes: Vec<u8>,
) -> bool {
    for piece in scan.feed(sentinel, bytes) {
        let sent = match piece {
            Piece::Output(bytes) => relay(forward, redraw, bytes).await,
            Piece::Drawn => forward.send(TerminalEvent::Drawn).await.is_ok(),
        };
        if !sent {
            return false;
        }
    }
    true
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
    if bytes.is_empty() {
        return true;
    }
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
pub(super) fn attach_nonce() -> String {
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

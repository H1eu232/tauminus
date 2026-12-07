// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Attach a Herdr session, and Start core (ADR 0044, "Start safety").
//!
//! Herdr's commands start a stopped core on Unix, and no `hc` option
//! prevents it, so both run only from a person's click. An attach reports
//! the step that failed and never a success it did not see:
//!
//! First the app reads where herdr-core would listen for this login, as
//! the background snapshot does (its config read as TOML): over SFTP, or
//! with `ls -ldn` and `cat` over exec on a host without SFTP. It pins every
//! command below to that socket with `HC_SOCKET`, which comes before the
//! config. The socket's parents must be ones only this account or root can
//! change, and the socket itself this account's, never a symlink: nothing
//! else can be put behind the path between the steps.
//!
//! 1. Rescan: `server status` and `get tN` in one call. The key is judged
//!    against that answer: the core id first, then the address, `state:
//!    live` and `created_ms`. The socket is then verified again, now that a
//!    core listens there.
//! 2. In a PTY, first the gate ([`herdr_attach_command`]): it refuses
//!    unless a socket that is not a symlink is at the pinned path, and runs
//!    `server status` on it. Only when that answer names the Rescan's core
//!    id and process, and an uptime that grew with the time between, does
//!    the app send the line that runs `hc attach tN` in place of the gate,
//!    on the same socket. Another core id there is a reset, another process
//!    a restart, and either runs no client. A restart of that core after the
//!    gate is step 3's to find. The client writes [`ATTACHED`] once the core accepted the
//!    attach (herdr-core `attach.rs`): that is the proof it attached. A
//!    client that exits before has failed, and the `error:` line it wrote
//!    is the cause: nothing of the terminal's screen comes before.
//! 3. `server status` on a second channel, after that proof, on the same
//!    socket. A core id that differs says the core was reset. Another core
//!    process (`pid`) says a core started after the Rescan read it, and so
//!    does an uptime that grew less than the time that surely passed between
//!    the two answers. Either closes the PTY. The core at the socket before
//!    and after the client connected is the Rescan's, process and all.
//!
//! All three run with the login's own environment, less the variables that
//! point Herdr at another core ([`herdr_attach_command`]), and the PTY gets
//! none of the host's saved variables.
//!
//! Until step 3 is settled the PTY's output is held and nothing reaches the
//! view; what the client wrote before [`ATTACHED`] (its questions to the
//! display) is dropped. A client that ends in that time fails the attach.
//! The attach shares the open-key table of tmux sessions: one client holds a
//! key at a time, whatever its runtime.

use std::time::Duration;

use tauminus_domain::{RuntimeKind, SessionOptions, shown_text};
use tokio::sync::mpsc::error::TryRecvError;
use tokio::time::Instant;

use super::attach::{AttachRequest, Attached, AttachedHow, HerdrOrigin, ScreenProof, Slot};
use super::*;
use crate::host_access::{
    GATE_GO, HerdrAction, HerdrReply, HerdrRescan, HerdrStatus, SCREEN_WAITS, ScreenRead,
    herdr_attach_command, read_gate,
};
use crate::ports::SshConnection;

/// Why a Herdr session on the host is not the one the key names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HerdrChange {
    /// Another core answers: its id changed, so its state was wiped.
    Reset,
    /// The core has no terminal at this address.
    Gone,
    /// The terminal is there, and its program finished.
    Finished,
    /// Another terminal now has this address: its creation time differs.
    WitnessChanged,
}

#[derive(Debug, Error)]
pub enum HerdrError {
    #[error(transparent)]
    Connect(#[from] ConnectError),
    #[error(transparent)]
    Session(#[from] SessionError),
    #[error("this session is not on this host")]
    WrongHost,
    #[error("this session is already open")]
    AlreadyOpen,
    #[error("Herdr is not installed on this host, or not on the login shell's PATH")]
    NotInstalled,
    #[error(
        "Herdr core {0} needs an update: Tauminus supports Herdr core protocol generation 1, version 0.1.22 or later"
    )]
    NeedsUpdate(String),
    /// The check could not run or its answer cannot be trusted.
    #[error("{0}")]
    CheckFailed(String),
    /// The Herdr command ran and failed: what it said.
    #[error("Herdr said: {0}")]
    Refused(String),
    #[error("the Herdr session on the host is not the one this tab holds")]
    Changed(HerdrChange),
    /// Step 2 or 3 of an attach failed. Nothing is attached.
    #[error("Attach failed at step {step}: {cause}")]
    AttachFailed { step: u8, cause: String },
    /// Step 3 found a core that started after the Rescan. Nothing is attached.
    #[error(
        "The Herdr core on this host restarted while attaching. Nothing is attached. The attach itself may have started it."
    )]
    Restarted,
    /// The gate or step 3 found another core id on the pinned socket.
    /// Nothing is attached.
    #[error("The Herdr core on this host was reset while attaching. Nothing is attached.")]
    Reset,
}

/// A Herdr terminal's screen as its core paints it for a new observer
/// ([`TmuxSessions::read_herdr_screen`]): the terminal's size, and the paint
/// from its start up to and including the mode that ends it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HerdrScreen {
    pub cols: u16,
    pub rows: u16,
    pub paint: Vec<u8>,
}

/// What `hc attach` writes once the core answered its `terminal.attach`
/// request: focus reporting on (herdr-core v0.1.22 `attach.rs`). Before it
/// the client only asks the display for its colours and size.
pub(super) const ATTACHED: &[u8] = b"\x1b[?1004h";

/// How long the client may take to attach: it first waits up to 500 ms for
/// the display's answers, which are held and never come.
const ATTACH_WAIT: Duration = if cfg!(test) {
    Duration::from_secs(2)
} else {
    ANSWER
};

/// Most bytes held before the attach is settled: a full screen is far below.
const MAX_HELD: usize = 4 * 1024 * 1024;

/// What the host's rounding of two uptimes, and its clock's drift from this
/// one's, may take off the time between two answers.
const UPTIME_SLACK: Duration = Duration::from_millis(50);

impl TmuxSessions {
    /// Attaches the Herdr terminal `request.key` names, after a Rescan the
    /// person asked for confirmed its core, its address and its creation
    /// time (`request.witness`, in milliseconds). Never starts a terminal.
    /// The Herdr command may start a stopped core, and the error then says so.
    ///
    /// # Errors
    /// [`HerdrError::Changed`] when the key no longer holds,
    /// [`HerdrError::AttachFailed`], [`HerdrError::Restarted`] and
    /// [`HerdrError::Reset`] for steps 2 and 3, and the check's own errors.
    pub async fn attach_herdr(
        &self,
        dial: DialPermit<'_>,
        login: &Login,
        request: AttachRequest,
        prompter: Arc<dyn Prompter>,
        sink: impl OutputSink,
        access: &SshHosts,
    ) -> Result<Attached, HerdrError> {
        if request.key.host != HostRef::Saved(login.host.clone()) {
            return Err(HerdrError::WrongHost);
        }
        if request.key.instance.kind() != RuntimeKind::Herdr {
            return Err(HerdrError::CheckFailed(
                "The session identity is not a Herdr one.".into(),
            ));
        }
        let Some(witness) = request.witness else {
            return Err(HerdrError::CheckFailed(
                "This session has no creation time to check before it attaches.".into(),
            ));
        };
        let claim = self.claim(&request.key).map_err(|error| match error {
            TmuxError::AlreadyOpen => HerdrError::AlreadyOpen,
            other => HerdrError::CheckFailed(other.to_string()),
        })?;
        let revoked = dial.revoked();
        let connection = dial
            .connect(login, prompter, Arc::clone(&login.credentials), false)
            .await?;
        let attach = self.attach_herdr_on(&connection, login, request, witness, sink, access);
        tokio::select! {
            biased;
            () = revoked => Err(ConnectError::HostDisabled.into()),
            () = login.sign_in_changed() => Err(ConnectError::LoginChanged.into()),
            result = attach => {
                let attached = result?;
                if let AttachedHow::Pty(session) = &attached.how {
                    claim.finish(Slot::Pty(*session));
                }
                Ok(attached)
            }
        }
    }

    /// Runs `hc server start` on the host. A core that runs already stays as
    /// it is and answers the same.
    ///
    /// # Errors
    /// [`HerdrError::NotInstalled`], [`HerdrError::NeedsUpdate`],
    /// [`HerdrError::Refused`] and [`HerdrError::CheckFailed`].
    pub async fn start_herdr(
        &self,
        dial: DialPermit<'_>,
        login: &Login,
        prompter: Arc<dyn Prompter>,
        access: &SshHosts,
    ) -> Result<(), HerdrError> {
        let revoked = dial.revoked();
        let connection = dial
            .connect(login, prompter, Arc::clone(&login.credentials), false)
            .await?;
        let start = access.run_herdr(&login.host, &connection, &HerdrAction::Start, None);
        tokio::select! {
            biased;
            () = revoked => Err(ConnectError::HostDisabled.into()),
            () = login.sign_in_changed() => Err(ConnectError::LoginChanged.into()),
            result = start => result.map(|_| ()),
        }
    }

    async fn attach_herdr_on(
        &self,
        connection: &Arc<dyn SshConnection>,
        login: &Login,
        request: AttachRequest,
        witness: u64,
        sink: impl OutputSink,
        access: &SshHosts,
    ) -> Result<Attached, HerdrError> {
        // Every step is pinned to the one socket herdr-core would use,
        // verified as this account's own: nothing else can answer there.
        let (socket, _) = access.herdr_socket(&login.host, connection).await?;
        // Step 1. The host read the core before its answer arrived.
        let rescan = HerdrAction::Rescan(request.key.runtime_id.clone());
        let HerdrReply::Rescan(rescan) = access
            .run_herdr(&login.host, connection, &rescan, Some(&socket))
            .await?
        else {
            return Err(HerdrError::CheckFailed(
                "The reply of the Herdr command could not be read.".into(),
            ));
        };
        let answered = Instant::now();
        let origin = judge_herdr(&request.key, witness, &rescan)?;
        // The Rescan's core listens there now, and may have just started:
        // the endpoint itself must be this account's socket. None there
        // means that core stopped since.
        match access.herdr_socket(&login.host, connection).await? {
            (again, true) if again == socket => {}
            (again, false) if again == socket => return Err(HerdrError::Restarted),
            _ => {
                return Err(HerdrError::CheckFailed(
                    "The Herdr socket moved during the check.".into(),
                ));
            }
        }
        // Step 2, with none of the host's saved variables, and through the
        // gate, which reads the core in the PTY's own environment after the
        // PTY was asked for.
        let command = herdr_attach_command(&request.key.runtime_id, &socket)?;
        let slot = self.sessions.reserve()?;
        let options = SessionOptions {
            env: Vec::new(),
            command: Some(command),
            folder: None,
            shell: None,
            ..login.target.session.clone()
        };
        let opened = Instant::now();
        let stream = tokio::time::timeout(ANSWER, connection.open_shell(request.size, &options))
            .await
            .map_err(|_| step2("The host did not answer."))?
            .map_err(|error| step2(&error.to_string()))?;
        // Step 3, on a second channel once the client attached, while its
        // output is held. The host reads the core after it was asked.
        let check = || async {
            let asked = Instant::now();
            let reply = access
                .run_herdr(&login.host, connection, &HerdrAction::Status, Some(&socket))
                .await;
            (asked, reply)
        };
        let stream = confirm_herdr(stream, opened, check, answered, &rescan.status).await?;
        let session = self.sessions.attach(
            slot,
            stream,
            sink,
            SessionMeta {
                kind: SessionKind::Ssh,
                host: Some(login.saved()),
                transfers: false,
                // A Herdr terminal is neither an agent record's stream nor tmux's own
                // client: neither flag applies to it, and its fill is what it was.
                agent: false,
                tmux_client: false,
                software_flow: false,
            },
        );
        {
            let mut reads = lock(&self.herdr_reads);
            reads.retain(|id, _| self.sessions.meta(*id).is_ok());
            reads.insert(
                session,
                Arc::new(HerdrRead {
                    key: request.key.clone(),
                    witness,
                    socket,
                    size: request.size,
                    reads: AtomicUsize::new(0),
                }),
            );
        }
        Ok(Attached {
            key: request.key,
            witness,
            how: AttachedHow::Pty(session),
            session_marked: false,
            session_key: None,
            session_cli: None,
            launches: Vec::new(),
            origin: Some(origin),
            // A Herdr client says nowhere where its first screen ends: the
            // core ends a paint with a mode `hc attach` strips.
            first_screen_mark: false,
            // Nor can it be asked to: herdr-core 0.1.22 has no request that
            // writes to a viewer after its paint. Its core paints the screen
            // for a new observer, and ends that paint where the app can see
            // it: the view compares.
            proof: ScreenProof::Read,
        })
    }

    /// Reads the screen of `session`'s Herdr terminal as its core paints it
    /// for a new observer now ([`HerdrScreen`]): a request made after the
    /// call, bound to the core, the terminal and the creation time the
    /// attach verified, on the socket it was pinned to. Each read of a
    /// session waits longer for the paint ([`SCREEN_WAITS`]). Runs on
    /// `connection`, the live one of the session's host. O(paint).
    ///
    /// # Errors
    /// [`HerdrError::Refused`] when `session` is no Herdr client,
    /// [`HerdrError::WrongHost`], [`HerdrError::Changed`] when the core or
    /// the terminal is not the one attached, [`HerdrError::CheckFailed`]
    /// when the host could not be asked or the paint did not arrive whole.
    pub async fn read_herdr_screen(
        &self,
        connection: &Arc<dyn SshConnection>,
        login: &Login,
        session: SessionId,
        access: &SshHosts,
    ) -> Result<HerdrScreen, HerdrError> {
        let read = lock(&self.herdr_reads).get(&session).cloned();
        let read = read
            .filter(|_| self.sessions.meta(session).is_ok())
            .ok_or_else(|| HerdrError::Refused("this terminal is no Herdr client".into()))?;
        if read.key.host != HostRef::Saved(login.host.clone()) {
            return Err(HerdrError::WrongHost);
        }
        let attempt = read.reads.fetch_add(1, Ordering::SeqCst);
        let wait = SCREEN_WAITS[attempt.min(SCREEN_WAITS.len() - 1)];
        access
            .read_herdr_screen(
                &login.host,
                connection,
                &ScreenRead {
                    instance: &read.key.instance,
                    id: &read.key.runtime_id,
                    witness: read.witness,
                    socket: &read.socket,
                    cols: read.size.cols(),
                    rows: read.size.rows(),
                },
                wait,
            )
            .await
    }
}

/// What [`TmuxSessions::read_herdr_screen`] needs of an attached Herdr
/// client: the key and creation time the attach verified, the socket it was
/// pinned to, its size at the attach, and how many reads it had.
#[derive(Debug)]
pub(super) struct HerdrRead {
    key: SessionKey,
    witness: u64,
    socket: String,
    size: TerminalSize,
    reads: AtomicUsize,
}

/// Judges `key` against what a Rescan read: the core first, so a reset core
/// is named as such even when its terminal is gone. Gives the terminal's
/// name and space. O(1).
///
/// # Errors
/// [`HerdrError::Changed`] for each way the key does not hold.
pub(crate) fn judge_herdr(
    key: &SessionKey,
    witness: u64,
    rescan: &HerdrRescan,
) -> Result<HerdrOrigin, HerdrError> {
    if rescan.status.instance != key.instance {
        return Err(HerdrError::Changed(HerdrChange::Reset));
    }
    let Some(terminal) = &rescan.terminal else {
        return Err(HerdrError::Changed(HerdrChange::Gone));
    };
    if terminal.id != key.runtime_id {
        return Err(HerdrError::CheckFailed(
            "The Herdr core answered for another terminal.".into(),
        ));
    }
    if terminal.created_ms != witness {
        return Err(HerdrError::Changed(HerdrChange::WitnessChanged));
    }
    if !terminal.live {
        return Err(HerdrError::Changed(HerdrChange::Finished));
    }
    Ok(HerdrOrigin {
        session: terminal.name.clone(),
        space: terminal.space.clone(),
    })
}

fn step2(cause: &str) -> HerdrError {
    HerdrError::AttachFailed {
        step: 2,
        cause: cause.to_owned(),
    }
}

/// The client ended once it had attached: what it wrote may be the
/// terminal's screen, so none of it is shown as the cause.
fn ended_after_attach() -> HerdrError {
    HerdrError::AttachFailed {
        step: 3,
        cause: "The Herdr client exited while the attach was checked.".into(),
    }
}

fn lost() -> HerdrError {
    HerdrError::CheckFailed("The connection to the host was lost before Herdr attached.".into())
}

/// Adds `bytes` to what is held, within [`MAX_HELD`].
fn hold(held: &mut Vec<u8>, bytes: &[u8]) -> Result<(), HerdrError> {
    held.extend_from_slice(bytes);
    if held.len() > MAX_HELD {
        return Err(step2("Herdr sent too much before it attached."));
    }
    Ok(())
}

/// Lets the client run only through the gate, then holds its output until
/// it wrote [`ATTACHED`] and step 3 says the core is the one the Rescan
/// read. Confirmed, what the client wrote from [`ATTACHED`] on goes on in
/// order; failed, the PTY closes and nothing is shown. `rescan_answered` is
/// when the Rescan's answer arrived: the host read that core before it, and
/// reads the gate's after `opened` and step 3's after `check` asks, so a core
/// that ran all along aged at least the time between.
///
/// # Errors
/// Step 2 for a gate that reached another core or could not be read, and
/// for a client that ended or never attached, with the `error:` line it
/// wrote; step 3 for a check that failed or a client that ended during it;
/// [`HerdrError::Reset`] and [`HerdrError::Restarted`].
pub(super) async fn confirm_herdr<F>(
    stream: TerminalStream,
    opened: Instant,
    check: impl FnOnce() -> F,
    rescan_answered: Instant,
    rescanned: &HerdrStatus,
) -> Result<TerminalStream, HerdrError>
where
    F: Future<Output = (Instant, Result<HerdrReply, HerdrError>)>,
{
    let TerminalStream {
        input,
        mut events,
        terminator,
    } = stream;
    let mut guard = attach::Unconfirmed(Some(terminator));
    let mut held: Vec<u8> = Vec::new();
    // Step 2, the gate: the core the PTY's environment selects.
    let between = opened.saturating_duration_since(rescan_answered);
    pass_gate(&mut events, &input, &mut held, between, rescanned).await?;
    // Step 2: the client's own proof that it attached.
    let deadline = Instant::now() + ATTACH_WAIT;
    let mut from = 0;
    loop {
        if let Some(at) = find(&held[from..], ATTACHED) {
            held.drain(..from + at);
            break;
        }
        from = held.len().saturating_sub(ATTACHED.len() - 1);
        tokio::select! {
            biased;
            event = events.recv() => match event {
                Some(TerminalEvent::Output(bytes)) => hold(&mut held, &bytes)?,
                // A raw PTY writes no first-screen mark.
                Some(TerminalEvent::Drawn) => {}
                Some(TerminalEvent::Lost) => return Err(lost()),
                Some(TerminalEvent::Exited { .. } | TerminalEvent::Closed) | None => {
                    return Err(step2(&client_error(&held)));
                }
            },
            () = tokio::time::sleep_until(deadline) => {
                return Err(step2("Herdr did not confirm the attach."));
            }
        }
    }
    // Step 3. A client that ends first wins over the answer.
    let mut check = std::pin::pin!(check());
    loop {
        tokio::select! {
            biased;
            event = events.recv() => match event {
                Some(TerminalEvent::Output(bytes)) => hold(&mut held, &bytes)?,
                // A raw PTY writes no first-screen mark.
                Some(TerminalEvent::Drawn) => {}
                Some(TerminalEvent::Lost) => return Err(lost()),
                Some(TerminalEvent::Exited { .. } | TerminalEvent::Closed) | None => {
                    return Err(ended_after_attach());
                }
            },
            (asked, reply) = &mut check => {
                judge_status(reply, asked.saturating_duration_since(rescan_answered), rescanned)?;
                break;
            }
        }
    }
    // An end already queued is not hidden behind the answer.
    loop {
        match events.try_recv() {
            Ok(TerminalEvent::Output(bytes)) => hold(&mut held, &bytes)?,
            Ok(TerminalEvent::Drawn) => {}
            Ok(TerminalEvent::Lost) => return Err(lost()),
            Ok(TerminalEvent::Exited { .. } | TerminalEvent::Closed)
            | Err(TryRecvError::Disconnected) => return Err(ended_after_attach()),
            Err(TryRecvError::Empty) => break,
        }
    }
    let terminator = guard.0.take();
    let (forward, relayed) = mpsc::channel(64);
    tokio::spawn(async move {
        if !held.is_empty() && forward.send(TerminalEvent::Output(held)).await.is_err() {
            return;
        }
        while let Some(event) = events.recv().await {
            if forward.send(event).await.is_err() {
                return;
            }
        }
    });
    Ok(TerminalStream {
        input,
        events: relayed,
        terminator: terminator.unwrap_or_else(|| Box::new(attach::NoTerminator)),
    })
}

/// Step 2's gate: reads the core the PTY's environment selects and, when it
/// is the Rescan's ([`judge_drift`]), sends the line that runs the client.
/// What came before the client is dropped from `held`; `between` runs from
/// the Rescan's answer to the PTY being asked for.
///
/// # Errors
/// Step 2 for a gate that failed, never answered or reached another core,
/// and [`HerdrError::Restarted`].
async fn pass_gate(
    events: &mut mpsc::Receiver<TerminalEvent>,
    input: &mpsc::Sender<TerminalInput>,
    held: &mut Vec<u8>,
    between: Duration,
    rescanned: &HerdrStatus,
) -> Result<(), HerdrError> {
    let deadline = Instant::now() + ATTACH_WAIT;
    loop {
        if let Some(gate) = read_gate(held) {
            let (status, end) = gate.map_err(|error| step2(&error.to_string()))?;
            judge_drift(&status, between, rescanned)?;
            held.drain(..end);
            break;
        }
        tokio::select! {
            biased;
            event = events.recv() => match event {
                Some(TerminalEvent::Output(bytes)) => hold(held, &bytes)?,
                Some(TerminalEvent::Drawn) => {}
                Some(TerminalEvent::Lost) => return Err(lost()),
                Some(TerminalEvent::Exited { .. } | TerminalEvent::Closed) | None => {
                    return Err(step2(&client_error(held)));
                }
            },
            () = tokio::time::sleep_until(deadline) => {
                return Err(step2("Herdr did not answer before it attached."));
            }
        }
    }
    input
        .send(TerminalInput::Data(GATE_GO.to_vec()))
        .await
        .map_err(|_| lost())
}

/// Judges step 3's answer against the Rescan's ([`drift`]).
fn judge_status(
    reply: Result<HerdrReply, HerdrError>,
    between: Duration,
    rescanned: &HerdrStatus,
) -> Result<(), HerdrError> {
    let status = match reply {
        Ok(HerdrReply::Status(status)) => status,
        Ok(HerdrReply::Rescan(_)) => {
            return Err(HerdrError::AttachFailed {
                step: 3,
                cause: "The reply of the Herdr command could not be read.".into(),
            });
        }
        Err(error) => {
            return Err(HerdrError::AttachFailed {
                step: 3,
                cause: error.to_string(),
            });
        }
    };
    judge_drift(&status, between, rescanned)
}

/// Judges a core read again, by the gate or by step 3, on the socket the
/// Rescan read: another core id there is a reset, another process a
/// restart.
fn judge_drift(
    status: &HerdrStatus,
    between: Duration,
    rescanned: &HerdrStatus,
) -> Result<(), HerdrError> {
    match drift(status, between, rescanned) {
        Some(Drift::OtherCore) => Err(HerdrError::Reset),
        Some(Drift::Restarted) => Err(HerdrError::Restarted),
        None => Ok(()),
    }
}

/// How a core read again differs from the Rescan's.
enum Drift {
    /// Another core id answers.
    OtherCore,
    /// Another process, or one that aged less than the time between.
    Restarted,
}

/// Compares `status` with the Rescan's. `between` runs from the Rescan's
/// answer arriving to `status` being asked: the host read the two within a
/// longer time, so the same core's uptime grew at least that much, and the
/// same core keeps its process. An answer slow to arrive fools neither. O(1).
fn drift(status: &HerdrStatus, between: Duration, rescanned: &HerdrStatus) -> Option<Drift> {
    if status.instance != rescanned.instance {
        return Some(Drift::OtherCore);
    }
    let grew = u128::from(status.uptime_ms) + UPTIME_SLACK.as_millis();
    if status.pid != rescanned.pid || grew < u128::from(rescanned.uptime_ms) + between.as_millis() {
        return Some(Drift::Restarted);
    }
    None
}

/// Where `needle` starts in `haystack`. O(n·m), m is a few bytes.
fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// The cause a client gave before it attached: its `error:` line. Before
/// [`ATTACHED`] the client draws nothing of the terminal, so that line is its
/// own. Without one the cause is not guessed.
fn client_error(held: &[u8]) -> String {
    let text = String::from_utf8_lossy(&strip_escapes(held)).into_owned();
    text.lines()
        .map(str::trim)
        .find_map(|line| line.strip_prefix("error: "))
        .map(|message| shown_text(message, 200).trim().to_owned())
        .filter(|message| !message.is_empty())
        .unwrap_or_else(|| "The Herdr client exited before it attached.".into())
}

/// `bytes` without CSI and OSC escape sequences, so the message a client
/// wrote reads as text. O(n).
fn strip_escapes(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != 0x1b {
            out.push(bytes[i]);
            i += 1;
            continue;
        }
        match bytes.get(i + 1) {
            Some(b'[') => {
                i += 2;
                while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                    i += 1;
                }
                i += 1;
            }
            Some(b']') => {
                i += 2;
                while i < bytes.len() && bytes[i] != 0x07 && bytes[i] != 0x1b {
                    i += 1;
                }
                i += if bytes.get(i) == Some(&0x1b) { 2 } else { 1 };
            }
            _ => i += 2,
        }
    }
    out
}

#[cfg(test)]
mod tests;

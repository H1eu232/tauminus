// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! A saved host's persistent sessions over IPC (spec 6.4, ADR 0044): attach,
//! create, rename, end and the windows of a control client.
//!
//! The view names a session by its key (the host, the runtime instance and
//! the id the runtime gave it) and the witness kept beside it. The backend
//! checks both against the host before it acts and says why when they differ.
//! Nothing here runs `new-session -A`: only [`runtime_create`] makes a
//! session.

use std::sync::{Arc, PoisonError};

use serde::{Deserialize, Serialize};
use specta::Type;
use tauminus_app::ports::SinkClosed;
use tauminus_app::{
    AttachRequest, AttachedHow, Change, ControlId, EndOutcome, HerdrChange, HerdrError,
    ScreenProof, SshOpenError, TabWindow, TmuxError, TmuxSessions, TopologyEvent, TopologySink,
};
use tauminus_domain::workspace::MAX_WITNESS;
use tauminus_domain::{
    HostId, HostRef, PaneId, RuntimeInstance, SessionKey, SessionName, WindowId,
};
use tauri::State;
use tauri::ipc::Channel;

use crate::host_links::ErrorClassView;
use crate::host_opens::{HostOpenKind, PendingOpens, check_saved_host, parse_host};
use crate::ipc::{
    ChannelSink, CommandError, ErrorCode, GridSize, OutputChunk, SessionExit, SessionHandle,
};
use crate::ssh::{PromptBroker, PromptRequest, login, prompter};

impl From<TmuxError> for CommandError {
    fn from(error: TmuxError) -> Self {
        // The identity a create made is for the create command's own error.
        if let TmuxError::Created { cause, .. } = error {
            return Self::from(*cause);
        }
        let message = error.to_string();
        let code = match error {
            TmuxError::Connect(error) => return crate::ssh::connect_failed(&error),
            TmuxError::Session(error) => return error.into(),
            TmuxError::WrongHost => ErrorCode::InvalidArgument,
            TmuxError::AlreadyOpen | TmuxError::NameTaken(_) => ErrorCode::AlreadyExists,
            TmuxError::Changed(Change::InstanceChanged | Change::WitnessChanged) => {
                return Self::new(
                    ErrorCode::SessionChanged,
                    "The tmux server on this host restarted, or another session now has this id. This session is gone.",
                );
            }
            TmuxError::Changed(Change::Mismatch) => {
                return Self::new(
                    ErrorCode::SessionChanged,
                    "This session changed on the host since it was checked. Nothing was done.",
                );
            }
            TmuxError::Changed(Change::Gone) => {
                return Self::new(ErrorCode::SessionGone, "Session ended on host.");
            }
            TmuxError::Changed(Change::NotRunning) => {
                return Self::new(
                    ErrorCode::SessionGone,
                    "tmux is not running on this host. The session no longer exists.",
                );
            }
            TmuxError::CheckFailed(_) => ErrorCode::CheckFailed,
            TmuxError::Unconfirmed => ErrorCode::Unconfirmed,
            // An old tmux core is fixed by updating it, not a platform limit.
            TmuxError::TooOld(_) | TmuxError::Version(_) => {
                return Self::new(ErrorCode::Unsupported, message)
                    .with_class(ErrorClassView::RuntimeNeedsUpdate);
            }
            // A missing tmux is installed on the host; the platform is fine.
            TmuxError::NotInstalled => ErrorCode::RuntimeMissing,
            // tmux ran and its client ended during the setup: no install
            // fixes that, and a create says apart whether it made the session.
            TmuxError::NotStarted => ErrorCode::RuntimeFailed,
            TmuxError::Split => ErrorCode::Unsupported,
            TmuxError::Refused(_) => ErrorCode::ProtocolError,
            TmuxError::WindowGone => ErrorCode::WindowGone,
            TmuxError::WindowChanged => ErrorCode::WindowChanged,
            TmuxError::Ended | TmuxError::NoSuchPane | TmuxError::AttachUnavailable(_) => {
                ErrorCode::NotFound
            }
            TmuxError::Created { .. } => ErrorCode::Internal,
        };
        Self::new(code, message)
    }
}

impl From<HerdrError> for CommandError {
    fn from(error: HerdrError) -> Self {
        let message = error.to_string();
        let changed = |text: &str| Self::new(ErrorCode::SessionChanged, text);
        let code = match error {
            HerdrError::Connect(error) => return crate::ssh::connect_failed(&error),
            HerdrError::Session(error) => return error.into(),
            HerdrError::WrongHost => ErrorCode::InvalidArgument,
            HerdrError::AlreadyOpen => ErrorCode::AlreadyExists,
            HerdrError::NotInstalled | HerdrError::NeedsUpdate(_) => ErrorCode::Unsupported,
            // The check or the attach could not be completed: nothing is
            // attached, and trying again is safe.
            HerdrError::CheckFailed(_)
            | HerdrError::Refused(_)
            | HerdrError::AttachFailed { .. } => ErrorCode::CheckFailed,
            HerdrError::Changed(HerdrChange::Reset) => {
                return changed(
                    "The Herdr core on this host was reset: it is another core now. This session is gone.",
                );
            }
            HerdrError::Changed(HerdrChange::WitnessChanged) => {
                return changed(
                    "Another Herdr terminal now has this address. This session is gone.",
                );
            }
            HerdrError::Changed(HerdrChange::Gone) => {
                return Self::new(ErrorCode::SessionGone, "Session ended on host.");
            }
            HerdrError::Changed(HerdrChange::Finished) => {
                return Self::new(
                    ErrorCode::SessionGone,
                    "The program in this Herdr terminal finished. Nothing was attached.",
                );
            }
            HerdrError::Restarted | HerdrError::Reset => ErrorCode::SessionChanged,
        };
        Self::new(code, message)
    }
}

/// A failed create. When the host had made the session already, `created`
/// holds its key and witness: the tab keeps them, and a retry attaches that
/// session and never creates another.
#[derive(Debug, Clone, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RuntimeCreateError {
    pub(crate) code: ErrorCode,
    pub(crate) message: String,
    /// The failure's class of spec 4.3, as a [`CommandError`] carries it.
    #[specta(optional)]
    pub(crate) class: Option<ErrorClassView>,
    pub(crate) created: Option<CreatedSessionView>,
}

impl From<CommandError> for RuntimeCreateError {
    fn from(error: CommandError) -> Self {
        Self {
            code: error.code,
            message: error.message,
            class: error.class,
            created: None,
        }
    }
}

/// What a create asks for. The `token` is the tab's own, the same for every
/// try of one create.
#[derive(Debug, Clone, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RuntimeCreateRequest {
    pub(crate) name: Option<String>,
    pub(crate) folder: Option<String>,
    pub(crate) token: Option<String>,
}

/// A creation token from the view: 32 lowercase hex digits.
fn creation_token(token: &str) -> Result<String, CommandError> {
    let valid = token.len() == 32
        && token
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if valid {
        Ok(token.to_owned())
    } else {
        Err(CommandError::new(
            ErrorCode::InvalidArgument,
            "the creation token is not 32 hex digits",
        ))
    }
}

/// The identity a failed create carries, when the host made the session.
fn created_of(error: &TmuxError) -> Option<CreatedSessionView> {
    match error {
        TmuxError::Created { key, witness, .. } => Some(CreatedSessionView {
            key: view_of(key),
            witness: witness_f64(*witness),
        }),
        _ => None,
    }
}

/// The identity of a session a create made before it failed.
#[derive(Debug, Clone, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CreatedSessionView {
    pub(crate) key: SessionKeyView,
    pub(crate) witness: f64,
}

/// A window of the session, as the view shows it.
#[derive(Debug, Clone, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TabWindowView {
    pub(crate) window: u32,
    pub(crate) pane: u32,
    pub(crate) name: String,
}

impl From<TabWindow> for TabWindowView {
    fn from(window: TabWindow) -> Self {
        Self {
            window: window.window.0,
            pane: window.pane.0,
            name: window.name,
        }
    }
}

/// What changes in a session attached through control mode.
#[derive(Debug, Clone, Serialize, Type)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub(crate) enum TopologyView {
    Window(TabWindowView),
    Renamed {
        window: u32,
        name: String,
    },
    Closed {
        window: u32,
    },
    /// How many windows the session has: more than the bar lists when it is
    /// past 256, the rest found through `runtime_windows`.
    Total {
        total: u32,
    },
    /// Another client split a window: it holds more panes, and `shown` is the
    /// one the view has, which stays attached.
    WindowSplit {
        window: u32,
        panes: Vec<u32>,
        shown: u32,
    },
    /// A window that was split holds one pane again: its notice goes.
    WindowUnsplit {
        window: u32,
    },
    /// Detached, the session gone, or the link lost.
    Ended {
        reason: Option<String>,
        lost: bool,
    },
}

struct ChannelTopology(Channel<TopologyView>);

impl TopologySink for ChannelTopology {
    fn send(&self, event: TopologyEvent) -> Result<(), SinkClosed> {
        let view = match event {
            TopologyEvent::Window(window) => TopologyView::Window(window.into()),
            TopologyEvent::Renamed { window, name } => TopologyView::Renamed {
                window: window.0,
                name,
            },
            TopologyEvent::Closed { window } => TopologyView::Closed { window: window.0 },
            TopologyEvent::Total { total } => TopologyView::Total {
                total: u32::try_from(total).unwrap_or(u32::MAX),
            },
            TopologyEvent::WindowSplit {
                window,
                panes,
                shown,
            } => TopologyView::WindowSplit {
                window: window.0,
                panes: panes.into_iter().map(|p| p.0).collect(),
                shown: shown.0,
            },
            TopologyEvent::WindowUnsplit { window } => {
                TopologyView::WindowUnsplit { window: window.0 }
            }
            TopologyEvent::Ended { reason, lost } => TopologyView::Ended { reason, lost },
        };
        self.0.send(view).map_err(|_| SinkClosed)
    }
}

/// The key of a session on the host the command names. The instance is
/// opaque to the view: it compares two for equality and sends back what it
/// was given.
#[derive(Debug, Clone, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionKeyView {
    pub(crate) instance: String,
    pub(crate) runtime_id: String,
}

/// What an attach or a create gives the view: the key and witness the host
/// confirmed, and how the session reaches the view.
#[derive(Debug, Clone, Serialize, Type)]
#[serde(rename_all = "camelCase", tag = "path")]
pub(crate) enum RuntimeAttachedView {
    /// Control mode: the view shows each window's pane with
    /// `runtime_pane_attach`.
    #[serde(rename_all = "camelCase")]
    Control {
        key: SessionKeyView,
        witness: f64,
        control: u32,
        windows: Vec<TabWindowView>,
        /// How many windows the session has: `windows` lists the first 256.
        total: u32,
    },
    /// tmux's own client on a PTY: one session streams to the channels given.
    #[serde(rename_all = "camelCase")]
    Pty {
        key: SessionKeyView,
        witness: f64,
        session: SessionHandle,
        /// A Herdr terminal's name and space, from the record its check read.
        herdr: Option<HerdrOriginView>,
        /// The stream may send an empty chunk where its first screen is
        /// complete. Without it (tmux before 3.2, a Herdr client) nothing
        /// says so. With it the chunk may still never come (tmux set not to
        /// write synchronized output). A pane waiting for a fresh screen opens
        /// input only on the chunk, the first screen's or a screen check's.
        first_screen_mark: bool,
        /// `runtime_screen_check` can ask tmux to draw this client's whole
        /// screen again: the stream then sends the empty chunk after that
        /// redraw. Not for a Herdr client.
        screen_check: bool,
        /// `runtime_herdr_screen` can read this Herdr client's screen as its
        /// core paints it for a new observer: a view whose screen matches it
        /// has a whole screen.
        screen_read: bool,
    },
}

/// A Herdr terminal's screen as its core painted it for a new observer: the
/// terminal's size, and the paint from its start to the mode that ends it.
#[derive(Debug, Clone, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HerdrScreenView {
    cols: u16,
    rows: u16,
    paint: Vec<u8>,
}

/// A Herdr terminal's name, and the space its label names.
#[derive(Debug, Clone, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HerdrOriginView {
    session: String,
    space: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum EndView {
    /// The server ran the kill. A scan confirms it.
    Requested,
    /// No server runs: the session is gone, and this call killed nothing.
    AlreadyGone,
}

fn control_id(control: u32) -> ControlId {
    ControlId::from(control)
}

/// The key as the domain holds it: all three parts checked.
fn key_of(host: &HostId, view: &SessionKeyView) -> Result<SessionKey, CommandError> {
    let invalid = |why: &str| CommandError::new(ErrorCode::InvalidArgument, why.to_owned());
    let instance = RuntimeInstance::parse(&view.instance)
        .map_err(|_| invalid("the runtime instance is not one"))?;
    // Only tmux sessions attach here: Herdr has its own adapter.
    if instance.kind() != tauminus_domain::RuntimeKind::Tmux {
        return Err(invalid("this runtime is not tmux"));
    }
    let runtime_id = tauminus_domain::tmux_session_id(&view.runtime_id)
        .ok_or_else(|| invalid("the session id is not a tmux one"))?;
    Ok(SessionKey::new(
        HostRef::Saved(host.clone()),
        instance,
        runtime_id,
    ))
}

/// The key of a session to attach: a tmux session, or a Herdr terminal
/// (`herdr:<core id>` and its address `t<n>`, ADR 0044).
fn attach_key_of(host: &HostId, view: &SessionKeyView) -> Result<SessionKey, CommandError> {
    let invalid = |why: &str| CommandError::new(ErrorCode::InvalidArgument, why.to_owned());
    let instance = RuntimeInstance::parse(&view.instance)
        .map_err(|_| invalid("the runtime instance is not one"))?;
    if instance.kind() != tauminus_domain::RuntimeKind::Herdr {
        return key_of(host, view);
    }
    let terminal = tauminus_domain::herdr_terminal_number(&view.runtime_id).is_some();
    let runtime_id = terminal
        .then(|| tauminus_domain::RuntimeId::parse(&view.runtime_id).ok())
        .flatten()
        .ok_or_else(|| invalid("the session id is not a Herdr terminal address"))?;
    Ok(SessionKey::new(
        HostRef::Saved(host.clone()),
        instance,
        runtime_id,
    ))
}

fn view_of(key: &SessionKey) -> SessionKeyView {
    SessionKeyView {
        instance: key.instance.as_str().to_owned(),
        runtime_id: key.runtime_id.as_str().to_owned(),
    }
}

/// A witness from the view, a whole number of seconds below 2^53.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "checked finite, whole and within 0 to 2^53 - 1 first"
)]
pub(crate) fn witness_of(value: f64) -> Result<u64, CommandError> {
    if value.is_finite() && value >= 0.0 && value.fract() == 0.0 && value <= MAX_WITNESS as f64 {
        Ok(value as u64)
    } else {
        Err(CommandError::new(
            ErrorCode::InvalidArgument,
            "the session witness is not a whole number of seconds",
        ))
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "a witness the host gave is at most 2^53 - 1, exact in an f64"
)]
pub(crate) fn witness_f64(witness: u64) -> f64 {
    witness.min(MAX_WITNESS) as f64
}

fn attached_view(attached: tauminus_app::Attached) -> Result<RuntimeAttachedView, CommandError> {
    let key = view_of(&attached.key);
    let witness = witness_f64(attached.witness);
    Ok(match attached.how {
        AttachedHow::Control(opened) => RuntimeAttachedView::Control {
            key,
            witness,
            control: u32::try_from(opened.control).map_err(|_| {
                CommandError::new(ErrorCode::Internal, "control id space exhausted")
            })?,
            windows: opened.windows.into_iter().map(Into::into).collect(),
            total: u32::try_from(opened.total).unwrap_or(u32::MAX),
        },
        AttachedHow::Pty(session) => RuntimeAttachedView::Pty {
            key,
            witness,
            session: SessionHandle::try_from(session)?,
            herdr: attached.origin.map(|origin| HerdrOriginView {
                session: origin.session,
                space: origin.space,
            }),
            first_screen_mark: attached.first_screen_mark,
            screen_check: attached.proof == ScreenProof::Check,
            screen_read: attached.proof == ScreenProof::Read,
        },
    })
}

/// Closes what an attach opened when its result never reached the view.
fn close_attached(
    app_tmux: &TmuxSessions,
    sessions: &tauminus_app::SessionManager,
    attached: &tauminus_app::Attached,
) {
    match &attached.how {
        AttachedHow::Control(opened) => app_tmux.retire(opened.control),
        AttachedHow::Pty(session) => {
            let _ = sessions.close(*session);
        }
    }
}

/// The attach of `key`. A session the backend holds a record of is an agent's:
/// the flag comes from the backend's records, never from the view, so no
/// password is filled into it and no agent is forwarded to it. A session that
/// is an agent's without a record here, after a restart, is found by the
/// marker it carries, which the attach reads on the host.
pub(crate) fn attach_request(
    agents: &tauminus_app::agents::AgentSessions,
    key: SessionKey,
    witness: Option<u64>,
    size: tauminus_domain::TerminalSize,
) -> AttachRequest {
    AttachRequest {
        agent: agents.is_agent(&key),
        key,
        witness,
        size,
    }
}

/// Attaches the session `key` names on saved host `id`, after the host's
/// server confirmed the key and `witness`. Control mode when the session
/// allows it, else tmux's own client, which streams to `on_output`. The
/// error says why a changed session cannot attach (`session_changed`,
/// `session_gone`) and that a failed check could not tell (`check_failed`).
#[tauri::command]
#[specta::specta]
#[expect(
    clippy::too_many_arguments,
    reason = "Tauri passes each IPC argument separately"
)]
pub(crate) async fn runtime_attach<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    id: String,
    attempt: u32,
    key: SessionKeyView,
    witness: Option<f64>,
    size: GridSize,
    on_topology: Channel<TopologyView>,
    on_output: Channel<OutputChunk>,
    on_exit: Channel<SessionExit>,
    on_prompt: Channel<PromptRequest>,
) -> Result<RuntimeAttachedView, CommandError> {
    use tauri::Manager as _;
    let host = parse_host(&id)?;
    let key = attach_key_of(&host, &key)?;
    let herdr = key.instance.kind() == tauminus_domain::RuntimeKind::Herdr;
    let witness = witness.map(witness_of).transpose()?;
    let opens = app.state::<PendingOpens>();
    let opening = opens.claim(attempt, &host, HostOpenKind::Runtime)?;
    let size = size.try_into()?;
    let connections = app.state::<Arc<tauminus_app::Connections>>();
    let tmux = app.state::<Arc<TmuxSessions>>();
    let sessions = app.state::<Arc<tauminus_app::SessionManager>>();
    let broker = app.state::<Arc<PromptBroker>>();
    let hosts = app.state::<crate::hosts::Hosts>();
    let vault = app.state::<Arc<tauminus_app::vault::Vault>>();
    let gate = app.state::<crate::sync::Gate>();
    let links = app.state::<Arc<crate::host_links::SavedLinks>>();
    let agents = app.state::<crate::agents::AgentsState>();
    // A PTY of a session never joins an agent record, so nothing is reserved
    // against the stream cap for it: see `AgentsState::pty_attached`.
    let sink = ChannelSink {
        output: on_output,
        exit: on_exit,
    };
    let monitor = crate::host_links::start_after_open(&hosts, &links, &host).await;
    let record_key = key.clone();
    let attached = opening
        .run(
            async {
                check_saved_host(&hosts, &host).await?;
                let dial = connections
                    .reserve_dial(&host)
                    .await
                    .map_err(SshOpenError::from)?;
                let login = login(&hosts, &vault, &gate, &id).await?;
                let access = ssh_hosts(&app)?;
                // A Herdr terminal attaches with the Herdr client in a PTY, after a
                // Rescan the person's click asked for. It owns no agent record and
                // is no tmux client of ours: its stream is the plain one.
                if herdr {
                    return Ok(tmux
                        .attach_herdr(
                            dial,
                            &login,
                            AttachRequest {
                                key,
                                witness,
                                size,
                                agent: false,
                            },
                            prompter(&broker, on_prompt),
                            sink,
                            &access,
                        )
                        .await?);
                }
                Ok(tmux
                    .attach(
                        dial,
                        &login,
                        attach_request(&agents.sessions, key, witness, size),
                        prompter(&broker, on_prompt),
                        ChannelTopology(on_topology),
                        sink,
                        &access,
                    )
                    .await?)
            },
            |attached| close_attached(&tmux, &sessions, attached),
        )
        .await?;
    // Before anything is awaited: a stream flagged as an agent's holds its output
    // for a screen model for 5 s. A PTY joins no record (it shows whichever window
    // is selected), so that hold is released at once, and only the restart
    // discovery of a marked session that holds a launch pane may make a row.
    if let AttachedHow::Pty(session) = &attached.how {
        crate::agents::release_pty(&sessions, *session);
    }
    // The restart discovery, with the host's link tracking, for either way of
    // attaching (a control client's panes join the row by their tags).
    agents
        .restore(
            &hosts,
            &links,
            &record_key,
            attached.session_key.as_ref(),
            &attached.launches,
            attached.session_cli,
        )
        .await;
    if let Some(monitor) = monitor {
        let _ = monitor.await;
    }
    attached_view(attached)
}

/// Makes a detached session on saved host `id` and attaches it. `name` is
/// 1 to 64 of `[A-Za-z0-9_.-]` and may not start with `-`; without one the
/// session is named after its token. A name that exists is refused
/// (`already_exists`), never joined.
#[tauri::command]
#[specta::specta]
#[expect(
    clippy::too_many_arguments,
    reason = "Tauri passes each IPC argument separately"
)]
pub(crate) async fn runtime_create<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    id: String,
    attempt: u32,
    request: RuntimeCreateRequest,
    size: GridSize,
    on_topology: Channel<TopologyView>,
    on_output: Channel<OutputChunk>,
    on_exit: Channel<SessionExit>,
    on_prompt: Channel<PromptRequest>,
) -> Result<RuntimeAttachedView, RuntimeCreateError> {
    use tauri::Manager as _;
    let RuntimeCreateRequest {
        name,
        folder,
        token,
    } = request;
    let host = parse_host(&id)?;
    let hosts = app.state::<crate::hosts::Hosts>();
    // The tab keeps one token for all its tries, so a try whose reply was
    // lost finds the session it made instead of making another.
    let token = match token {
        Some(token) => creation_token(&token)?,
        None => hosts
            .book()?
            .new_host_id()
            .map_err(|e| CommandError::new(ErrorCode::Internal, e.to_string()))?
            .to_string(),
    };
    let name = match name.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
        Some(name) => SessionName::parse(name)
            .map_err(|e| CommandError::new(ErrorCode::InvalidArgument, e.to_string()))?,
        None => SessionName::parse(&format!("tauminus-{}", &token[..8]))
            .map_err(|e| CommandError::new(ErrorCode::Internal, e.to_string()))?,
    };
    let opens = app.state::<PendingOpens>();
    let opening = opens.claim(attempt, &host, HostOpenKind::Runtime)?;
    let size = size.try_into()?;
    let connections = app.state::<Arc<tauminus_app::Connections>>();
    let tmux = app.state::<Arc<TmuxSessions>>();
    let sessions = app.state::<Arc<tauminus_app::SessionManager>>();
    let broker = app.state::<Arc<PromptBroker>>();
    let vault = app.state::<Arc<tauminus_app::vault::Vault>>();
    let gate = app.state::<crate::sync::Gate>();
    let links = app.state::<Arc<crate::host_links::SavedLinks>>();
    let monitor = crate::host_links::start_after_open(&hosts, &links, &host).await;
    let created = std::sync::Mutex::new(None);
    let progress = tauminus_app::CreateProgress::default();
    // Boxed: the attach's future is too large to keep on the stack.
    let attached = Box::pin(opening.run(
        async {
            check_saved_host(&hosts, &host).await?;
            let dial = connections
                .reserve_dial(&host)
                .await
                .map_err(SshOpenError::from)?;
            let mut login = login(&hosts, &vault, &gate, &id).await?;
            login.target.session.shell = app
                .state::<crate::preflight::PreflightState>()
                .saved_shell(&login)
                .await;
            let access = ssh_hosts(&app)?;
            let sink = ChannelSink {
                output: on_output,
                exit: on_exit,
            };
            tmux.create(
                dial,
                &login,
                &name,
                folder.as_deref(),
                &token,
                size,
                prompter(&broker, on_prompt),
                ChannelTopology(on_topology),
                sink,
                &access,
                &progress,
            )
            .await
            .map_err(|error| {
                if let Some(view) = created_of(&error) {
                    *created.lock().unwrap_or_else(PoisonError::into_inner) = Some(view);
                }
                CommandError::from(error)
            })
        },
        |attached| close_attached(&tmux, &sessions, attached),
    ))
    .await;
    if let Some(monitor) = monitor {
        let _ = monitor.await;
    }
    match attached {
        Ok(attached) => Ok(attached_view(attached)?),
        Err(error) => Err(create_failure(
            error,
            created
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take(),
            &progress,
        )),
    }
}

/// The error of a failed create. A cancellation drops the call, so what it
/// had reached is read from `progress`: a session the host confirmed travels
/// with the error, and a create that was sent with no answer is unconfirmed,
/// not cancelled, since the session may exist. The tab keeps its token, so
/// the next try finds it. O(1).
fn create_failure(
    error: CommandError,
    created: Option<CreatedSessionView>,
    progress: &tauminus_app::CreateProgress,
) -> RuntimeCreateError {
    let mut failure = RuntimeCreateError::from(error);
    if failure.code != ErrorCode::Cancelled {
        failure.created = created;
        return failure;
    }
    if let Some((key, witness)) = progress.made() {
        failure.created = Some(CreatedSessionView {
            key: view_of(&key),
            witness: witness_f64(witness),
        });
    } else if progress.unconfirmed() {
        failure.code = ErrorCode::Unconfirmed;
        "The request was sent and its result is not known. Try again to find the session."
            .clone_into(&mut failure.message);
    }
    failure
}

fn ssh_hosts<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> Result<Arc<tauminus_app::SshHosts>, CommandError> {
    use tauri::Manager as _;
    app.try_state::<Arc<tauminus_app::SshHosts>>()
        .map(|state| Arc::clone(&state))
        .ok_or_else(|| {
            CommandError::new(ErrorCode::Unavailable, "Saved host access is unavailable")
        })
}

/// Shows `pane` of `window` of control client `control` in a session of its
/// own. The window must hold the pane: otherwise `window_changed`, and nothing
/// is shown.
#[tauri::command]
#[specta::specta]
#[expect(
    clippy::too_many_arguments,
    reason = "Tauri passes each IPC argument separately"
)]
pub(crate) async fn runtime_pane_attach(
    tmux: State<'_, Arc<TmuxSessions>>,
    agents: State<'_, crate::agents::AgentsState>,
    control: u32,
    window: u32,
    pane: u32,
    size: GridSize,
    on_output: Channel<OutputChunk>,
    on_exit: Channel<SessionExit>,
) -> Result<SessionHandle, CommandError> {
    // One path for a pane's stream: wrap the sink, show the pane, set the held tap
    // before anything is asked, read the pane's tag and enrol it. See
    // `AgentSessions::show_pane`.
    let session = agents
        .show_pane(
            &tmux,
            control_id(control),
            WindowId(window),
            PaneId(pane),
            size.try_into()?,
            ChannelSink {
                output: on_output,
                exit: on_exit,
            },
        )
        .await?;
    SessionHandle::try_from(session)
}

/// One page of the windows of an attached session, for the overflow list.
#[derive(Debug, Clone, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WindowPageView {
    /// Every window the session has.
    pub(crate) total: u32,
    /// How many match the query.
    pub(crate) matched: u32,
    /// The page. Each window on it can be shown with `runtime_pane_attach`.
    pub(crate) windows: Vec<TabWindowView>,
}

/// The windows of an attached session whose name or number holds `query`
/// (all when it is empty), `limit` at most 100 from `offset`, read from tmux
/// now. A window on the page can be shown like any other.
#[tauri::command]
#[specta::specta]
pub(crate) async fn runtime_windows(
    tmux: State<'_, Arc<TmuxSessions>>,
    control: u32,
    query: String,
    offset: u32,
    limit: u32,
) -> Result<WindowPageView, CommandError> {
    let page = tmux
        .windows_page(control_id(control), &query, offset as usize, limit as usize)
        .await?;
    Ok(WindowPageView {
        total: u32::try_from(page.total).unwrap_or(u32::MAX),
        matched: u32::try_from(page.matched).unwrap_or(u32::MAX),
        windows: page.items.into_iter().map(Into::into).collect(),
    })
}

/// Finds a window a list offered on the host now and tracks it, so showing it
/// works however many pages came after. A window that closed since answers
/// `window_gone`.
#[tauri::command]
#[specta::specta]
pub(crate) async fn runtime_window_resolve(
    tmux: State<'_, Arc<TmuxSessions>>,
    control: u32,
    window: u32,
) -> Result<TabWindowView, CommandError> {
    let shown = tmux
        .resolve_window(control_id(control), WindowId(window))
        .await?;
    Ok(shown.into())
}

/// A new window in the attached session; it comes back as a topology event.
#[tauri::command]
#[specta::specta]
pub(crate) async fn runtime_window_new(
    tmux: State<'_, Arc<TmuxSessions>>,
    control: u32,
) -> Result<(), CommandError> {
    Ok(tmux.new_window(control_id(control))?)
}

/// Leaves the session running and stops showing it (control mode; a session
/// attached with tmux's own client detaches when its terminal closes).
#[tauri::command]
#[specta::specta]
pub(crate) async fn runtime_detach(
    tmux: State<'_, Arc<TmuxSessions>>,
    control: u32,
) -> Result<(), CommandError> {
    Ok(tmux.detach(control_id(control))?)
}

/// Asks tmux to draw the whole screen of `session`, tmux's own client of a
/// session on saved host `id`, again, and to mark it on the stream once
/// drawn: the empty chunk on `on_output`. Runs on the host's live connection
/// only, and never asks the person anything: with no live connection the
/// check fails as `unavailable`, and the view asks again later. A check whose
/// mark never comes leaves the pane as it was.
#[tauri::command]
#[specta::specta]
pub(crate) async fn runtime_screen_check<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    id: String,
    session: SessionHandle,
) -> Result<(), CommandError> {
    use tauri::Manager as _;
    let host = parse_host(&id)?;
    check_saved_host(&app.state::<crate::hosts::Hosts>(), &host).await?;
    let connections = app.state::<Arc<tauminus_app::Connections>>();
    let tmux = app.state::<Arc<TmuxSessions>>();
    let hosts = app.state::<crate::hosts::Hosts>();
    let vault = app.state::<Arc<tauminus_app::vault::Vault>>();
    let gate = app.state::<crate::sync::Gate>();
    let login = login(&hosts, &vault, &gate, &id).await?;
    let connection = connections
        .live(&login)
        .ok_or_else(|| CommandError::new(ErrorCode::Unavailable, "The host is not connected."))?;
    let access = ssh_hosts(&app)?;
    Ok(tmux
        .check_screen(&connection, &login, session.into(), &access)
        .await?)
}

/// Reads the screen of `session`, a Herdr client of a terminal on saved
/// host `id`, as the terminal's core paints it for a new observer now, on
/// the socket and for the core, terminal and creation time the attach
/// verified. Runs on the host's live connection only, and never asks the
/// person anything: with no live connection it fails as `unavailable`, and
/// the view asks again later. A paint that did not arrive whole fails as
/// `check_failed`.
#[tauri::command]
#[specta::specta]
pub(crate) async fn runtime_herdr_screen<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    id: String,
    session: SessionHandle,
) -> Result<HerdrScreenView, CommandError> {
    use tauri::Manager as _;
    let host = parse_host(&id)?;
    check_saved_host(&app.state::<crate::hosts::Hosts>(), &host).await?;
    let connections = app.state::<Arc<tauminus_app::Connections>>();
    let tmux = app.state::<Arc<TmuxSessions>>();
    let hosts = app.state::<crate::hosts::Hosts>();
    let vault = app.state::<Arc<tauminus_app::vault::Vault>>();
    let gate = app.state::<crate::sync::Gate>();
    let login = login(&hosts, &vault, &gate, &id).await?;
    let connection = connections
        .live(&login)
        .ok_or_else(|| CommandError::new(ErrorCode::Unavailable, "The host is not connected."))?;
    let access = ssh_hosts(&app)?;
    let screen = tmux
        .read_herdr_screen(&connection, &login, session.into(), &access)
        .await?;
    Ok(HerdrScreenView {
        cols: screen.cols,
        rows: screen.rows,
        paint: screen.paint,
    })
}

/// Renames the session in the server that holds it, which checks the key and
/// the witness itself.
#[tauri::command]
#[specta::specta]
pub(crate) async fn runtime_rename<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    id: String,
    key: SessionKeyView,
    witness: f64,
    name: String,
    on_prompt: Channel<PromptRequest>,
) -> Result<(), CommandError> {
    use tauri::Manager as _;
    let host = parse_host(&id)?;
    let key = key_of(&host, &key)?;
    let witness = witness_of(witness)?;
    let name = SessionName::parse(name.trim())
        .map_err(|e| CommandError::new(ErrorCode::InvalidArgument, e.to_string()))?;
    check_saved_host(&app.state::<crate::hosts::Hosts>(), &host).await?;
    let connections = app.state::<Arc<tauminus_app::Connections>>();
    let tmux = app.state::<Arc<TmuxSessions>>();
    let broker = app.state::<Arc<PromptBroker>>();
    let hosts = app.state::<crate::hosts::Hosts>();
    let vault = app.state::<Arc<tauminus_app::vault::Vault>>();
    let gate = app.state::<crate::sync::Gate>();
    let dial = connections
        .reserve_dial(&host)
        .await
        .map_err(SshOpenError::from)?;
    let login = login(&hosts, &vault, &gate, &id).await?;
    let access = ssh_hosts(&app)?;
    Ok(tmux
        .rename(
            dial,
            &login,
            &key,
            witness,
            name,
            prompter(&broker, on_prompt),
            &access,
        )
        .await?)
}

/// Ends the session in the server that holds it, bound to the verified key
/// and witness. An answer that is not one of the documented ones is
/// `unconfirmed`: the call is not repeated, and a scan decides.
#[tauri::command]
#[specta::specta]
pub(crate) async fn runtime_end<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    id: String,
    key: SessionKeyView,
    witness: f64,
    on_prompt: Channel<PromptRequest>,
) -> Result<EndView, CommandError> {
    use tauri::Manager as _;
    let host = parse_host(&id)?;
    let key = key_of(&host, &key)?;
    let witness = witness_of(witness)?;
    check_saved_host(&app.state::<crate::hosts::Hosts>(), &host).await?;
    let connections = app.state::<Arc<tauminus_app::Connections>>();
    let tmux = app.state::<Arc<TmuxSessions>>();
    let broker = app.state::<Arc<PromptBroker>>();
    let hosts = app.state::<crate::hosts::Hosts>();
    let vault = app.state::<Arc<tauminus_app::vault::Vault>>();
    let gate = app.state::<crate::sync::Gate>();
    let dial = connections
        .reserve_dial(&host)
        .await
        .map_err(SshOpenError::from)?;
    let login = login(&hosts, &vault, &gate, &id).await?;
    let access = ssh_hosts(&app)?;
    let outcome = tmux
        .end(
            dial,
            &login,
            &key,
            witness,
            prompter(&broker, on_prompt),
            &access,
        )
        .await?;
    Ok(match outcome {
        EndOutcome::Requested => EndView::Requested,
        EndOutcome::AlreadyGone => EndView::AlreadyGone,
    })
}

/// Start core: runs `hc server start` on saved host `id` (ADR 0044). A core
/// that runs already stays as it is. Only the person's click sends it: Herdr
/// tabs restored on launch, reconnect or wake run no Herdr command.
#[tauri::command]
#[specta::specta]
pub(crate) async fn runtime_herdr_start<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    id: String,
    on_prompt: Channel<PromptRequest>,
) -> Result<(), CommandError> {
    use tauri::Manager as _;
    let host = parse_host(&id)?;
    check_saved_host(&app.state::<crate::hosts::Hosts>(), &host).await?;
    let connections = app.state::<Arc<tauminus_app::Connections>>();
    let tmux = app.state::<Arc<TmuxSessions>>();
    let broker = app.state::<Arc<PromptBroker>>();
    let hosts = app.state::<crate::hosts::Hosts>();
    let vault = app.state::<Arc<tauminus_app::vault::Vault>>();
    let gate = app.state::<crate::sync::Gate>();
    let dial = connections
        .reserve_dial(&host)
        .await
        .map_err(SshOpenError::from)?;
    let login = login(&hosts, &vault, &gate, &id).await?;
    let access = ssh_hosts(&app)?;
    Ok(tmux
        .start_herdr(dial, &login, prompter(&broker, on_prompt), &access)
        .await?)
}

#[cfg(test)]
mod tests;

// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The agent CLIs and their sessions over IPC: the capability matrix the
//! launcher and Settings show (spec 9.1-R5), and the Agents list of every
//! host with start, cancel, resume and seen (9.1, 9.2, ADR 0037, ADR 0038).

use std::sync::{Arc, Mutex, PoisonError};

use serde::{Deserialize, Serialize};
use specta::Type;
use tauminus_agents::journal::{JournalReader, ReadEnd, Watched, journal_channel};
use tauminus_agents::{Capabilities, Support, matrix};
use tauminus_app::HostBook;
use tauminus_app::agents::{
    AgentChange, AgentError, AgentRow, AgentSessions, ListEvent, StartRequest,
};
use tauminus_app::ports::{
    AgentEventSource, AgentInventory, AgentRuntime, AgentRuntimeError, AgentStart, AgentStarted,
    BoxFuture, EventSourceError, FoundAgent, HelperLocator, InventoryError, ProcessCheck,
    Reconciled, ScreenModel,
};
use tauminus_app::preflight::Preflight;
use tauminus_domain::agent_launch::{AgentCli, LaunchToken};
use tauminus_domain::agent_status::{Activity, HostTime, InputKind, Source, TurnResult};
use tauminus_domain::preflight::{CheckStatus, HostInventory};
use tauminus_domain::{
    HostId, HostRef, LaunchPane, OsFamily, ProjectId, RuntimeId, RuntimeInstance, SessionId,
    SessionKey, TerminalSize,
};
use tauri::State;
use tauri::ipc::Channel;

use crate::ipc::{CommandError, ErrorCode, SessionHandle};

#[cfg(test)]
mod model_tests;
pub(crate) mod plain;
#[cfg(test)]
mod tests;

/// Whether a capability can be used, and why not.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(tag = "state", rename_all = "camelCase")]
pub(crate) enum SupportView {
    Available,
    /// Available on some hosts only; the reason names which.
    Limited {
        reason: String,
    },
    /// Needs the user's yes first.
    NeedsConsent {
        reason: String,
    },
    Unavailable {
        reason: String,
    },
}

impl From<Support> for SupportView {
    fn from(support: Support) -> Self {
        match support {
            Support::Available => Self::Available,
            Support::Limited(reason) => Self::Limited {
                reason: reason.to_owned(),
            },
            Support::NeedsConsent(reason) => Self::NeedsConsent {
                reason: reason.to_owned(),
            },
            Support::Unavailable(reason) => Self::Unavailable {
                reason: reason.to_owned(),
            },
        }
    }
}

/// The strongest status source a launch has. With `process` alone the
/// status stays Unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum StatusSourceView {
    Hook,
    Osc7501,
    Screen,
    Process,
}

impl From<Source> for StatusSourceView {
    fn from(source: Source) -> Self {
        match source {
            Source::Hook => Self::Hook,
            Source::Osc7501 => Self::Osc7501,
            Source::Screen => Self::Screen,
            // Weak evidence never holds a status, so it is never a launch's
            // source; it says as little as the process.
            Source::Weak | Source::Process => Self::Process,
        }
    }
}

/// One agent CLI's row of the matrix.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AgentCapabilitiesView {
    /// `claude-code`, `codex`, `opencode`, `gemini-cli` or `custom`.
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) launch: SupportView,
    pub(crate) status: StatusSourceView,
    /// What limits the status source.
    pub(crate) status_note: Option<String>,
    pub(crate) structured: SupportView,
    pub(crate) resume: SupportView,
    pub(crate) pre_tool_hook: SupportView,
}

impl From<Capabilities> for AgentCapabilitiesView {
    fn from(caps: Capabilities) -> Self {
        Self {
            id: caps.cli.id().to_owned(),
            name: caps.cli.name().to_owned(),
            launch: caps.launch.into(),
            status: caps.status.into(),
            status_note: caps.status_note.map(str::to_owned),
            structured: caps.structured.into(),
            resume: caps.resume.into(),
            pre_tool_hook: caps.pre_tool_hook.into(),
        }
    }
}

/// The OS of the host an agent would run on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum HostFamilyView {
    Posix,
    Windows,
}

impl From<HostFamilyView> for OsFamily {
    fn from(family: HostFamilyView) -> Self {
        match family {
            HostFamilyView::Posix => Self::Posix,
            HostFamilyView::Windows => Self::Windows,
        }
    }
}

/// Every agent CLI's capabilities on a host of `family`, in the order the
/// launcher lists them. Without a family (the host's OS is not known yet),
/// a capability that depends on it is `limited` with the condition.
#[tauri::command]
#[specta::specta]
pub(crate) fn agent_capabilities(family: Option<HostFamilyView>) -> Vec<AgentCapabilitiesView> {
    matrix(family.map(Into::into))
        .into_iter()
        .map(Into::into)
        .collect()
}

/// The agent sessions of every host, and the subscriptions to their list.
pub(crate) struct AgentsState {
    pub(crate) sessions: Arc<AgentSessions>,
    /// The screen model of agent panes: what a pane shows becomes status.
    screens: Arc<dyn ScreenModel>,
    streams: Mutex<Vec<tauri::async_runtime::JoinHandle<()>>>,
    /// The hosts whose link the records follow, one task each, for the link as it
    /// is now.
    watching: LinkTasks,
    /// The other two sources of status: what reads a host's panes, and what
    /// reads its hook journal.
    sources: Arc<Sources>,
    /// Per host, the process check and the journal reader that run for it.
    feeds: Arc<Mutex<std::collections::HashMap<HostId, Feeds>>>,
    /// The hosts whose link is watched to start their feeds when it comes up, one
    /// task each, for the link as it is now.
    relinking: LinkTasks,
}

/// The tasks that follow the link of a host, one per host, each for one link
/// incarnation: the number `HostLinks` gave the host's `Link` entry when it made
/// it. A host that is removed and added again with the same id has a new entry
/// with a greater number, while a task of the old one can still be running (it
/// ends when it sees its channel close). The number is the identity because it is
/// exact and ordered: the same number is the same link (a reconnect keeps it), a
/// greater one replaces the registration, and a caller that holds a smaller one
/// than the registered one is behind (it read the link before the host was
/// removed and restored) and changes nothing.
///
/// The registered task is wrapped by a task whose drop guard ends the entry when
/// the task ends or is cancelled, and only if the entry is still the one it made:
/// an old task that ends after its replacement was registered leaves the
/// replacement alone. The replaced task is not aborted: its channel is closed or
/// closing, it ends itself, and what it does on the way out is identity-checked in
/// the use case.
///
/// The task is made under the lock, so the order of registrations here is the
/// order the use case sees them in. The wrapper is made after the lock is let
/// go: a runtime that is shut down cancels a task as it is made, which runs the
/// guard, and the guard takes the lock.
#[derive(Default)]
pub(crate) struct LinkTasks {
    entries: Arc<Mutex<std::collections::HashMap<HostId, LinkTask>>>,
    made: std::sync::atomic::AtomicU64,
}

struct LinkTask {
    incarnation: u64,
    number: u64,
    inner: tokio::task::AbortHandle,
}

/// Ends the entry `number` of `host`, if it is still the host's, and the task it
/// wraps.
struct LinkTaskEnd {
    entries: Arc<Mutex<std::collections::HashMap<HostId, LinkTask>>>,
    host: HostId,
    number: u64,
    inner: tokio::task::AbortHandle,
}

impl Drop for LinkTaskEnd {
    fn drop(&mut self) {
        self.inner.abort();
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if entries
            .get(&self.host)
            .is_some_and(|entry| entry.number == self.number)
        {
            entries.remove(&self.host);
        }
    }
}

impl LinkTasks {
    /// Registers the task `spawn` makes for `host` on the link of `incarnation`,
    /// unless a task of the same incarnation is registered and still running, or
    /// one of a later incarnation is registered. Whether one was started.
    fn ensure(
        &self,
        host: &HostId,
        incarnation: u64,
        spawn: impl FnOnce() -> tokio::task::JoinHandle<()>,
    ) -> bool {
        let (number, inner) = {
            let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
            if entries.get(host).is_some_and(|entry| {
                entry.incarnation > incarnation
                    || (entry.incarnation == incarnation && !entry.inner.is_finished())
            }) {
                return false;
            }
            let number = self.made.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            let inner = spawn();
            entries.insert(
                host.clone(),
                LinkTask {
                    incarnation,
                    number,
                    inner: inner.abort_handle(),
                },
            );
            (number, inner)
        };
        let end = LinkTaskEnd {
            entries: Arc::clone(&self.entries),
            host: host.clone(),
            number,
            inner: inner.abort_handle(),
        };
        tokio::spawn(async move {
            let _end = end;
            let _ = inner.await;
        });
        true
    }

    #[cfg(test)]
    pub(crate) fn contains(&self, host: &HostId) -> bool {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(host)
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }
}

/// List subscriptions at once: one per window is the norm.
const MAX_LIST_STREAMS: usize = 16;

/// How long the process check of a host waits between two reads of its panes:
/// one exec call per host per interval, however many agents there are.
pub(crate) const PROCESS_EVERY: std::time::Duration = std::time::Duration::from_secs(5);

/// What a journal reader waits before it opens its stream again, and the longer
/// wait after the host refused it.
pub(crate) const JOURNAL_RETRY: std::time::Duration = std::time::Duration::from_secs(5);

#[cfg(test)]
pub(crate) use tauminus_app::agents::{TAG_QUERY_WAIT, hold_for_enrolment, within_tag_wait};

/// A tmux client on a PTY shows whichever window of its session is selected, and
/// the user can change that at any time, so nothing can show its screen to be the
/// agent's pane. Such a stream never joins a record, replaces and closes no
/// stream, and feeds no screen model: only a stream bound to the agent's own pane
/// does ([`AgentSessions::enroll_launch`]). It keeps its agent protections (no
/// fill, no forwarding), and its output is released from the pump's hold for a
/// screen model.
pub(crate) fn release_pty(manager: &tauminus_app::SessionManager, session: SessionId) {
    if manager.meta(session).is_ok_and(|meta| meta.agent) {
        let _ = manager.set_tap(session, tauminus_app::TapKind::Agent, None);
    }
}

/// A host that refused the stream (no verified helper) is asked this many times
/// more rarely than one whose link dropped.
const JOURNAL_REFUSED_FACTOR: u32 = 12;
/// The longest wait between two streams, and how long a stream must have run to
/// count as a working one, both as multiples of the retry (5 s): 5 min and 30 s.
const JOURNAL_BACKOFF_CAP: u32 = 60;
const JOURNAL_STABLE_FACTOR: u32 = 6;

/// What feeds the rows besides an attached pane's screen.
pub(crate) struct Sources {
    /// Reads the host's panes for the agents' processes. `None` where the saved
    /// hosts could not be read: the rows then say the process is not checked.
    pub(crate) process: Option<Arc<dyn ProcessCheck>>,
    pub(crate) process_every: std::time::Duration,
    /// Where the guard helper is on a host. A journal is read only where it is
    /// known.
    pub(crate) helper: Arc<dyn HelperLocator>,
    /// The journal stream of a host. `None` where nothing can open one.
    pub(crate) journal: Option<Arc<dyn AgentEventSource>>,
    /// What a journal reader waits before it opens its stream again.
    pub(crate) journal_retry: std::time::Duration,
    /// The launch keys the journal readers read by.
    pub(crate) watched: Watched,
}

/// The locator of a build without the saved hosts: no helper is known on any
/// host, so no hook is planned and no journal is read, and the rows say so
/// rather than "hook events are not read". Where the saved hosts exist, they
/// are the locator: they look for a helper an install of ADR 0045 put on the
/// host and verify it.
pub(crate) struct NoHelperKnown;

impl HelperLocator for NoHelperKnown {
    fn path<'a>(&'a self, _host: &'a HostRef) -> BoxFuture<'a, Option<String>> {
        Box::pin(async { None })
    }
}

/// The tasks one host has: its process check and its journal reader.
#[derive(Default)]
pub(crate) struct Feeds {
    /// The link incarnation the tasks below were started for: its number and its
    /// channel.
    incarnation: u64,
    link: Option<tokio::sync::watch::Receiver<tauminus_app::host_links::LinkStatus>>,
    process: Option<tokio::task::JoinHandle<()>>,
    journal: Option<tokio::task::JoinHandle<()>>,
    /// Wakes the journal reader out of its wait between two streams: the link
    /// came back, so the stream is opened now.
    nudge: Arc<tokio::sync::Notify>,
    /// Counts the probes of the host's helper that began: an answer is taken only
    /// if no probe began after its own, since a probe that began later asked a
    /// newer connection.
    probes: u64,
}

impl AgentsState {
    pub(crate) fn new(
        sessions: Arc<AgentSessions>,
        screens: Arc<dyn ScreenModel>,
        sources: Sources,
    ) -> Self {
        Self {
            sessions,
            screens,
            streams: Mutex::default(),
            watching: LinkTasks::default(),
            sources: Arc::new(sources),
            feeds: Arc::default(),
            relinking: LinkTasks::default(),
        }
    }

    /// The launch key the restart discovery may give the session `key`, or `None`
    /// when it makes no row. The identity comes from the session's own marker:
    /// `marker` is the key the session's `TAUMINUS_AGENT` holds (a start set it to
    /// the key of the agent it made), and a pane is bound to the session only when
    /// its tag has exactly that key and the pid of the pane's own process (the
    /// panes in `launches` are the ones whose tag names their own process). A marker
    /// that holds no key, a marker key that matches no pane or more than one, and a
    /// key that another session's record already has make no row (the safest:
    /// an unbound row would have no identity to find a stream, a journal line or a
    /// process by, and must not take another record's). A pane tagged with another
    /// key, such as another agent's window linked into this session, is never
    /// bound to this session and does not stop that agent's own record from
    /// owning its token.
    fn discovery_identity(
        &self,
        key: &SessionKey,
        marker: Option<&LaunchToken>,
        launches: &[tauminus_app::PaneLaunch],
    ) -> Option<(LaunchToken, LaunchPane)> {
        let marker = marker?;
        let mut matching = launches.iter().filter(|launch| &launch.agent == marker);
        let only = matching.next()?;
        if matching.next().is_some() {
            return None;
        }
        self.sessions
            .launches_owner(key, std::slice::from_ref(only))
            .is_none_or(|owner| &owner == key)
            .then(|| (marker.clone(), only.pane))
    }

    /// The restart discovery, for a PTY and for a control client. The row is made
    /// with link tracking in the same step: the host's agent link watcher is
    /// registered first (as `agent_start` does), the row gets the launch key of the
    /// session's launch pane so the pane's own stream can find it
    /// (`launch_record`) and no pane is known, and it starts from the current link
    /// state: a link that is down makes it stale at once, and the watcher marks it
    /// when the link goes and follows the existing rules when it returns. A PTY is
    /// never the row's stream and is no evidence of its screen, so its end changes
    /// nothing about the row. The session's panes are shown by streams of their own
    /// after this, and the one whose tag names the key joins the row.
    pub(crate) async fn restore(
        &self,
        hosts: &crate::hosts::Hosts,
        links: &crate::host_links::SavedLinks,
        key: &SessionKey,
        marker: Option<&LaunchToken>,
        launches: &[tauminus_app::PaneLaunch],
        cli: Option<AgentCli>,
    ) {
        if !self.verify(key, marker, launches) {
            return;
        }
        let status = self.track_host(hosts, links, &key.host).await;
        let lost = status
            .as_ref()
            .is_some_and(|status| status.borrow().is_lost());
        self.adopt(key, marker, launches, cli, lost);
        // The host's helper is looked for, which can take as long as the host
        // takes to answer, after the row and its key exist: the terminal that is
        // being attached does not wait for it.
        if let Some(status) = status {
            let (sessions, sources, feeds) = (
                Arc::clone(&self.sessions),
                Arc::clone(&self.sources),
                Arc::clone(&self.feeds),
            );
            let host = key.host.clone();
            tokio::spawn(async move {
                drive_feeds(&sessions, &sources, &feeds, &host, status).await;
            });
        }
    }

    /// The first step of a restore: the launch key the session's own marker and a
    /// pane's tag agree on is verified, and only such a key is watched. After a
    /// restart the journal reader's set is empty, and a hook line of a key that is not
    /// in it is dropped. The key goes in before the host's feeds start, so no line of
    /// this agent is read first.
    ///
    /// A reader that already runs for another agent passed this one's events before
    /// it was watched, and its cursor is on: the reader kept them (bounded, per host),
    /// and they are given back here, to go to the row in order, so an agent that is
    /// still waiting at a prompt is not Unknown until another event comes. The
    /// numbers of a restored row start from its first report.
    pub(crate) fn verify(
        &self,
        key: &SessionKey,
        marker: Option<&LaunchToken>,
        launches: &[tauminus_app::PaneLaunch],
    ) -> bool {
        let Some((token, _pane)) = self.discovery_identity(key, marker, launches) else {
            return false;
        };
        // The key goes in and the retained history goes to the use case in one step
        // (under the set's lock): the history is the front of the key's queue, and
        // every live line of the key, which can only come after, is behind it. The
        // row, when it is made, takes the whole queue in order, under one lock.
        self.sources
            .watched
            .watch_and_hand(&key.host, &token, |early| {
                self.sessions.replay(&key.host, &token, early);
            });
        true
    }

    /// The second step: the row, from the link state as it was read (`lost`), and
    /// what the reader kept for the key.
    pub(crate) fn adopt(
        &self,
        key: &SessionKey,
        marker: Option<&LaunchToken>,
        launches: &[tauminus_app::PaneLaunch],
        cli: Option<AgentCli>,
        lost: bool,
    ) {
        // A row made while the link is down is stale at once. The host's own loss
        // is the link watcher's to set (it is the one writer of it, so the order of
        // a read here and a pass of the watcher cannot leave a loss behind a link that
        // is up), and its first pass does it from the link as it is.
        if self.discover(key, marker, launches, cli) && lost {
            self.sessions.mark_stale(key);
        }
    }

    /// Makes the bare row of the restart discovery, if it applies: see
    /// [`Self::restore`]. `true` when a row was made. A record that is there
    /// already (Duplicate) keeps what it has.
    pub(crate) fn discover(
        &self,
        key: &SessionKey,
        marker: Option<&LaunchToken>,
        launches: &[tauminus_app::PaneLaunch],
        cli: Option<AgentCli>,
    ) -> bool {
        let Some((token, pane)) = self.discovery_identity(key, marker, launches) else {
            return false;
        };
        self.sessions
            .restored(key.clone(), token, pane, cli)
            .is_ok()
    }

    /// Shows `pane` of `window` of the control client `control` and enrols its
    /// stream where its launch tag says it belongs: see
    /// [`AgentSessions::show_pane`], the one path a pane's stream takes.
    pub(crate) async fn show_pane(
        &self,
        tmux: &tauminus_app::TmuxSessions,
        control: tauminus_app::ControlId,
        window: tauminus_domain::WindowId,
        pane: tauminus_domain::PaneId,
        size: TerminalSize,
        sink: impl tauminus_app::ports::OutputSink,
    ) -> Result<SessionId, tauminus_app::TmuxError> {
        self.sessions
            .show_pane(tmux, &*self.screens, control, window, pane, size, sink)
            .await
    }

    /// [`AgentSessions::enroll_after`] with this state's screen model.
    #[cfg(test)]
    pub(crate) async fn enroll_after(
        &self,
        read: impl Future<Output = Option<tauminus_app::PaneLaunch>>,
        session: SessionId,
        stream: &tauminus_app::agents::StreamHandle,
        size: TerminalSize,
        held: &tauminus_app::agents::HeldTap,
    ) {
        self.sessions
            .enroll_after(read, session, stream, &*self.screens, size, held)
            .await;
    }

    /// [`AgentSessions::enroll_launch`] with this state's screen model.
    #[cfg(test)]
    pub(crate) fn enroll_launch(
        &self,
        launch: Option<tauminus_app::PaneLaunch>,
        session: SessionId,
        stream: &tauminus_app::agents::StreamHandle,
        size: TerminalSize,
        held: &tauminus_app::agents::HeldTap,
    ) {
        self.sessions
            .enroll_launch(launch, session, stream, &*self.screens, size, held);
    }

    /// Makes the records of `host` follow its link. An agent starts over the
    /// shared connection of the host, so the host monitor is started for it
    /// (it does not prompt or reset a link in use), and a drop of that
    /// connection is then seen: the records stay and go stale (9.2-R13). The
    /// helper is looked for and the feeds are started before this returns.
    pub(crate) async fn watch_host(
        &self,
        hosts: &crate::hosts::Hosts,
        links: &crate::host_links::SavedLinks,
        host: &HostRef,
    ) {
        if let Some(status) = self.track_host(hosts, links, host).await {
            start_feeds(&self.sessions, &self.sources, &self.feeds, host, status).await;
        }
    }

    /// The part of [`Self::watch_host`] that does not wait for the host: starts the
    /// monitor, puts the host's records and feeds on its link, and gives the
    /// link's status. `None` for a host that is not a saved one (this computer,
    /// or one the book does not hold): nothing is watched or started for it.
    async fn track_host(
        &self,
        hosts: &crate::hosts::Hosts,
        links: &crate::host_links::SavedLinks,
        host: &HostRef,
    ) -> Option<tokio::sync::watch::Receiver<tauminus_app::host_links::LinkStatus>> {
        let HostRef::Saved(id) = host else {
            return None;
        };
        let monitor = crate::host_links::start_after_open(hosts, links, id).await?;
        tauri::async_runtime::spawn(monitor);
        let (status, incarnation) = links.status_with_incarnation(id)?;
        self.follow_link(id, host, &status, incarnation);
        Some(status)
    }

    /// Puts the watcher, the relink task and the feeds of `id` on the link `status`
    /// is of. The registrations are by the link's channel: for the one they are
    /// made for they stay (a reconnect is a change of the link's state), and for
    /// another they are replaced, even while a task of the old one still runs.
    fn follow_link(
        &self,
        id: &HostId,
        host: &HostRef,
        status: &tokio::sync::watch::Receiver<tauminus_app::host_links::LinkStatus>,
        incarnation: u64,
    ) {
        // A link whose entry is gone (the host was removed) has nothing to follow:
        // what a watcher of it would do on its way out is done by the one that
        // followed it before, and a restore registers its own link.
        if status.has_changed().is_err() {
            return;
        }
        self.watching.ensure(id, incarnation, || {
            self.sessions.watch_link(id.clone(), status.clone())
        });
        // Helper discovery and the journal reader depend on the link, which may not
        // be usable yet (a cold restore: the shared connection is still being made),
        // so they are driven again each time it comes up.
        bind_feeds(&self.feeds, id, status, incarnation);
        self.relinking.ensure(id, incarnation, || {
            spawn_relink(
                Arc::clone(&self.sessions),
                Arc::clone(&self.sources),
                Arc::clone(&self.feeds),
                host.clone(),
                status.clone(),
            )
        });
    }

    /// Ends every list subscription, as when the view reloads.
    pub(crate) fn clear_streams(&self) {
        for task in self
            .streams
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain(..)
        {
            task.abort();
        }
    }
}

/// A journal source that hands the stream's consumer over in the step that
/// opens the stream: the rows say hooks are read from then on, and what the
/// stream passes has a consumer from its first byte.
///
/// The consumer must exist before the stream can end. A stream that opens, has
/// its bytes ready and then ends is read to its end in the one poll that
/// opened it, so a consumer started by a task that notices the open later is
/// started after the lines were passed, and they are lost with the reader's
/// position already past them. Here the receiver of the stream's channel goes
/// to the use case ([`AgentSessions::follow_journal`]) inside `open`, before
/// `open` returns the stream, so every item the reader sends has a consumer
/// that drains the channel to its end.
///
/// A host that cannot open a stream is not marked stale again and again: no
/// consumer is started for it.
struct Announcing {
    inner: Arc<dyn AgentEventSource>,
    sessions: std::sync::Weak<AgentSessions>,
    host: HostRef,
    /// The receiver for the stream about to open, and the consumer of the one
    /// that did.
    slot: Mutex<Consumer>,
}

#[derive(Default)]
struct Consumer {
    items: Option<tokio::sync::mpsc::Receiver<tauminus_app::ports::JournalItem>>,
    follower: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for Consumer {
    /// A reader that is aborted (its host removed) takes its follower with it
    /// instead of leaving it to drain what was buffered. What the use case applies
    /// does not depend on this: a follower that a newer one replaced is dropped
    /// there by its identity.
    fn drop(&mut self) {
        if let Some(follower) = self.follower.take() {
            follower.abort();
        }
    }
}

impl Announcing {
    fn new(
        inner: Arc<dyn AgentEventSource>,
        sessions: std::sync::Weak<AgentSessions>,
        host: HostRef,
    ) -> Self {
        Self {
            inner,
            sessions,
            host,
            slot: Mutex::default(),
        }
    }

    fn slot(&self) -> std::sync::MutexGuard<'_, Consumer> {
        self.slot.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The receiver the next stream's consumer will drain.
    fn arm(&self, items: tokio::sync::mpsc::Receiver<tauminus_app::ports::JournalItem>) {
        *self.slot() = Consumer {
            items: Some(items),
            follower: None,
        };
    }

    /// The consumer of the stream that opened, if one did. It ends when the
    /// channel's sender is dropped, after it has handled every item sent.
    fn take_follower(&self) -> Option<tokio::task::JoinHandle<()>> {
        self.slot().follower.take()
    }
}

impl AgentEventSource for Announcing {
    fn open<'a>(
        &'a self,
        host: &'a HostRef,
        from: Option<tauminus_domain::agent_journal::Position>,
    ) -> BoxFuture<'a, Result<Box<dyn tauminus_app::ports::JournalStream>, EventSourceError>> {
        Box::pin(async move {
            let stream = self.inner.open(host, from).await?;
            // No await from here to the return: the consumer is installed in
            // the step that hands the stream out.
            let Some(sessions) = self.sessions.upgrade() else {
                return Err(EventSourceError::NotConnected);
            };
            let mut slot = self.slot();
            if let Some(items) = slot.items.take() {
                slot.follower = Some(sessions.follow_journal(self.host.clone(), items));
            }
            Ok(stream)
        })
    }
}

/// Reads the journal of `host` for as long as the use case lives, one stream
/// after another. Each stream that opens has its own channel, whose consumer
/// is the use case's follower, started as the stream opens (see [`Announcing`]):
/// the rows say hooks are read while it is open, and are stale by a gap when it
/// ends. The reader keeps its position, which moves only over lines it has
/// passed to the channel, and the follower handles every item before it ends,
/// so a stream continues after the last line applied. A host that refuses the
/// stream is asked again after a longer wait.
async fn read_journal(
    sessions: std::sync::Weak<AgentSessions>,
    host: HostRef,
    source: Arc<dyn AgentEventSource>,
    watched: Watched,
    retry: std::time::Duration,
    nudge: Arc<tokio::sync::Notify>,
) {
    let mut reader = JournalReader::new(host.clone(), watched, None);
    let announcing = Announcing::new(source, sessions.clone(), host);
    // The wait between streams doubles from `retry` up to 60 times it (5 s up to
    // 5 min), so a helper that ends its stream at once is not opened again every
    // few seconds; a stream that ran for 6 times `retry` (30 s) was a working
    // one, and the wait starts again from `retry`.
    let mut delay = retry;
    let cap = retry * JOURNAL_BACKOFF_CAP;
    loop {
        if sessions.strong_count() == 0 {
            return;
        }
        let began = tokio::time::Instant::now();
        let (to, items) = journal_channel();
        announcing.arm(items);
        let ended = reader.read(&announcing, &to).await;
        // The sender goes first: the follower ends when it has handled what
        // was sent, and only then is the stream's end applied to the rows.
        drop(to);
        if let Some(follower) = announcing.take_follower() {
            let _ = follower.await;
        }
        if began.elapsed() >= retry * JOURNAL_STABLE_FACTOR {
            delay = retry;
        }
        let wait = match ended {
            ReadEnd::Closed => return,
            ReadEnd::Failed(EventSourceError::Refused(_)) => delay * JOURNAL_REFUSED_FACTOR,
            ReadEnd::Ended | ReadEnd::Failed(_) => delay,
        }
        .min(cap);
        // The link coming back ends the wait: the stream opens at once.
        let nudged = tokio::select! {
            () = tokio::time::sleep(wait) => false,
            () = nudge.notified() => true,
        };
        if nudged {
            delay = retry;
        } else if !matches!(ended, ReadEnd::Failed(EventSourceError::NotConnected)) {
            // A link that is down is no reason to wait longer next time: nothing
            // was asked of the host, and the wait must not outlast the outage.
            delay = (delay * 2).min(cap);
        }
    }
}

/// Binds the feeds of `id` to the link incarnation `status` is of. Feeds of an
/// older incarnation (the host was removed and added again while they ran) are
/// ended and forgotten: a task that runs is otherwise left alone, and the old
/// one would be taken for the new link's until its own end took it away. A probe
/// of the old incarnation that is still under way is dropped by its ticket. A
/// caller of an older incarnation than the bound one changes nothing.
fn bind_feeds(
    feeds: &Mutex<std::collections::HashMap<HostId, Feeds>>,
    id: &HostId,
    status: &tokio::sync::watch::Receiver<tauminus_app::host_links::LinkStatus>,
    incarnation: u64,
) {
    let mut feeds = feeds.lock().unwrap_or_else(PoisonError::into_inner);
    let feed = feeds.entry(id.clone()).or_default();
    if feed.incarnation > incarnation {
        return;
    }
    match &feed.link {
        Some(bound) if bound.same_channel(status) => {}
        Some(_) => {
            for task in [feed.process.take(), feed.journal.take()]
                .into_iter()
                .flatten()
            {
                task.abort();
            }
            feed.nudge = Arc::default();
            feed.probes += 1;
            feed.link = Some(status.clone());
        }
        None => feed.link = Some(status.clone()),
    }
    feed.incarnation = incarnation;
}

/// Starts the process check of `host` and, where a helper was verified on
/// it, its journal reader, once each: a task that has ended is started
/// again. A host with no verified helper says so on its rows, and no hook is
/// read. Both tasks end with the host: when its link status channel closes
/// (the host was removed), they are aborted, which drops an open journal
/// stream and so stops the helper.
pub(crate) async fn start_feeds(
    sessions: &Arc<AgentSessions>,
    sources: &Sources,
    feeds: &Mutex<std::collections::HashMap<HostId, Feeds>>,
    host: &HostRef,
    mut status: tokio::sync::watch::Receiver<tauminus_app::host_links::LinkStatus>,
) {
    let HostRef::Saved(id) = host else {
        return;
    };
    let ticket = {
        let mut feeds = feeds.lock().unwrap_or_else(PoisonError::into_inner);
        let feed = feeds.entry(id.clone()).or_default();
        // The feeds are of one link incarnation. A call for another one than they
        // are bound to is the old link's, which a removed and added host replaced:
        // it starts nothing.
        if !feed
            .link
            .get_or_insert_with(|| status.clone())
            .same_channel(&status)
        {
            return;
        }
        feed.probes += 1;
        feed.probes
    };
    let helper = sources.helper.path(host).await;
    let reader = match (&helper, &sources.journal) {
        (Some(_), Some(source)) => Some(Arc::clone(source)),
        _ => None,
    };
    let mut feeds = feeds.lock().unwrap_or_else(PoisonError::into_inner);
    let feed = feeds.entry(id.clone()).or_default();
    // A probe that began later answers for a newer connection: this answer is
    // older than the one that is in hand or on its way, and says nothing.
    if feed.probes != ticket {
        return;
    }
    sessions.set_helper_known(host, reader.is_some());
    let mut started = false;
    if let Some(check) = &sources.process
        && feed
            .process
            .as_ref()
            .is_none_or(tokio::task::JoinHandle::is_finished)
    {
        started = true;
        feed.process =
            Some(sessions.follow_processes(host.clone(), Arc::clone(check), sources.process_every));
    }
    if let Some(source) = reader {
        let running = feed
            .journal
            .as_ref()
            .is_some_and(|task| !task.is_finished());
        if running {
            // A reader that runs is left alone, and told the link is up.
            feed.nudge.notify_one();
        } else {
            started = true;
            feed.journal = Some(tokio::spawn(read_journal(
                Arc::downgrade(sessions),
                host.clone(),
                source,
                sources.watched.clone(),
                sources.journal_retry,
                Arc::clone(&feed.nudge),
            )));
        }
    }
    // The tasks go with the host.
    if started {
        let ends: Vec<_> = [&feed.process, &feed.journal]
            .into_iter()
            .flatten()
            .map(tokio::task::JoinHandle::abort_handle)
            .collect();
        tokio::spawn(async move {
            while status.changed().await.is_ok() {}
            for end in ends {
                end.abort();
            }
        });
    }
}

/// Whether the link to a host can be used: up, with its state read or not.
fn link_usable(status: &tauminus_app::host_links::LinkStatus) -> bool {
    matches!(
        status,
        tauminus_app::host_links::LinkStatus::Connected(_)
            | tauminus_app::host_links::LinkStatus::StateUnavailable(_)
    )
}

/// Drives the feeds of `host` again each time its link becomes usable (the first
/// time it comes up, and after each loss): the locator probes the host on the new
/// connection, which it does at once since its verdict belongs to a connection, and
/// the journal reader starts if a helper is verified. A feed that runs is left
/// alone, so there is one reader per host. The task ends with the link's status
/// channel.
pub(crate) fn spawn_relink(
    sessions: Arc<AgentSessions>,
    sources: Arc<Sources>,
    feeds: Arc<Mutex<std::collections::HashMap<HostId, Feeds>>>,
    host: HostRef,
    mut status: tokio::sync::watch::Receiver<tauminus_app::host_links::LinkStatus>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut was_usable = link_usable(&status.borrow_and_update());
        while status.changed().await.is_ok() {
            let usable = link_usable(&status.borrow_and_update());
            if usable && !was_usable {
                drive_feeds(&sessions, &sources, &feeds, &host, status.clone()).await;
                // What the link is now, after the probe: a loss during it is a
                // rise to come, and a change this task has not looked at is
                // still pending.
                was_usable = link_usable(&status.borrow());
            } else {
                was_usable = usable;
            }
        }
    })
}

/// [`start_feeds`], again for as long as the link changes under it: a probe takes
/// up to 15 s, and a link that dropped and came back during it is a connection the
/// probe did not see, which the watch reports as one change. The one place the
/// feeds are driven from, so a restore and a rise are judged the same way.
pub(crate) async fn drive_feeds(
    sessions: &Arc<AgentSessions>,
    sources: &Sources,
    feeds: &Mutex<std::collections::HashMap<HostId, Feeds>>,
    host: &HostRef,
    mut status: tokio::sync::watch::Receiver<tauminus_app::host_links::LinkStatus>,
) {
    loop {
        status.borrow_and_update();
        start_feeds(sessions, sources, feeds, host, status.clone()).await;
        if !status.has_changed().unwrap_or(false) {
            return;
        }
    }
}

/// The host's own record of each agent CLI, from the host check, as the
/// launcher plans from it.
pub(crate) struct PreflightInventory(pub(crate) Arc<Preflight>);

impl AgentInventory for PreflightInventory {
    fn find<'a>(
        &'a self,
        host: &'a HostRef,
        cli: AgentCli,
    ) -> BoxFuture<'a, Result<Option<FoundAgent>, InventoryError>> {
        Box::pin(async move {
            let inventory = self
                .0
                .inventory_get(host)
                .await
                .map_err(|error| InventoryError(error.to_string()))?;
            found_agent(&inventory, cli)
        })
    }

    /// Checking one agent alone is not a check the host check offers: the
    /// whole host is checked from Host tools, and its result is read here.
    fn refresh<'a>(
        &'a self,
        _host: &'a HostRef,
        _cli: AgentCli,
    ) -> BoxFuture<'a, Result<Option<FoundAgent>, InventoryError>> {
        Box::pin(async {
            Err(InventoryError(
                "an agent is checked again with the host check, from Host tools".into(),
            ))
        })
    }
}

/// What the last host check says of `cli`: where it is, that it is not
/// there, or why that is not known. The facts of a check that failed stand
/// for what they are, the last known ones.
fn found_agent(
    inventory: &HostInventory,
    cli: AgentCli,
) -> Result<Option<FoundAgent>, InventoryError> {
    let group = cli
        .command()
        .ok_or_else(|| InventoryError("a custom command is not part of the host check".into()))?;
    let Some(probe) = inventory.probe(group) else {
        return Err(InventoryError(
            "this host has not been checked yet: run the host check first".into(),
        ));
    };
    let last_known = || {
        probe.data.first().map(|found| FoundAgent {
            executable: found.path.clone(),
            version: found.version.clone(),
        })
    };
    match probe.status {
        CheckStatus::Found => Ok(last_known()),
        CheckStatus::NotFound => Ok(None),
        CheckStatus::Failed => last_known().map(Some).ok_or_else(|| {
            InventoryError(
                probe
                    .reason
                    .clone()
                    .unwrap_or_else(|| "the last host check failed".into()),
            )
        }),
        CheckStatus::Unsupported => {
            Err(InventoryError(probe.reason.clone().unwrap_or_else(|| {
                "this host cannot be checked for agents".into()
            })))
        }
    }
}

/// Whether a saved host's prod guard is on.
pub(crate) trait HostGuards: Send + Sync + 'static {
    /// `Err` when the host cannot be looked up.
    fn guarded<'a>(&'a self, host: &'a HostId) -> BoxFuture<'a, Result<bool, String>>;
}

impl HostGuards for HostBook {
    fn guarded<'a>(&'a self, host: &'a HostId) -> BoxFuture<'a, Result<bool, String>> {
        Box::pin(async move {
            self.reading()
                .await
                .guarded(host)
                .map_err(|error| error.to_string())
        })
    }
}

/// Starts nothing on a guarded host (ADR 0006, ADR 0038): an agent with no
/// pre-tool check does not run where the prod guard is on, and the guard
/// broker that would check its tool calls does not exist yet. A host whose
/// guard state cannot be read counts as guarded. Every start goes through
/// here, a resume included, since both are [`AgentRuntime::start`]; a cancel
/// stops a turn the user already runs and passes.
///
/// Remove this wrapper when the guard check is part of the launch plan
/// (M6-06 for Claude Code, M6-07 for Codex and the others): then the plan
/// decides per agent, and a custom command stays refused on a guarded host.
pub(crate) struct GuardedHostGate {
    inner: Arc<dyn AgentRuntime>,
    guards: Arc<dyn HostGuards>,
}

impl GuardedHostGate {
    pub(crate) fn new(inner: Arc<dyn AgentRuntime>, guards: Arc<dyn HostGuards>) -> Self {
        Self { inner, guards }
    }
}

/// A missing saved host cannot supply a guard decision either.
fn guarded_start() -> AgentRuntimeError {
    AgentRuntimeError::Unavailable("agents wait for the guard on guarded hosts".into())
}

impl AgentRuntime for GuardedHostGate {
    fn start<'a>(
        &'a self,
        start: &'a AgentStart,
    ) -> BoxFuture<'a, Result<AgentStarted, AgentRuntimeError>> {
        Box::pin(async move {
            // This computer has no prod guard.
            if let HostRef::Saved(id) = &start.host
                && self.guards.guarded(id).await.unwrap_or(true)
            {
                return Err(guarded_start());
            }
            self.inner.start(start).await
        })
    }

    fn cancel<'a>(
        &'a self,
        key: &'a SessionKey,
        cli: Option<AgentCli>,
        pane: Option<LaunchPane>,
        launch: Option<&'a LaunchToken>,
    ) -> BoxFuture<'a, Result<(), AgentRuntimeError>> {
        self.inner.cancel(key, cli, pane, launch)
    }

    /// Finding the pane of an agent sends nothing, so the guard has nothing
    /// to decide: the wrapper forwards it, or a start with no recorded pane
    /// could never recover it through Cancel.
    fn locate_pane<'a>(
        &'a self,
        key: &'a SessionKey,
        launch: Option<&'a LaunchToken>,
    ) -> BoxFuture<'a, Result<Option<LaunchPane>, AgentRuntimeError>> {
        self.inner.locate_pane(key, launch)
    }

    /// Settling an earlier start sends nothing new to the host: it only looks
    /// for what an unconfirmed start made, so the guard has nothing to decide.
    fn reconcile_one<'a>(
        &'a self,
        host: &'a HostRef,
    ) -> BoxFuture<'a, Result<Option<Reconciled>, AgentRuntimeError>> {
        self.inner.reconcile_one(host)
    }

    /// What the runtime kept of the host's unconfirmed starts goes with the
    /// host: the wrapper hides the runtime from the link watcher, so it
    /// passes the removal on.
    fn host_removed(&self, host: &HostRef) {
        self.inner.host_removed(host);
    }
}

/// The runtime of a build where the saved hosts or the host checks could not
/// be read: it starts nothing and says why.
pub(crate) struct Offline(pub(crate) String);

impl AgentRuntime for Offline {
    fn start<'a>(
        &'a self,
        _start: &'a AgentStart,
    ) -> BoxFuture<'a, Result<AgentStarted, AgentRuntimeError>> {
        Box::pin(async { Err(AgentRuntimeError::Unavailable(self.0.clone())) })
    }

    fn cancel<'a>(
        &'a self,
        _key: &'a SessionKey,
        _cli: Option<AgentCli>,
        _pane: Option<LaunchPane>,
        _launch: Option<&'a LaunchToken>,
    ) -> BoxFuture<'a, Result<(), AgentRuntimeError>> {
        Box::pin(async { Err(AgentRuntimeError::Unavailable(self.0.clone())) })
    }

    fn locate_pane<'a>(
        &'a self,
        _key: &'a SessionKey,
        _launch: Option<&'a LaunchToken>,
    ) -> BoxFuture<'a, Result<Option<LaunchPane>, AgentRuntimeError>> {
        Box::pin(async { Err(AgentRuntimeError::Unavailable(self.0.clone())) })
    }

    fn reconcile_one<'a>(
        &'a self,
        _host: &'a HostRef,
    ) -> BoxFuture<'a, Result<Option<Reconciled>, AgentRuntimeError>> {
        Box::pin(async { Ok(None) })
    }

    fn host_removed(&self, _host: &HostRef) {}
}

impl From<AgentError> for CommandError {
    fn from(error: AgentError) -> Self {
        let code = match &error {
            AgentError::Cap => ErrorCode::LimitReached,
            AgentError::NotFound | AgentError::Runtime(AgentRuntimeError::NotFound) => {
                ErrorCode::NotFound
            }
            AgentError::Duplicate => ErrorCode::Internal,
            AgentError::NoConversation => ErrorCode::NotAllowed,
            AgentError::Runtime(AgentRuntimeError::Unavailable(_)) => ErrorCode::Unsupported,
            AgentError::Runtime(AgentRuntimeError::Failed(_)) => ErrorCode::LaunchFailed,
            AgentError::Runtime(AgentRuntimeError::MayExist(_) | AgentRuntimeError::Full(_)) => {
                ErrorCode::Unconfirmed
            }
        };
        Self::new(code, error.to_string())
    }
}

/// A session key over IPC: the host, the runtime instance and the id the
/// runtime gave the session. Opaque to the view, which compares keys whole.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AgentKeyView {
    /// The saved host; `null` for this computer.
    pub(crate) host_id: Option<String>,
    pub(crate) instance: String,
    pub(crate) runtime_id: String,
}

impl From<&SessionKey> for AgentKeyView {
    fn from(key: &SessionKey) -> Self {
        Self {
            host_id: match &key.host {
                HostRef::Local => None,
                HostRef::Saved(id) => Some(id.as_str().to_owned()),
            },
            instance: key.instance.as_str().to_owned(),
            runtime_id: key.runtime_id.as_str().to_owned(),
        }
    }
}

impl TryFrom<AgentKeyView> for SessionKey {
    type Error = CommandError;

    fn try_from(view: AgentKeyView) -> Result<Self, CommandError> {
        let invalid = |what: &str| CommandError::new(ErrorCode::InvalidArgument, what.to_owned());
        Ok(Self::new(
            host_ref(view.host_id.as_deref())?,
            if let Some(token) = view.instance.strip_prefix("plain:") {
                if view.runtime_id != "pty" {
                    return Err(invalid("invalid plain PTY identity"));
                }
                RuntimeInstance::plain_agent(
                    &LaunchToken::parse(token).map_err(|e| invalid(&e.to_string()))?,
                )
            } else {
                RuntimeInstance::parse(&view.instance).map_err(|e| invalid(&e.to_string()))?
            },
            RuntimeId::parse(&view.runtime_id).map_err(|e| invalid(&e.to_string()))?,
        ))
    }
}

fn host_ref(id: Option<&str>) -> Result<HostRef, CommandError> {
    id.map_or(Ok(HostRef::Local), |id| {
        HostId::parse(id)
            .map(HostRef::Saved)
            .map_err(|e| CommandError::new(ErrorCode::InvalidArgument, e.to_string()))
    })
}

/// What the agent does now (spec 2.1). The same words everywhere (2.3-R9).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ActivityView {
    Starting,
    Working,
    NeedsInput,
    Idle,
    Unknown,
}

/// What Needs input waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum InputKindView {
    Permission,
    Question,
    SignIn,
}

/// How the last turn ended (spec 2.2); `null` is not known, never success.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum TurnResultView {
    Completed,
    Failed,
    Cancelled,
    Interrupted,
    Unconfirmed,
}

/// The source of the latest report that changed or confirmed the status.
/// `weak` means a bell or a notification only suggests the Needs input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum EvidenceSourceView {
    Hook,
    Osc7501,
    Screen,
    Weak,
    Process,
}

/// One agent session of the Agents list.
#[derive(Debug, Clone, PartialEq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AgentRowView {
    pub(crate) key: AgentKeyView,
    /// The agent CLI's id; `null` for a session found without a launch.
    pub(crate) cli: Option<String>,
    pub(crate) project_id: Option<String>,
    pub(crate) activity: ActivityView,
    pub(crate) input_kind: Option<InputKindView>,
    pub(crate) result: Option<TurnResultView>,
    pub(crate) source: Option<EvidenceSourceView>,
    /// Evidence may have been missed: a lost link, a detach or a journal
    /// gap. The status may be cached.
    pub(crate) stale: bool,
    /// When the status last changed, on the host's clock.
    pub(crate) changed_ms: f64,
    pub(crate) attached: bool,
    /// A Completed or Failed result this device has not shown.
    pub(crate) unseen: bool,
    /// The agent CLI's conversation id, to resume it; never the identity.
    pub(crate) conversation: Option<String>,
    /// What reports status on the session's host.
    pub(crate) tracked: String,
}

impl From<&AgentRow> for AgentRowView {
    fn from(row: &AgentRow) -> Self {
        let state = row.state;
        #[expect(
            clippy::cast_precision_loss,
            reason = "Unix milliseconds fit JavaScript Date's numeric representation"
        )]
        let changed_ms = state.changed_at().0 as f64;
        Self {
            key: (&row.key).into(),
            cli: row.cli.map(|cli| cli.id().to_owned()),
            project_id: row.project.as_ref().map(|id| id.as_str().to_owned()),
            activity: match state.activity() {
                Activity::Starting => ActivityView::Starting,
                Activity::Working => ActivityView::Working,
                Activity::NeedsInput => ActivityView::NeedsInput,
                Activity::Idle => ActivityView::Idle,
                Activity::Unknown => ActivityView::Unknown,
            },
            input_kind: state.input_kind().map(|kind| match kind {
                InputKind::Permission => InputKindView::Permission,
                InputKind::Question => InputKindView::Question,
                InputKind::SignIn => InputKindView::SignIn,
            }),
            result: state.result().map(|result| match result {
                TurnResult::Completed => TurnResultView::Completed,
                TurnResult::Failed => TurnResultView::Failed,
                TurnResult::Cancelled => TurnResultView::Cancelled,
                TurnResult::Interrupted => TurnResultView::Interrupted,
                TurnResult::Unconfirmed => TurnResultView::Unconfirmed,
            }),
            source: state.source().map(|source| match source {
                Source::Hook => EvidenceSourceView::Hook,
                Source::Osc7501 => EvidenceSourceView::Osc7501,
                Source::Screen => EvidenceSourceView::Screen,
                Source::Weak => EvidenceSourceView::Weak,
                Source::Process => EvidenceSourceView::Process,
            }),
            stale: state.is_stale(),
            changed_ms,
            attached: row.attached.is_some(),
            unseen: row.unseen,
            conversation: row.conversation.as_ref().map(|c| c.as_str().to_owned()),
            tracked: row.tracking.describe(),
        }
    }
}

/// What the list stream sends: every row first, and again after the view
/// fell behind; then one change per update.
#[derive(Debug, Clone, PartialEq, Serialize, Type)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub(crate) enum AgentListEventView {
    Rows { rows: Vec<AgentRowView> },
    Row { row: AgentRowView },
    Removed { key: AgentKeyView },
}

impl From<ListEvent> for AgentListEventView {
    fn from(event: ListEvent) -> Self {
        match event {
            ListEvent::Rows(rows) => Self::Rows {
                rows: rows.iter().map(Into::into).collect(),
            },
            ListEvent::Change(AgentChange::Row(row)) => Self::Row {
                row: row.as_ref().into(),
            },
            ListEvent::Change(AgentChange::Removed(key)) => Self::Removed { key: (&key).into() },
        }
    }
}

/// What to start.
#[derive(Debug, Clone, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AgentStartView {
    /// The saved host; `null` for this computer.
    pub(crate) host_id: Option<String>,
    /// `claude-code`, `codex`, `opencode`, `gemini-cli` or `custom`.
    pub(crate) cli: String,
    pub(crate) args: Vec<String>,
    pub(crate) project_id: Option<String>,
    pub(crate) folder: Option<String>,
    /// The executable of a custom command.
    pub(crate) executable: Option<String>,
}

impl TryFrom<AgentStartView> for StartRequest {
    type Error = CommandError;

    fn try_from(view: AgentStartView) -> Result<Self, CommandError> {
        let invalid = |what: String| CommandError::new(ErrorCode::InvalidArgument, what);
        Ok(Self {
            host: host_ref(view.host_id.as_deref())?,
            cli: AgentCli::from_id(&view.cli)
                .ok_or_else(|| invalid(format!("no agent CLI is called {:?}", view.cli)))?,
            args: view.args,
            project: view
                .project_id
                .map(|id| ProjectId::parse(&id).map_err(|e| invalid(e.to_string())))
                .transpose()?,
            folder: view.folder,
            executable: view.executable,
        })
    }
}

/// Starts an agent in a new runtime session and answers with its key. The
/// session opens without agent forwarding and gets no password fill or
/// vault secret (27-R8).
#[tauri::command]
#[specta::specta]
pub(crate) async fn agent_start(
    agents: State<'_, AgentsState>,
    hosts: State<'_, crate::hosts::Hosts>,
    links: State<'_, Arc<crate::host_links::SavedLinks>>,
    request: AgentStartView,
) -> Result<AgentKeyView, CommandError> {
    let request: StartRequest = request.try_into()?;
    let host = request.host.clone();
    let link = launch_link(&hosts, &links, &host).await?;

    let sessions = Arc::clone(&agents.sessions);
    // The start runs on its own task: a call that is dropped between the
    // host making the session and the record being made would otherwise
    // leave a session running that the list does not show.
    let started =
        tauri::async_runtime::spawn(async move { sessions.start_on_link(request, link).await })
            .await
            .map_err(|error| CommandError::new(ErrorCode::Internal, error.to_string()))?;
    followed(&agents, &hosts, &links, &host, &started).await;
    Ok((&started?).into())
}

/// Capture the link under the host book lock. Watching the host and starting
/// its feeds still follows only a start that made a session or may have done so.
async fn launch_link(
    hosts: &crate::hosts::Hosts,
    links: &crate::host_links::SavedLinks,
    host: &HostRef,
) -> Result<Option<tauminus_app::ports::AgentLink>, CommandError> {
    let HostRef::Saved(id) = host else {
        return Ok(None);
    };
    let link = crate::host_links::with_ssh_host(hosts, id.as_str(), |id| {
        links
            .agent_link(&id)
            .ok_or_else(|| AgentError::Runtime(guarded_start()).into())
    })
    .await
    .map_err(|_| AgentError::Runtime(guarded_start()))?;
    Ok(Some(link))
}

/// A start that made a session, or may have, puts the host's records on its
/// link: a drop of the link is seen for them.
async fn followed(
    agents: &AgentsState,
    hosts: &crate::hosts::Hosts,
    links: &crate::host_links::SavedLinks,
    host: &HostRef,
    started: &Result<SessionKey, AgentError>,
) {
    // A full host may have had sessions of earlier starts listed as rows.
    let may_exist = matches!(
        started,
        Err(AgentError::Runtime(
            AgentRuntimeError::MayExist(_) | AgentRuntimeError::Full(_)
        ))
    );
    if started.is_ok() || may_exist {
        agents.watch_host(hosts, links, host).await;
    }
}

/// Streams the Agents list of every host: every row, then each change.
/// A lost link marks rows stale and never removes one.
#[tauri::command]
#[specta::specta]
#[expect(clippy::needless_pass_by_value, reason = "Tauri injects command state")]
pub(crate) fn agent_list(
    agents: State<'_, AgentsState>,
    on_event: Channel<AgentListEventView>,
) -> Result<(), CommandError> {
    let mut streams = agents
        .streams
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    streams.retain(|task| !task.inner().is_finished());
    if streams.len() >= MAX_LIST_STREAMS {
        return Err(CommandError::new(
            ErrorCode::LimitReached,
            "Too many Agents list subscriptions",
        ));
    }
    let mut list = agents.sessions.subscribe();
    streams.push(tauri::async_runtime::spawn(async move {
        while let Some(event) = list.next().await {
            if on_event.send(event.into()).is_err() {
                break;
            }
        }
    }));
    Ok(())
}

/// Sends the agent CLI's cancel key to the session: the user asked to stop
/// the turn.
#[tauri::command]
#[specta::specta]
pub(crate) async fn agent_cancel(
    agents: State<'_, AgentsState>,
    key: AgentKeyView,
) -> Result<(), CommandError> {
    Ok(agents.sessions.cancel(&key.try_into()?).await?)
}

/// Starts the session's conversation again in a new session; the old row
/// stays.
#[tauri::command]
#[specta::specta]
pub(crate) async fn agent_resume(
    agents: State<'_, AgentsState>,
    hosts: State<'_, crate::hosts::Hosts>,
    links: State<'_, Arc<crate::host_links::SavedLinks>>,
    key: AgentKeyView,
) -> Result<AgentKeyView, CommandError> {
    let old: SessionKey = key.try_into()?;
    let host = old.host.clone();
    let link = launch_link(&hosts, &links, &host).await?;

    let sessions = Arc::clone(&agents.sessions);
    // As a start: it runs to its record even if this call is dropped.
    let started =
        tauri::async_runtime::spawn(async move { sessions.resume_on_link(&old, link).await })
            .await
            .map_err(|error| CommandError::new(ErrorCode::Internal, error.to_string()))?;
    followed(&agents, &hosts, &links, &host, &started).await;
    Ok((&started?).into())
}

#[derive(Debug, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AgentInputConfirmationView {
    key: AgentKeyView,
    stamp: String,
}

/// What the view decided an automatic write on, for one pane's session:
/// its input epoch then, and the output it had parsed when the write
/// belongs to the line shown.
#[derive(Debug, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AgentInputGuardView {
    session: SessionHandle,
    epoch: u32,
    /// Bytes of output parsed; a count below 2^53.
    seen: Option<f64>,
}

impl TryFrom<AgentInputGuardView> for tauminus_app::agents::InputGuard {
    type Error = CommandError;

    fn try_from(view: AgentInputGuardView) -> Result<Self, Self::Error> {
        let seen = view
            .seen
            .map(|seen| {
                if seen.is_finite() && seen >= 0.0 && seen.fract() == 0.0 {
                    #[expect(
                        clippy::cast_possible_truncation,
                        clippy::cast_sign_loss,
                        reason = "checked whole, non-negative and finite; bytes stay far below 2^53"
                    )]
                    Ok(seen as u64)
                } else {
                    Err(CommandError::new(
                        ErrorCode::InvalidArgument,
                        "output seen is a count of bytes",
                    ))
                }
            })
            .transpose()?;
        Ok(Self {
            session: view.session.into(),
            epoch: u64::from(view.epoch),
            seen,
        })
    }
}

#[derive(Debug, Serialize, Type)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub(crate) enum AgentInputGateView {
    Allowed,
    Skipped {
        reason: String,
        confirmation: Option<AgentInputConfirmationView>,
        /// Only the queue or the transport stood in the way: the same write
        /// may succeed once the caller has checked its target again.
        busy: bool,
    },
}

/// Checks one automatic input operation immediately before it types.
#[tauri::command]
#[specta::specta]
#[expect(clippy::needless_pass_by_value, reason = "Tauri injects command state")]
pub(crate) fn agent_gate_input(
    agents: State<'_, AgentsState>,
    session: SessionHandle,
    confirmed: Option<AgentInputConfirmationView>,
) -> Result<AgentInputGateView, CommandError> {
    let confirmed = input_confirmation(confirmed)?;
    Ok(input_verdict(
        agents
            .sessions
            .gate_input(session.into(), confirmed.as_ref()),
    ))
}

/// Admits one automatic write to the live session. It goes out only if its
/// transport takes it at once and its `guards` still hold there; a busy
/// refusal says so, and the caller checks its target again before it
/// retries.
#[tauri::command]
#[specta::specta]
pub(crate) async fn agent_write_input(
    agents: State<'_, AgentsState>,
    session: SessionHandle,
    data: String,
    confirmed: Option<AgentInputConfirmationView>,
    guards: Vec<AgentInputGuardView>,
) -> Result<AgentInputGateView, CommandError> {
    let confirmed = input_confirmation(confirmed)?;
    let guards = guards
        .into_iter()
        .map(TryInto::try_into)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(input_verdict(
        agents
            .sessions
            .write_input(session.into(), data, confirmed.as_ref(), guards)
            .await?,
    ))
}

/// The pane of `session` left or joined a broadcast, or its sign-in state
/// changed: an automatic write the view decided before `epoch` is refused
/// where its transport takes it.
#[tauri::command]
#[specta::specta]
#[expect(clippy::needless_pass_by_value, reason = "Tauri injects command state")]
pub(crate) fn agent_input_changed(
    agents: State<'_, AgentsState>,
    session: SessionHandle,
    epoch: u32,
) {
    agents
        .sessions
        .input_changed(session.into(), u64::from(epoch));
}

fn input_confirmation(
    confirmed: Option<AgentInputConfirmationView>,
) -> Result<Option<tauminus_app::agents::InputConfirmation>, CommandError> {
    confirmed
        .map(|view| {
            Ok::<_, CommandError>(tauminus_app::agents::InputConfirmation {
                key: view.key.try_into()?,
                stamp: view.stamp,
            })
        })
        .transpose()
}

fn input_verdict(
    result: Result<(), Box<tauminus_app::agents::InputRefused>>,
) -> AgentInputGateView {
    match result {
        Ok(()) => AgentInputGateView::Allowed,
        Err(refused) => AgentInputGateView::Skipped {
            busy: refused.skip.refusal == tauminus_domain::agent_gate::Refusal::Busy,
            reason: refused.skip.refusal.reason().into(),
            confirmation: refused
                .confirmation
                .map(|offer| AgentInputConfirmationView {
                    key: (&offer.key).into(),
                    stamp: offer.stamp,
                }),
        },
    }
}

/// This device showed the session's result to the user.
#[tauri::command]
#[specta::specta]
#[expect(clippy::needless_pass_by_value, reason = "Tauri injects command state")]
pub(crate) fn agent_seen(
    agents: State<'_, AgentsState>,
    key: AgentKeyView,
) -> Result<(), CommandError> {
    Ok(agents.sessions.seen(&key.try_into()?)?)
}

/// This computer's time, for when a record starts. It never decides a
/// status. Evidence carries the host's own time, and a record's time never
/// goes back, so on a host whose clock is behind this one the row shows the
/// start time until the host's clock passes it.
pub(crate) fn now() -> HostTime {
    HostTime(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
    )
}

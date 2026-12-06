// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The agent runtime: starts an agent CLI in a new tmux session and stops
//! its turn by the session's verified key (spec 9.1, ADR 0037, ADR 0044).
//!
//! [`TmuxAgentRuntime`] implements [`AgentRuntime`] over two ports. The
//! [`Launcher`] plans the launch from the host's inventory: the executable,
//! the approval flags Tauminus sets, and the refusal of user arguments that
//! turn approvals off (27-R7). [`AgentTmux`] makes the session on the host.
//!
//! # What reaches the host
//!
//! Only the plan's argv, as words. No shell line is built from the user's
//! text here, and the host side checks the shape again (an absolute plain
//! executable path, no control character, no word that ends in `;` or holds
//! `\;`, which tmux reads as a command end or rewrites) before it puts the
//! words on a command line. Every other word reaches the agent as it is. The
//! environment is the two tokens the plan
//! names, `TAUMINUS_AGENT` and `TAUMINUS_SESSION`, and the id of the agent CLI
//! (`TAUMINUS_AGENT_CLI`, one id of the closed list, which a later run of the
//! app reads back after a restart), and nothing else: no vault
//! secret, and no agent forwarding, since the session is made by an exec
//! channel and never by a shell channel that could ask for it (27-R8).
//!
//! # Identity
//!
//! The key of a started session comes from the host's tmux server: its pid
//! and start time, and the id it gave the session. The session's name is
//! `tauminus-agent-` and eight digits of its token, only a label.
//!
//! # Cost
//!
//! One start is one inventory read, one planning pass in O(n) over the
//! arguments and one create on the host. A cancel is one probe and one send.

use std::fmt::Write as _;
use std::sync::{Arc, Mutex, PoisonError};

use tauminus_app::ports::{
    AgentInventory, AgentRuntime, AgentRuntimeError, AgentStart, AgentStarted, AgentTmux,
    AgentTmuxStart, BoxFuture, CancelKey, HelperLocator, Reconciled,
};
use tauminus_domain::agent_launch::{AgentCli, LaunchToken, is_plain_path};
use tauminus_domain::{
    AgentRef, HostRef, LaunchPane, OsFamily, ProjectId, SessionKey, SessionName,
};

use crate::journal::Watched;
use crate::launch::{HookCommand, LaunchError, LaunchRequest, Launcher, is_conversation_uuid};

/// 16 random bytes, or `None` when the system has none.
type Entropy = Arc<dyn Fn() -> Option<[u8; 16]> + Send + Sync>;

/// Starts agents in tmux sessions. See the module.
pub struct TmuxAgentRuntime {
    launcher: Launcher,
    tmux: Arc<dyn AgentTmux>,
    entropy: Entropy,
    attempts: Mutex<Registry>,
    /// Where the guard helper is, and the launch keys the journal reader
    /// watches. `None`: no journal is read, so no hook is planned.
    journal: Option<Journal>,
}

/// What the status hook of a launch needs from the host and from the reader.
struct Journal {
    helper: Arc<dyn HelperLocator>,
    watched: Watched,
}

/// Starts of one host that are not settled at once. A start that would be
/// one more is refused with [`AgentRuntimeError::Full`]; the use case first
/// asks the runtime to reconcile them ([`AgentRuntime::reconcile_one`]), which
/// lists a session found as a row and drops one that is absent, and never
/// ends one. Another host's starts are not counted, so one host cannot keep
/// the others from starting.
const MAX_PENDING: usize = 16;

/// What identifies a start for a retry: the same agent, with the same
/// arguments, in the same folder, on the same host, resuming the same
/// conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AttemptKey {
    host: HostRef,
    link: Option<tauminus_app::ports::AgentLink>,
    cli: AgentCli,
    args: Vec<String>,
    folder: Option<String>,
    executable: Option<String>,
    resume: Option<AgentRef>,
}

impl AttemptKey {
    fn of(start: &AgentStart) -> Self {
        Self {
            host: start.host.clone(),
            link: start.link.clone(),
            cli: start.cli,
            args: start.args.clone(),
            folder: start.folder.clone(),
            executable: start.executable.clone(),
            resume: start.resume.clone(),
        }
    }
}

/// The tokens one start gives its session: its launch key, the tmux session's
/// own token and, for Claude Code, the conversation's id.
#[derive(Debug, Clone)]
struct Tokens {
    agent: LaunchToken,
    session: LaunchToken,
    conversation: Option<AgentRef>,
}

/// Where one start is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// The request is being sent: the task that made the entry owns it.
    InFlight,
    /// The reply is lost and the host has not answered about it: the host may
    /// run an agent nothing lists. A retry may claim it.
    Unsettled,
    /// A retry is looking for its session.
    Claimed,
}

/// One start the runtime has not seen the end of.
#[derive(Debug, Clone)]
struct Attempt {
    id: u64,
    key: AttemptKey,
    /// The project of the start, which a retry's key does not include: kept
    /// for the row a reconcile lists.
    project: Option<ProjectId>,
    tokens: Tokens,
    phase: Phase,
}

/// The starts that may have made a session the list does not show.
///
/// The invariant: from before its request is sent until its own token has been
/// looked up on the host and found (the retry or a reconcile adopts it, and
/// the use case gives it its row; nothing here ever ends it) or listed and
/// absent, every start that may have made a
/// session has one entry here, with that session's own tokens. An entry is
/// removed for its own session only: by the retry that found or missed it, or
/// by the removal of its host. A start that is dropped while its request is
/// out leaves its entry Unsettled, and a retry that is dropped while it
/// looks puts its entry back, so nothing is forgotten by being cancelled. A
/// retry claims one Unsettled entry at a time and settles it by its own
/// token before it takes the next or starts fresh, so two retries never take
/// the same one.
#[derive(Debug, Default)]
struct Registry {
    next: u64,
    entries: Vec<Attempt>,
}

impl Registry {
    fn count(&self, host: &HostRef) -> usize {
        self.entries
            .iter()
            .filter(|entry| &entry.key.host == host)
            .count()
    }

    fn set(&mut self, id: u64, phase: Phase) {
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.id == id) {
            entry.phase = phase;
        }
    }

    fn remove(&mut self, id: u64) {
        self.entries.retain(|entry| entry.id != id);
    }
}

/// Holds one entry through a task. Dropped before it was settled, the entry
/// is left Unsettled for a retry: whatever ended the task, the session the
/// entry stands for may exist.
struct Held<'a> {
    attempts: &'a Mutex<Registry>,
    id: u64,
    settled: bool,
}

impl Held<'_> {
    fn registry(&self) -> std::sync::MutexGuard<'_, Registry> {
        self.attempts.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The session is known (found, absent or never asked for): the entry goes.
    fn settle(mut self) {
        self.registry().remove(self.id);
        self.settled = true;
    }

    /// The session is in doubt: the entry waits for a retry.
    fn leave(mut self) {
        self.registry().set(self.id, Phase::Unsettled);
        self.settled = true;
    }
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        if !self.settled {
            self.registry().set(self.id, Phase::Unsettled);
        }
    }
}

impl std::fmt::Debug for TmuxAgentRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TmuxAgentRuntime").finish_non_exhaustive()
    }
}

impl TmuxAgentRuntime {
    /// Tokens come from the operating system's random source.
    #[must_use]
    pub fn new(inventory: Arc<dyn AgentInventory>, tmux: Arc<dyn AgentTmux>) -> Self {
        Self::with_entropy(inventory, tmux, || {
            let mut bytes = [0u8; 16];
            rand::TryRng::try_fill_bytes(&mut rand::rngs::SysRng, &mut bytes)
                .ok()
                .map(|()| bytes)
        })
    }

    /// As [`Self::new`], with the source of the tokens given.
    #[must_use]
    pub fn with_entropy(
        inventory: Arc<dyn AgentInventory>,
        tmux: Arc<dyn AgentTmux>,
        entropy: impl Fn() -> Option<[u8; 16]> + Send + Sync + 'static,
    ) -> Self {
        Self {
            launcher: Launcher::new(inventory),
            tmux,
            entropy: Arc::new(entropy),
            attempts: Mutex::default(),
            journal: None,
        }
    }

    /// Plans the status hook of a launch where `helper` knows the guard helper
    /// on the host, and adds the launch key to `watched`, which the journal
    /// reader of the host reads by, before the agent can write a line. A host
    /// where the helper is not known gets no hook: its status comes from the
    /// other sources, and its rows say the journal is not read.
    #[must_use]
    pub fn with_journal(mut self, helper: Arc<dyn HelperLocator>, watched: Watched) -> Self {
        self.journal = Some(Journal { helper, watched });
        self
    }

    /// The status hook of a launch, when the host's helper is known: the
    /// helper's `status` mode, by its absolute path.
    async fn status_hook(
        &self,
        host: &HostRef,
        agent: &LaunchToken,
    ) -> Result<Option<HookCommand>, AgentRuntimeError> {
        let Some(journal) = &self.journal else {
            return Ok(None);
        };
        let Some(path) = journal.helper.path(host).await else {
            return Ok(None);
        };
        // The helper runs by an absolute plain path or not at all: a name or
        // `~/x` would be found through a PATH that may hold the project's own
        // folder, and the agent would run what a repository put there.
        if !is_plain_path(&path) {
            return Err(AgentRuntimeError::Failed(
                "the guard helper's path is not an absolute path of letters, digits and / . _ + @ : , -: no hook is planned"
                    .into(),
            ));
        }
        let hook = HookCommand::new(&path, &["status"]).map_err(launch_error)?;
        journal.watched.watch(agent.clone());
        Ok(Some(hook))
    }

    fn registry(&self) -> std::sync::MutexGuard<'_, Registry> {
        self.attempts.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes one Unsettled entry of `key` for this retry, marking it Claimed
    /// in the same step, so no other retry can take it. The oldest first.
    fn claim(&self, key: &AttemptKey) -> Option<(Attempt, Held<'_>)> {
        let mut registry = self.registry();
        let entry = registry
            .entries
            .iter_mut()
            .find(|entry| &entry.key == key && entry.phase == Phase::Unsettled)?;
        entry.phase = Phase::Claimed;
        let claimed = entry.clone();
        let id = claimed.id;
        drop(registry);
        Some((
            claimed,
            Held {
                attempts: &self.attempts,
                id,
                settled: false,
            },
        ))
    }

    /// Settles the earlier starts of the same kind that are unconfirmed, one
    /// by its own token: `Ok(Some)` adopts the session one of them made,
    /// `Ok(None)` means every one was listed and absent and the retry may
    /// start fresh, and an error leaves the one that could not be settled
    /// where it was.
    async fn settle_pending(
        &self,
        key: &AttemptKey,
    ) -> Result<Option<AgentStarted>, AgentRuntimeError> {
        while let Some((attempt, held)) = self.claim(key) {
            match self
                .tmux
                .find(
                    &key.host,
                    attempt.key.link.as_ref(),
                    &attempt.tokens.session,
                    &attempt.tokens.agent,
                )
                .await
            {
                Ok(Some(created)) if created.key.host == key.host => {
                    held.settle();
                    return Ok(Some(AgentStarted {
                        key: created.key,
                        agent: attempt.tokens.agent,
                        conversation: attempt.tokens.conversation,
                        pane: created.pane,
                    }));
                }
                Ok(Some(_)) => {
                    held.leave();
                    return Err(AgentRuntimeError::Failed(
                        "the runtime found the session on another host".into(),
                    ));
                }
                Ok(None) => held.settle(),
                Err(_) => {
                    held.leave();
                    return Err(AgentRuntimeError::MayExist(
                        "an earlier start of this agent may have made a session and the host cannot be asked about it: nothing was started now, start again once it is connected"
                            .into(),
                    ));
                }
            }
        }
        Ok(None)
    }

    /// Settles the oldest unconfirmed start of `host`, whatever it was a
    /// start of, by its own token. `Ok(Some)` is a session an unconfirmed
    /// start made and nothing lists: the use case gives it its row, as a
    /// retry's adoption does, and it is never ended here, since the user may
    /// have found it through the host's sessions and attached it. A start
    /// whose host listed no session with its token is dropped and the next
    /// is tried. `Ok(None)` is nothing left to settle, and an error is a host
    /// that cannot be asked: the entry stays where it was.
    async fn settle_oldest(&self, host: &HostRef) -> Result<Option<Reconciled>, AgentRuntimeError> {
        loop {
            let (attempt, held) = {
                let mut registry = self.registry();
                let Some(entry) = registry.entries.iter_mut().find(|entry| {
                    &entry.key.host == host
                        && entry.phase == Phase::Unsettled
                        && !entry.key.link.as_ref().is_some_and(|link| link.retired())
                }) else {
                    return Ok(None);
                };
                entry.phase = Phase::Claimed;
                let claimed = entry.clone();
                let id = claimed.id;
                (
                    claimed,
                    Held {
                        attempts: &self.attempts,
                        id,
                        settled: false,
                    },
                )
            };
            match self
                .tmux
                .find(
                    host,
                    attempt.key.link.as_ref(),
                    &attempt.tokens.session,
                    &attempt.tokens.agent,
                )
                .await
            {
                Ok(Some(created)) if &created.key.host == host => {
                    held.settle();
                    return Ok(Some(Reconciled {
                        cli: attempt.key.cli,
                        folder: attempt.key.folder,
                        project: attempt.project,
                        started: AgentStarted {
                            key: created.key,
                            agent: attempt.tokens.agent,
                            conversation: attempt.tokens.conversation.or(attempt.key.resume),
                            pane: created.pane,
                        },
                    }));
                }
                Ok(None) => held.settle(),
                Ok(Some(_)) => {
                    held.leave();
                    return Err(AgentRuntimeError::Failed(
                        "the runtime found the session on another host".into(),
                    ));
                }
                Err(error) => {
                    held.leave();
                    return Err(error);
                }
            }
        }
    }

    /// A version 4 UUID from 16 random bytes: what Claude Code takes as a
    /// conversation id.
    fn new_conversation(&self) -> Result<AgentRef, AgentRuntimeError> {
        let mut bytes = (self.entropy)()
            .ok_or_else(|| AgentRuntimeError::Failed("no source of random numbers".into()))?;
        bytes[6] = (bytes[6] & 0x0f) | 0x40;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        let mut hex = String::with_capacity(32);
        for byte in bytes {
            let _ = write!(hex, "{byte:02x}");
        }
        let id = format!(
            "{}-{}-{}-{}-{}",
            &hex[..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..]
        );
        AgentRef::parse(&id)
            .ok()
            .filter(|id| is_conversation_uuid(id.as_str()))
            .ok_or_else(|| AgentRuntimeError::Failed("the conversation id is malformed".into()))
    }

    fn token(&self) -> Result<LaunchToken, AgentRuntimeError> {
        (self.entropy)()
            .map(LaunchToken::from_bytes)
            .ok_or_else(|| AgentRuntimeError::Failed("no source of random numbers".into()))
    }

    async fn start_session(&self, start: &AgentStart) -> Result<AgentStarted, AgentRuntimeError> {
        // A replacement can register before an old watcher exits. The channel
        // proves which attempts belong to a retired link in either ordering.
        ensure_live_link(start)?;
        if start.link.is_some() {
            self.registry().entries.retain(|attempt| {
                attempt.key.host != start.host
                    || !attempt.key.link.as_ref().is_some_and(|link| link.retired())
            });
        }
        let key = AttemptKey::of(start);
        if let Some(adopted) = self.settle_pending(&key).await? {
            return Ok(adopted);
        }
        let agent = self.token()?;
        let session = self.token()?;
        if agent == session {
            return Err(AgentRuntimeError::Failed(
                "the random source repeated a token".into(),
            ));
        }
        let conversation = if start.cli == AgentCli::ClaudeCode && start.resume.is_none() {
            Some(self.new_conversation()?)
        } else {
            None
        };
        let tokens = Tokens {
            agent,
            session,
            conversation,
        };
        // The entry exists before the request can be sent.
        let held = {
            let mut registry = self.registry();
            if registry.count(&key.host) >= MAX_PENDING {
                // A reconcile that claims an entry leaves the next one nothing
                // to take while it looks: the cap is then not a host that
                // cannot be asked, and the start can be tried again once the
                // other one has settled.
                let settling = registry
                    .entries
                    .iter()
                    .any(|entry| entry.key.host == key.host && entry.phase == Phase::Claimed);
                return Err(AgentRuntimeError::Full(if settling {
                    format!(
                        "host {} has {MAX_PENDING} agent starts whose result is not known, and another start is settling them: try again in a moment",
                        host_label(&key.host)
                    )
                } else {
                    format!(
                        "host {} has {MAX_PENDING} agent starts whose result is not known, and none could be settled now: start the same agent again with the same settings to find them, or reconnect the host",
                        host_label(&key.host)
                    )
                }));
            }
            registry.next += 1;
            let id = registry.next;
            registry.entries.push(Attempt {
                id,
                key,
                project: start.project.clone(),
                tokens: tokens.clone(),
                phase: Phase::InFlight,
            });
            Held {
                attempts: &self.attempts,
                id,
                settled: false,
            }
        };
        let watched = tokens.agent.clone();
        let result = self.start_fresh(start, tokens).await;
        // A start that failed for good made no session: its key is watched no
        // more. One in doubt keeps it, since its session may write.
        if !matches!(&result, Ok(_) | Err(AgentRuntimeError::MayExist(_)))
            && let Some(journal) = &self.journal
        {
            journal.watched.forget(&watched);
        }
        // Only a start whose reply is lost is in doubt: every other answer
        // says nothing was made, or what was made was ended or listed absent.
        match &result {
            Err(AgentRuntimeError::MayExist(_)) => held.leave(),
            _ => held.settle(),
        }
        result
    }

    /// A start with the tokens its entry holds.
    async fn start_fresh(
        &self,
        start: &AgentStart,
        tokens: Tokens,
    ) -> Result<AgentStarted, AgentRuntimeError> {
        let Tokens {
            agent,
            session,
            conversation,
        } = tokens;
        let mut args = resume_words(start.cli, start.resume.as_ref())?;
        args.extend(start.args.iter().cloned());
        let request = LaunchRequest {
            cli: start.cli,
            args,
            agent: agent.clone(),
            session: Some(session.clone()),
            // A hook is planned where the host's helper is known, and only
            // there: status comes from the other sources elsewhere.
            hook: self.status_hook(&start.host, &agent).await?,
            // tmux runs on POSIX hosts only.
            family: OsFamily::Posix,
            executable: start.executable.clone(),
            conversation: conversation.as_ref().map(|id| id.as_str().to_owned()),
        };
        let plan = self
            .launcher
            .plan(&start.host, &host_name(&start.host), &request)
            .await
            .map_err(launch_error)?;
        let expected = [
            ("TAUMINUS_AGENT", agent.to_string()),
            ("TAUMINUS_SESSION", session.to_string()),
        ];
        if plan.env != expected {
            return Err(AgentRuntimeError::Failed(
                "the launch plan carries an environment the runtime did not ask for".into(),
            ));
        }
        let name = SessionName::parse(&format!("tauminus-agent-{}", &session.as_str()[..8]))
            .map_err(|error| AgentRuntimeError::Failed(error.to_string()))?;
        ensure_live_link(start)?;
        let created = self
            .tmux
            .start(
                &start.host,
                start.link.as_ref(),
                &AgentTmuxStart {
                    name,
                    folder: start.folder.clone(),
                    session: session.clone(),
                    agent: agent.clone(),
                    cli: start.cli,
                    argv: plan.argv,
                },
            )
            .await?;
        if created.key.host != start.host {
            // A session that exists on a host nothing here asked, and that
            // nothing here can find again. It is not ended: nothing proves it
            // unused. The start is in doubt, so its entry stays for a retry or
            // a reconcile, which says the same of it.
            return Err(AgentRuntimeError::MayExist(
                "the runtime made the session on another host: it is not listed".into(),
            ));
        }
        Ok(AgentStarted {
            key: created.key,
            agent,
            conversation: conversation.or_else(|| start.resume.clone()),
            pane: created.pane,
        })
    }
}

impl AgentRuntime for TmuxAgentRuntime {
    fn start<'a>(
        &'a self,
        start: &'a AgentStart,
    ) -> BoxFuture<'a, Result<AgentStarted, AgentRuntimeError>> {
        Box::pin(self.start_session(start))
    }

    fn cancel<'a>(
        &'a self,
        key: &'a SessionKey,
        cli: Option<AgentCli>,
        pane: Option<LaunchPane>,
        launch: Option<&'a LaunchToken>,
    ) -> BoxFuture<'a, Result<(), AgentRuntimeError>> {
        Box::pin(async move {
            let key_name = cancel_key(cli)?;
            let launch = launch.ok_or_else(|| {
                AgentRuntimeError::Unavailable(
                    "the launch of this agent is not known, so its pane cannot be proven and no key is sent"
                        .into(),
                )
            })?;
            self.tmux.send_key(key, pane, key_name, launch).await
        })
    }

    fn locate_pane<'a>(
        &'a self,
        key: &'a SessionKey,
        launch: Option<&'a LaunchToken>,
    ) -> BoxFuture<'a, Result<Option<LaunchPane>, AgentRuntimeError>> {
        Box::pin(async move {
            match launch {
                Some(launch) => self.tmux.pane_of(key, launch).await,
                // Without the launch key no pane can be proven the agent's.
                None => Ok(None),
            }
        })
    }

    fn reconcile_one<'a>(
        &'a self,
        host: &'a HostRef,
    ) -> BoxFuture<'a, Result<Option<Reconciled>, AgentRuntimeError>> {
        Box::pin(self.settle_oldest(host))
    }

    fn host_removed(&self, host: &HostRef) {
        self.registry().entries.retain(|attempt| {
            &attempt.key.host != host
                || attempt
                    .key
                    .link
                    .as_ref()
                    .is_some_and(|link| !link.retired())
        });
    }
}

/// A closed link is a removed host. Inventory and helper discovery may have
/// waited since the request first captured it.
fn ensure_live_link(start: &AgentStart) -> Result<(), AgentRuntimeError> {
    if start.link.as_ref().is_some_and(|link| link.retired()) {
        return Err(AgentRuntimeError::Unavailable(
            "the saved host link was removed".into(),
        ));
    }
    Ok(())
}

/// The words that make a launch resume `conversation`, or none for a new
/// conversation. The id is the CLI's own, and a leading `-` would make it a
/// flag.
fn resume_words(
    cli: AgentCli,
    conversation: Option<&AgentRef>,
) -> Result<Vec<String>, AgentRuntimeError> {
    let Some(conversation) = conversation else {
        return Ok(Vec::new());
    };
    let id = conversation.as_str();
    if id.starts_with('-') {
        return Err(AgentRuntimeError::Failed(
            "the conversation id starts with '-' and would read as a flag".into(),
        ));
    }
    match cli {
        // Claude Code's ids are UUIDs: anything else is not one of its own.
        AgentCli::ClaudeCode if !is_conversation_uuid(id) => Err(AgentRuntimeError::Failed(
            "the conversation id is not a UUID, which Claude Code resumes by".into(),
        )),
        AgentCli::ClaudeCode => Ok(vec!["--resume".to_owned(), id.to_owned()]),
        AgentCli::Codex => Ok(vec!["resume".to_owned(), id.to_owned()]),
        AgentCli::OpenCode | AgentCli::GeminiCli | AgentCli::Custom => Err(
            AgentRuntimeError::Unavailable(format!("{cli} cannot resume a conversation yet")),
        ),
    }
}

/// The key that stops a turn. Cancel is a key and not an End of the session:
/// the user asked to stop the turn the agent runs, and ending the session
/// would end the process and the conversation with it. Escape is what Claude
/// Code and Codex stop on (spike `M5-01`, ADR 0037) and is assumed the same
/// for the CLIs not measured yet; it never ends a process. A custom command
/// or an unknown agent has no known cancel key, and a key sent blind could
/// end it.
fn cancel_key(cli: Option<AgentCli>) -> Result<CancelKey, AgentRuntimeError> {
    match cli {
        Some(AgentCli::ClaudeCode | AgentCli::Codex | AgentCli::OpenCode | AgentCli::GeminiCli) => {
            Ok(CancelKey::Escape)
        }
        Some(AgentCli::Custom) => Err(AgentRuntimeError::Unavailable(
            "this agent has no known cancel key".into(),
        )),
        None => Err(AgentRuntimeError::Unavailable(
            "the agent CLI of this session is not known (an earlier version started it and did not record it), so no cancel key is sent".into(),
        )),
    }
}

/// The host as the refusal of a full host names it.
fn host_label(host: &HostRef) -> String {
    match host {
        HostRef::Local => "This computer".to_owned(),
        HostRef::Saved(id) => id.as_str().to_owned(),
    }
}

fn host_name(host: &HostRef) -> String {
    match host {
        HostRef::Local => "This computer".to_owned(),
        HostRef::Saved(_) => "this host".to_owned(),
    }
}

/// A launch that cannot be planned: the agent is absent or the inventory
/// cannot say (the host cannot run it), or the request is one the planner
/// refuses (the start failed).
fn launch_error(error: LaunchError) -> AgentRuntimeError {
    match error {
        LaunchError::NotInstalled { cli, host } => {
            AgentRuntimeError::Unavailable(format!("{cli} is not installed on {host}"))
        }
        LaunchError::Inventory(error) => AgentRuntimeError::Unavailable(error.to_string()),
        other => AgentRuntimeError::Failed(other.to_string()),
    }
}

#[cfg(test)]
mod tests;

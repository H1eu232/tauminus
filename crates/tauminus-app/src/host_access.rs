// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Saved hosts for the Projects use case: [`HostExec`] and [`HostFolders`]
//! over the SSH connection the other features share, and a router that
//! sends This computer to a local adapter and a saved host to this one.
//!
//! The login is the same as for a shell: the host's group settings and
//! identity, and a connection already open is reused. A prompt (an unknown
//! host key, a password) is declined, because a project command has no
//! dialog to show it in. A host that needs one works while a session to it
//! is open, or when its key or agent signs in without asking.
//!
//! Limit: a terminal opens its own connection (see `connections.rs`), and
//! the project adapter only reuses a live one for the same login. A host
//! that asks for an interactive password or a one-time code can therefore
//! still fail here while a terminal to it is open, because the prompt is
//! declined and the terminal's connection is not shared.
//!
//! Channel opens are the one thing a deadline cannot cancel. Cutting the
//! SSH library's open half way can leave a channel the server confirms late
//! without a handle, holding one of the connection's session slots for as
//! long as the connection lives (and Files or Forwards may hold it for
//! days). So an open runs in a task that owns it to the end, and the slot is
//! an owned permit held until the channel is closed. Opening and running
//! are separate steps ([`ControlChannel`]): a channel that arrives after
//! the caller left is closed without any command sent. A dead peer can hold
//! at most [`OPENS_PER_HOST`] such tasks, and the next open fails at once
//! with `Unreachable`. The other choice, a connection of its own that the
//! deadline closes, was not taken: it would cost a login (and a prompt) per
//! project call.
//!
//! Every call is bounded as a whole. One deadline covers the login, the
//! discovery of the host's OS, the channel open and the command, so a stalled
//! step cannot hold the caller: a folder check gives up after 15 s with
//! `Unreachable("did not answer")`, a command after its own `timeout` with
//! `TimedOut`, and a family lookup after 15 s.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tauminus_domain::{HostId, HostPath, HostRef, OsFamily, UserName};

use crate::connections::{Connections, LiveKey, Login};
use crate::hosts::HostBook;
use crate::ports::{
    Answer, BoxFuture, ConnectError, ControlChannel, EntryKind, ExecError, ExecOutput, ExecRequest,
    FolderProblem, FolderScan, HostExec, HostFolders, Prompt, Prompter, SftpError, SftpPort,
    SshConnection, SubFolder, TerminalEvent, TerminalStream,
};
use crate::vault::Vault;
use tokio::sync::{Semaphore, oneshot, watch};

/// Channel opens that may be outstanding on one host at once. An open that
/// the caller gave up on keeps its slot until the server answers and the
/// channel is closed. A further open fails at once instead of waiting.
const OPENS_PER_HOST: usize = 4;
/// The open slots of one connection, with the connection they belong to.
struct Opens {
    connection: std::sync::Weak<dyn SshConnection>,
    slots: Arc<Semaphore>,
}

/// Whether two handles are the same connection (data address, not vtable).
fn same_connection(a: &Arc<dyn SshConnection>, b: &Arc<dyn SshConnection>) -> bool {
    std::ptr::eq(Arc::as_ptr(a).cast::<()>(), Arc::as_ptr(b).cast::<()>())
}

/// How long a folder check may take in all.
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);
/// Symbolic links one listing follows (one `stat` each), and how many of
/// those stats run at once on the SFTP session. Links past it are left out
/// and the listing is reported incomplete.
const MAX_LINKS: usize = 256;
const LINK_STATS: usize = 16;

/// Resolves a saved host to a login. The desktop's implementation reads the
/// host book and the vault; tests give a fixed one.
pub trait LoginSource: Send + Sync + 'static {
    fn login<'a>(&'a self, host: &'a HostId) -> BoxFuture<'a, Result<Login, String>>;

    /// What finds the host's live connection. It must not read the vault:
    /// a live-only call runs in the background, and reading the vault would
    /// count as use and keep it from locking. No default: a source that
    /// wraps another must pass this on, not fall back to [`login`](Self::login).
    fn live_key<'a>(&'a self, host: &'a HostId) -> BoxFuture<'a, Result<LiveKey, String>>;
}

/// The logins of the host book, with the vault's identities.
pub struct BookLogins {
    pub book: Arc<HostBook>,
    pub vault: Arc<Vault>,
    /// The name `ssh` would log in as when a host gives none; `None` when
    /// unknown.
    pub local_user: Option<UserName>,
}

impl std::fmt::Debug for BookLogins {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BookLogins").finish_non_exhaustive()
    }
}

impl LoginSource for BookLogins {
    fn login<'a>(&'a self, host: &'a HostId) -> BoxFuture<'a, Result<Login, String>> {
        Box::pin(async move {
            let user = self
                .local_user
                .as_ref()
                .ok_or_else(|| "the local user name is unknown".to_owned())?;
            Login::resolve(&self.book, &self.vault, host, user)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn live_key<'a>(&'a self, host: &'a HostId) -> BoxFuture<'a, Result<LiveKey, String>> {
        Box::pin(async move {
            let user = self
                .local_user
                .as_ref()
                .ok_or_else(|| "the local user name is unknown".to_owned())?;
            LiveKey::resolve(&self.book, host, user)
                .await
                .map_err(|e| e.to_string())
        })
    }
}

struct NoPrompts;

impl Prompter for NoPrompts {
    fn ask(&self, _prompt: Prompt) -> BoxFuture<'_, Answer> {
        Box::pin(async { Answer::Cancel })
    }
}

/// Runs argvs and looks at folders on saved hosts. Answers
/// [`ExecError::Unreachable`] and [`FolderProblem::Unreachable`] for This
/// computer: the router never sends it there.
pub struct SshHosts {
    logins: Arc<dyn LoginSource>,
    connections: Arc<Connections>,
    families: Mutex<HashMap<HostId, OsFamily>>,
    opens: Mutex<HashMap<HostId, Vec<Opens>>>,
}

impl std::fmt::Debug for SshHosts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SshHosts").finish_non_exhaustive()
    }
}

impl SshHosts {
    pub fn new(logins: Arc<dyn LoginSource>, connections: Arc<Connections>) -> Self {
        Self {
            logins,
            connections,
            families: Mutex::default(),
            opens: Mutex::default(),
        }
    }

    async fn connection(&self, host: &HostRef) -> Result<(HostId, Arc<dyn SshConnection>), String> {
        self.connection_with(host, false).await
    }

    /// With `live_only`, a connection already open or an error: no login.
    async fn connection_with(
        &self,
        host: &HostRef,
        live_only: bool,
    ) -> Result<(HostId, Arc<dyn SshConnection>), String> {
        let HostRef::Saved(id) = host else {
            return Err("This computer is not a saved host".to_owned());
        };
        let connection = if live_only {
            // The book only: a background lookup leaves the vault alone.
            let key = self.logins.live_key(id).await?;
            self.connections
                .live_by(&key)
                .ok_or_else(|| "not connected".to_owned())?
        } else {
            let login = self.logins.login(id).await?;
            self.connections
                .acquire(&login, Arc::new(NoPrompts))
                .await
                .map_err(|e| e.to_string())?
        };
        Ok((id.clone(), connection))
    }

    /// The open slots of the connection a host is reached through: at most
    /// [`OPENS_PER_HOST`] opens outstanding on it, whoever still waits. They
    /// belong to the connection, not to the host id: when the pool hands out
    /// another connection for the host (it was repointed, or the old one
    /// closed), that one gets a fresh set, and the old connection keeps its
    /// own until it is gone. The list per host is bounded by the connections
    /// alive at once; dead entries are dropped on each lookup.
    fn slots(&self, id: &HostId, connection: &Arc<dyn SshConnection>) -> Arc<Semaphore> {
        let mut opens = self.opens.lock().unwrap_or_else(PoisonError::into_inner);
        let sets = opens.entry(id.clone()).or_default();
        // A set lives as long as its connection: dead ones go, live ones stay
        // even when another connection for the host has appeared, so a request
        // still on the old connection finds its own exhausted set again.
        sets.retain(|known| known.connection.strong_count() > 0);
        if let Some(known) = sets.iter().find(|known| {
            known
                .connection
                .upgrade()
                .is_some_and(|c| same_connection(&c, connection))
        }) {
            return Arc::clone(&known.slots);
        }
        let slots = Arc::new(Semaphore::new(OPENS_PER_HOST));
        sets.push(Opens {
            connection: Arc::downgrade(connection),
            slots: Arc::clone(&slots),
        });
        slots
    }

    /// Windows when the login directory has a drive (OpenSSH for Windows
    /// answers `/C:/Users/me`), else POSIX. Remembered per host.
    async fn family_of(
        &self,
        id: &HostId,
        connection: &Arc<dyn SshConnection>,
    ) -> Result<OsFamily, String> {
        if let Some(family) = self
            .families
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
        {
            return Ok(*family);
        }
        let sftp = open_sftp(&self.slots(id, connection), connection).await?;
        let home = sftp.canonicalize(".").await.map_err(|e| e.to_string())?;
        let family = family_of_login_dir(&home);
        self.families
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id.clone(), family);
        Ok(family)
    }

    async fn check(&self, host: &HostRef, path: &HostPath) -> Result<(), FolderProblem> {
        let unreachable = FolderProblem::Unreachable;
        let (id, connection) = self.connection(host).await.map_err(unreachable)?;
        let slots = self.slots(&id, &connection);
        let sftp = open_sftp(&slots, &connection).await.map_err(unreachable)?;
        let remote = sftp_path(path);
        let entry = sftp.stat(&remote).await.map_err(|e| sftp_problem(&e))?;
        if entry.kind != EntryKind::Dir {
            return Err(FolderProblem::NotADirectory);
        }
        match sftp.list(&remote).await {
            // Too big to list is still a folder one can list.
            Ok(_) | Err(SftpError::TooMany(_)) => {}
            Err(e) => return Err(sftp_problem(&e)),
        }
        if path.family() == OsFamily::Posix && shell_safe(path.as_str()) {
            // Listing needs read permission; a shell also needs search
            // permission to enter, which only `cd` proves. A host that
            // allows no commands (an SFTP-only account) skips this.
            let command = format!("sh -c 'cd -- \"$1\" && pwd' sh {}", sh_quote(path.as_str()));
            if let Ok(out) =
                run_command(&slots, &connection, &command, 4096, Duration::from_secs(10)).await
                && out.code != Some(0)
            {
                return Err(FolderProblem::Unreadable(
                    "the folder cannot be entered (no search permission)".to_owned(),
                ));
            }
        }
        Ok(())
    }
}

impl SshHosts {
    async fn session(&self, host: &HostRef) -> Result<Arc<dyn SftpPort>, FolderProblem> {
        let unreachable = FolderProblem::Unreachable;
        let (id, connection) = self.connection(host).await.map_err(unreachable)?;
        open_sftp(&self.slots(&id, &connection), &connection)
            .await
            .map_err(unreachable)
    }

    async fn home_of(&self, host: &HostRef) -> Result<HostPath, FolderProblem> {
        let family = self.family(host).await?;
        let sftp = self.session(host).await?;
        let home = sftp.canonicalize(".").await.map_err(|e| sftp_problem(&e))?;
        host_path(family, &home)
    }

    async fn list_of(&self, host: &HostRef, path: &HostPath) -> Result<FolderScan, FolderProblem> {
        let sftp = self.session(host).await?;
        let remote = sftp_path(path);
        let entry = sftp.stat(&remote).await.map_err(|e| sftp_problem(&e))?;
        if entry.kind != EntryKind::Dir {
            return Err(FolderProblem::NotADirectory);
        }
        let entries = match sftp.list(&remote).await {
            Ok(entries) => entries,
            // Still a folder: it can be chosen, and a path inside it typed.
            Err(SftpError::TooMany(_)) => return Ok(FolderScan::default()),
            Err(e) => return Err(sftp_problem(&e)),
        };
        let mut scan = FolderScan {
            folders: Vec::new(),
            complete: true,
        };
        let mut links = Vec::new();
        for entry in entries {
            match entry.kind {
                EntryKind::Dir => scan.folders.push(sub_folder(entry.name, false)),
                EntryKind::Link if links.len() < MAX_LINKS => links.push(entry.name),
                EntryKind::Link => scan.complete = false,
                EntryKind::File | EntryKind::Other => {}
            }
        }
        scan.folders
            .extend(follow_links(&sftp, &remote, links).await);
        Ok(scan)
    }
}

/// Stats each link (`stat` follows it) at most [`LINK_STATS`] at a time and
/// keeps those that lead to a folder. A broken link, or one to a file, is
/// left out. O(links) round trips, [`LINK_STATS`] deep.
async fn follow_links(sftp: &Arc<dyn SftpPort>, dir: &str, names: Vec<String>) -> Vec<SubFolder> {
    let mut found = Vec::new();
    let mut running = tokio::task::JoinSet::new();
    let mut names = names.into_iter();
    loop {
        while running.len() < LINK_STATS {
            let Some(name) = names.next() else { break };
            let sftp = Arc::clone(sftp);
            let target = format!("{}/{name}", dir.trim_end_matches('/'));
            running.spawn(async move {
                let is_dir = sftp
                    .stat(&target)
                    .await
                    .is_ok_and(|e| e.kind == EntryKind::Dir);
                (name, is_dir)
            });
        }
        let Some(done) = running.join_next().await else {
            break;
        };
        if let Ok((name, true)) = done {
            found.push(sub_folder(name, true));
        }
    }
    found
}

/// The SFTP client decodes names lossily: a replacement character means the
/// host's bytes were not text, and the name would open another folder.
fn sub_folder(name: String, link: bool) -> SubFolder {
    SubFolder {
        exact_name: !name.contains('\u{fffd}'),
        name,
        link,
        denied: None,
    }
}

/// A path as an SFTP server writes it, read back: `/C:/Users/me` is
/// `C:\Users\me` on a Windows host.
fn host_path(family: OsFamily, remote: &str) -> Result<HostPath, FolderProblem> {
    let text = match family {
        OsFamily::Posix => remote.to_owned(),
        OsFamily::Windows => remote
            .strip_prefix('/')
            .unwrap_or(remote)
            .replace('/', "\\"),
    };
    HostPath::parse(family, &text).map_err(|e| FolderProblem::Unreadable(e.to_string()))
}

/// `/C:/Users/me` or `C:/Users/me` is Windows.
fn family_of_login_dir(dir: &str) -> OsFamily {
    let b = dir.strip_prefix('/').unwrap_or(dir).as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        OsFamily::Windows
    } else {
        OsFamily::Posix
    }
}

/// The path as an SFTP server writes it: `/C:/Work` for `C:\Work`.
fn sftp_path(path: &HostPath) -> String {
    match path.family() {
        OsFamily::Posix => path.as_str().to_owned(),
        OsFamily::Windows => format!("/{}", path.as_str().replace('\\', "/")),
    }
}

fn sftp_problem(error: &SftpError) -> FolderProblem {
    let text = error.to_string();
    let lower = text.to_lowercase();
    match error {
        SftpError::Closed => FolderProblem::Unreachable(text),
        _ if lower.contains("no such") || lower.contains("not found") => FolderProblem::Missing,
        _ => FolderProblem::Unreadable(text),
    }
}

/// One argument as every common login shell reads it: `sh`, dash, bash,
/// zsh, ksh, fish, csh and tcsh.
///
/// The text goes in single quotes, and the two characters some shells read
/// inside single quotes leave them: a quote becomes `'\''` and a backslash
/// `'\\'`. Fish reads `\\` and `\'` inside single quotes as escapes, so
/// plain POSIX quoting lets a name ending in a backslash close the quote
/// and run the rest as commands there. Outside quotes every one of these
/// shells reads `\\` as a backslash and `\'` as a quote. A control
/// character (a newline breaks a csh word) is refused by the callers.
fn sh_quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('\'');
    for c in text.chars() {
        match c {
            '\'' => out.push_str("'\\''"),
            '\\' => out.push_str("'\\\\'"),
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

/// Whether `text` can go to a login shell as a word: no control character.
fn shell_safe(text: &str) -> bool {
    !text.chars().any(char::is_control)
}

/// Why an open did not give a channel.
enum OpenFailure {
    /// [`OPENS_PER_HOST`] opens are outstanding already.
    Busy,
    Failed(String),
}

impl OpenFailure {
    fn text(self) -> String {
        match self {
            Self::Busy => "too many channel opens are waiting on this host".to_owned(),
            Self::Failed(why) => why,
        }
    }
}

/// Resolves when the caller has stopped waiting for the open.
type Cancelled = BoxFuture<'static, ()>;

/// Tells the task, by being dropped, that the caller is gone.
struct Gone(watch::Sender<bool>);

impl Drop for Gone {
    fn drop(&mut self) {
        let _ = self.0.send(true);
    }
}

/// Runs `open` in a task of its own, which owns the result. The caller may
/// stop waiting, but the open is never dropped, so nothing is lost inside
/// the SSH library. `deliver` runs in the task once the open has answered and
/// gets a [`Cancelled`] future: a step that waits (queueing a command) must
/// race it, so a caller that left during the wait ends it. The slot is an
/// owned permit, held until `deliver` returns.
async fn open_owned<A, T, Fut>(
    slots: &Arc<Semaphore>,
    open: Fut,
    deliver: impl FnOnce(A, Cancelled) -> BoxFuture<'static, Result<T, ConnectError>> + Send + 'static,
    discard: fn(T),
) -> Result<T, OpenFailure>
where
    A: Send + 'static,
    T: Send + 'static,
    Fut: Future<Output = Result<A, ConnectError>> + Send + 'static,
{
    let permit = Arc::clone(slots)
        .try_acquire_owned()
        .map_err(|_| OpenFailure::Busy)?;
    let (tx, rx) = oneshot::channel::<Result<T, String>>();
    let (gone_tx, mut gone_rx) = watch::channel(false);
    // Dropped with this future: on completion, or when a deadline drops it.
    let _gone = Gone(gone_tx);
    let cancelled: Cancelled = Box::pin(async move {
        let _ = gone_rx.wait_for(|gone| *gone).await;
    });
    tokio::spawn(async move {
        let result = match open.await {
            Ok(opened) => deliver(opened, cancelled).await.map_err(|e| e.to_string()),
            Err(e) => Err(e.to_string()),
        };
        if let Err(Ok(late)) = tx.send(result) {
            discard(late);
        }
        drop(permit);
    });
    rx.await
        .map_err(|_| OpenFailure::Failed("the open ended without an answer".to_owned()))?
        .map_err(OpenFailure::Failed)
}

async fn open_sftp(
    slots: &Arc<Semaphore>,
    connection: &Arc<dyn SshConnection>,
) -> Result<Arc<dyn SftpPort>, String> {
    let conn = Arc::clone(connection);
    open_owned(
        slots,
        async move { conn.open_sftp().await },
        |sftp, _cancelled| Box::pin(async move { Ok(sftp) }),
        drop,
    )
    .await
    .map_err(OpenFailure::text)
}

/// Runs `command` on a channel with no PTY and collects its output to the
/// cap, ending at exit, the deadline, or the connection's loss.
async fn run_command(
    slots: &Arc<Semaphore>,
    connection: &Arc<dyn SshConnection>,
    command: &str,
    cap: usize,
    timeout: Duration,
) -> Result<ExecOutput, ExecError> {
    let conn = Arc::clone(connection);
    let command = command.to_owned();
    // Open the channel, then run the command only if the caller still
    // waits; a channel that arrives late is closed with nothing sent.
    let mut stream = open_owned(
        slots,
        async move { conn.open_session().await },
        move |channel: Box<dyn ControlChannel>, cancelled| {
            Box::pin(async move {
                // Queueing the command can wait (a full send queue); the
                // caller leaving during that wait stops it, and the channel
                // is closed with the command not sent.
                let sent = tokio::select! {
                    biased;
                    () = cancelled => None,
                    sent = channel.exec(command) => Some(sent),
                };
                match sent {
                    Some(Ok(())) => Ok(channel.stream()),
                    Some(Err(e)) => {
                        channel.close().await;
                        Err(e)
                    }
                    None => {
                        channel.close().await;
                        Err(ConnectError::Cancelled)
                    }
                }
            })
        },
        |late: TerminalStream| late.terminator.kill(),
    )
    .await
    .map_err(|e| match e {
        OpenFailure::Busy => ExecError::Unreachable(e.text()),
        OpenFailure::Failed(why) => ExecError::Spawn(why),
    })?;
    let mut bytes = Vec::new();
    let read = async {
        while let Some(event) = stream.events.recv().await {
            match event {
                TerminalEvent::Output(chunk) => {
                    let room = cap.saturating_sub(bytes.len());
                    if chunk.len() > room {
                        bytes.extend_from_slice(&chunk[..room]);
                        return Ok((None, true));
                    }
                    bytes.extend_from_slice(&chunk);
                }
                TerminalEvent::Exited { code } => {
                    return Ok((code.and_then(|c| i32::try_from(c).ok()), false));
                }
                TerminalEvent::Lost => {
                    return Err(ExecError::Unreachable("the connection was lost".to_owned()));
                }
            }
        }
        Err(ExecError::Unreachable("the channel closed".to_owned()))
    };
    let outcome = tokio::time::timeout(timeout, read).await;
    match outcome {
        Ok(Ok((code, truncated))) => {
            if truncated {
                stream.terminator.kill();
            }
            Ok(ExecOutput {
                code,
                stdout: bytes,
                truncated,
            })
        }
        Ok(Err(e)) => Err(e),
        Err(_) => {
            stream.terminator.kill();
            Err(ExecError::TimedOut)
        }
    }
}

impl HostExec for SshHosts {
    fn run<'a>(
        &'a self,
        host: &'a HostRef,
        request: ExecRequest,
    ) -> BoxFuture<'a, Result<ExecOutput, ExecError>> {
        Box::pin(async move {
            // One deadline for the whole request: login, OS discovery, the
            // channel open and the command.
            tokio::time::timeout(request.timeout, self.run_remote(host, &request))
                .await
                .unwrap_or(Err(ExecError::TimedOut))
        })
    }
}

impl SshHosts {
    async fn run_remote(
        &self,
        host: &HostRef,
        request: &ExecRequest,
    ) -> Result<ExecOutput, ExecError> {
        let (id, connection) = self
            .connection_with(host, request.live_only)
            .await
            .map_err(ExecError::Unreachable)?;
        // The quoting is POSIX. A Windows host's shell is unknown (cmd,
        // PowerShell, or a Unix one), so nothing is run there.
        if self
            .family_of(&id, &connection)
            .await
            .map_err(ExecError::Unreachable)?
            == OsFamily::Windows
        {
            return Err(ExecError::Spawn(
                "commands on a Windows host are not supported yet".to_owned(),
            ));
        }
        run_command(
            &self.slots(&id, &connection),
            &connection,
            &remote_command(request)?,
            request.max_output,
            request.timeout,
        )
        .await
    }
}

/// `sh -c 'exec "$@" 2>/dev/null' sh env [-u NAME] [NAME=value] argv...`:
/// the login shell only has to read single-quoted words, and stderr (which
/// an exec channel merges into the output) is dropped. A removal rule
/// ending in `*` removes the bare prefix name; the remote environment is the
/// account's own, so this is not a defence against its owner.
///
/// A word with a control character is refused: csh cannot quote a newline.
fn remote_command(request: &ExecRequest) -> Result<String, ExecError> {
    let mut words: Vec<String> = vec!["env".to_owned()];
    for name in &request.env_remove {
        words.push("-u".to_owned());
        words.push(name.trim_end_matches('*').to_owned());
    }
    for (name, value) in &request.env {
        words.push(format!("{name}={value}"));
    }
    words.extend(request.argv.iter().cloned());
    if !words.iter().all(|w| shell_safe(w)) {
        return Err(ExecError::Spawn(
            "an argument holds a control character, which a login shell may misread".to_owned(),
        ));
    }
    let quoted: Vec<String> = words.iter().map(|w| sh_quote(w)).collect();
    Ok(format!(
        "sh -c 'exec \"$@\" 2>/dev/null' sh {}",
        quoted.join(" ")
    ))
}

impl HostFolders for SshHosts {
    fn family<'a>(&'a self, host: &'a HostRef) -> BoxFuture<'a, Result<OsFamily, FolderProblem>> {
        Box::pin(async move {
            let discover = async {
                let (id, connection) = self
                    .connection(host)
                    .await
                    .map_err(FolderProblem::Unreachable)?;
                self.family_of(&id, &connection)
                    .await
                    .map_err(FolderProblem::Unreachable)
            };
            tokio::time::timeout(PROBE_TIMEOUT, discover)
                .await
                .unwrap_or_else(|_| Err(FolderProblem::Unreachable("did not answer".to_owned())))
        })
    }

    fn probe<'a>(
        &'a self,
        host: &'a HostRef,
        path: &'a HostPath,
    ) -> BoxFuture<'a, Result<(), FolderProblem>> {
        Box::pin(async move {
            tokio::time::timeout(PROBE_TIMEOUT, self.check(host, path))
                .await
                .unwrap_or_else(|_| Err(FolderProblem::Unreachable("did not answer".to_owned())))
        })
    }

    fn home<'a>(&'a self, host: &'a HostRef) -> BoxFuture<'a, Result<HostPath, FolderProblem>> {
        Box::pin(async move {
            tokio::time::timeout(PROBE_TIMEOUT, self.home_of(host))
                .await
                .unwrap_or_else(|_| Err(FolderProblem::Unreachable("did not answer".to_owned())))
        })
    }

    fn list<'a>(
        &'a self,
        host: &'a HostRef,
        path: &'a HostPath,
    ) -> BoxFuture<'a, Result<FolderScan, FolderProblem>> {
        Box::pin(async move {
            tokio::time::timeout(PROBE_TIMEOUT, self.list_of(host, path))
                .await
                .unwrap_or_else(|_| Err(FolderProblem::Unreachable("did not answer".to_owned())))
        })
    }
}

/// Sends This computer to `local` and a saved host to `saved`.
pub struct Routed<L, S> {
    pub local: Arc<L>,
    pub saved: Arc<S>,
}

impl<L, S> std::fmt::Debug for Routed<L, S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Routed").finish_non_exhaustive()
    }
}

impl<L: HostExec, S: HostExec> HostExec for Routed<L, S> {
    fn run<'a>(
        &'a self,
        host: &'a HostRef,
        request: ExecRequest,
    ) -> BoxFuture<'a, Result<ExecOutput, ExecError>> {
        match host {
            HostRef::Local => self.local.run(host, request),
            HostRef::Saved(_) => self.saved.run(host, request),
        }
    }
}

impl<L: HostFolders, S: HostFolders> HostFolders for Routed<L, S> {
    fn family<'a>(&'a self, host: &'a HostRef) -> BoxFuture<'a, Result<OsFamily, FolderProblem>> {
        match host {
            HostRef::Local => self.local.family(host),
            HostRef::Saved(_) => self.saved.family(host),
        }
    }

    fn probe<'a>(
        &'a self,
        host: &'a HostRef,
        path: &'a HostPath,
    ) -> BoxFuture<'a, Result<(), FolderProblem>> {
        match host {
            HostRef::Local => self.local.probe(host, path),
            HostRef::Saved(_) => self.saved.probe(host, path),
        }
    }

    fn home<'a>(&'a self, host: &'a HostRef) -> BoxFuture<'a, Result<HostPath, FolderProblem>> {
        match host {
            HostRef::Local => self.local.home(host),
            HostRef::Saved(_) => self.saved.home(host),
        }
    }

    fn list<'a>(
        &'a self,
        host: &'a HostRef,
        path: &'a HostPath,
    ) -> BoxFuture<'a, Result<FolderScan, FolderProblem>> {
        match host {
            HostRef::Local => self.local.list(host, path),
            HostRef::Saved(_) => self.saved.list(host, path),
        }
    }
}

#[cfg(test)]
mod tests;

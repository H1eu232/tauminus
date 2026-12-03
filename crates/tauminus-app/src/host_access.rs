// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Saved hosts for the Projects use case: [`HostExec`] and [`HostFolders`]
//! over the SSH connection the other features share, and a router that
//! sends This computer to a local adapter and a saved host to this one.
//!
//! The login is the same as for a shell: the host's group settings and
//! identity, and a connection already open is reused. A call declines any
//! prompt (an unknown host key, a password), because it has no dialog to
//! show it in. [`SshHosts::connect`] is the one way in that asks: the
//! folder dialog's Connect button calls it with the view's prompter. A
//! connection either one opens is held while it is used and dropped after
//! [`HOLD_IDLE`] without use. A login that failed is not tried again by a
//! call for [`RETRY_AFTER`], so typing a path does not dial a host that is
//! down on every pause.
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
//! step cannot hold the caller: a folder check, a listing and a family
//! lookup give up after 15 s with [`FolderProblem::TimedOut`], a command
//! after its own `timeout` with `TimedOut`.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use tokio::time::Instant;

use tauminus_domain::{HostId, HostPath, HostRef, OsFamily, UserName};

use crate::connections::{Connections, LiveKey, Login};
use crate::hosts::HostBook;
use crate::ports::{
    Answer, BoxFuture, ConnectError, ControlChannel, EntryKind, ExecError, ExecOutput, ExecRequest,
    FolderProblem, FolderScan, HostExec, HostFolders, Prompt, Prompter, RemoteEntry, SftpError,
    SftpPort, SshConnection, SubFolder, TerminalEvent, TerminalStream, Terminator,
};
use crate::vault::Vault;
use tokio::sync::{Semaphore, oneshot, watch};

/// Channel opens that may be outstanding on one host at once. An open that
/// the caller gave up on keeps its slot until the server answers and the
/// channel is closed. A further open fails at once instead of waiting.
const OPENS_PER_HOST: usize = 4;
/// The open slots of one connection, with the connection they belong to.
struct Opens {
    connection: Weak<dyn SshConnection>,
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
/// How long a connection this adapter opened stays open without use.
pub(crate) const HOLD_IDLE: Duration = Duration::from_secs(300);
/// How long a failed login is answered from memory instead of dialled again.
pub(crate) const RETRY_AFTER: Duration = Duration::from_secs(30);

/// A connection this adapter keeps open, and when it was last used.
struct Held {
    connection: Arc<dyn SshConnection>,
    used: Instant,
}

/// The account a connection logs in as, read once with `id`: what decides
/// whether it may open a folder from its mode bits.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Account {
    uid: u32,
    groups: Vec<u32>,
}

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

/// Why [`SshHosts::connect`] did not log in.
#[derive(Debug, thiserror::Error)]
pub enum HostLoginError {
    /// The saved host cannot be turned into a login: gone, or under review.
    #[error("{0}")]
    Login(String),
    #[error(transparent)]
    Connect(#[from] ConnectError),
}

/// Runs argvs and looks at folders on saved hosts. Answers
/// [`ExecError::Unreachable`] and [`FolderProblem::Unreachable`] for This
/// computer: the router never sends it there.
pub struct SshHosts {
    logins: Arc<dyn LoginSource>,
    connections: Arc<Connections>,
    families: Mutex<HashMap<HostId, Learnt<OsFamily>>>,
    opens: Mutex<HashMap<HostId, Vec<Opens>>>,
    held: Arc<Mutex<HashMap<HostId, Held>>>,
    refused: Mutex<HashMap<HostId, (Instant, String)>>,
    /// `None` inside: the host runs no commands, so it is not known.
    accounts: Mutex<HashMap<HostId, Learnt<Option<Account>>>>,
}

/// What one connection told about its host. It holds for that connection
/// only: a later login, after the old one closed or the host was repointed,
/// may be another account or another machine. The weak pointer keeps the
/// old connection's address from being reused while the entry exists.
struct Learnt<T> {
    connection: Weak<dyn SshConnection>,
    value: T,
}

/// What `connection` told about host `id`, if it was asked. O(1).
fn learnt<T: Clone>(
    map: &Mutex<HashMap<HostId, Learnt<T>>>,
    id: &HostId,
    connection: &Arc<dyn SshConnection>,
) -> Option<T> {
    let map = map.lock().unwrap_or_else(PoisonError::into_inner);
    let known = map.get(id)?;
    let from = known.connection.upgrade()?;
    same_connection(&from, connection).then(|| known.value.clone())
}

/// Remembers what `connection` told about host `id`, replacing what an
/// earlier connection told. O(1).
fn learn<T>(
    map: &Mutex<HashMap<HostId, Learnt<T>>>,
    id: &HostId,
    connection: &Arc<dyn SshConnection>,
    value: T,
) {
    map.lock().unwrap_or_else(PoisonError::into_inner).insert(
        id.clone(),
        Learnt {
            connection: Arc::downgrade(connection),
            value,
        },
    );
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
            held: Arc::default(),
            refused: Mutex::default(),
            accounts: Mutex::default(),
        }
    }

    /// Logs in to a saved host, asking `prompter` whatever the login needs,
    /// and holds the connection for the calls that follow. A connection
    /// already open is reused without asking.
    ///
    /// # Errors
    /// The host has no login, or the login failed or was declined.
    pub async fn connect(
        &self,
        host: &HostRef,
        prompter: Arc<dyn Prompter>,
    ) -> Result<(), HostLoginError> {
        let HostRef::Saved(id) = host else {
            return Ok(());
        };
        let login = self.logins.login(id).await.map_err(HostLoginError::Login)?;
        let connection = self.connections.acquire(&login, prompter).await?;
        self.refused_lock().remove(id);
        self.hold(id, connection);
        Ok(())
    }

    /// The live connection to a saved host, or a login that asks nothing.
    /// A login that failed within [`RETRY_AFTER`] fails again at once.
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
        if live_only {
            // The book only: a background lookup leaves the vault alone.
            let key = self.logins.live_key(id).await?;
            let connection = self
                .connections
                .live_by(&key)
                .ok_or_else(|| "not connected".to_owned())?;
            return Ok((id.clone(), connection));
        }
        let login = self.logins.login(id).await?;
        if let Some(connection) = self.connections.live(&login) {
            self.hold(id, Arc::clone(&connection));
            return Ok((id.clone(), connection));
        }
        if let Some((at, why)) = self.refused_lock().get(id)
            && at.elapsed() < RETRY_AFTER
        {
            return Err(why.clone());
        }
        match self.connections.acquire(&login, Arc::new(NoPrompts)).await {
            Ok(connection) => {
                self.refused_lock().remove(id);
                self.hold(id, Arc::clone(&connection));
                Ok((id.clone(), connection))
            }
            Err(e) => {
                let why = e.to_string();
                self.refused_lock()
                    .insert(id.clone(), (Instant::now(), why.clone()));
                Err(why)
            }
        }
    }

    fn refused_lock(&self) -> std::sync::MutexGuard<'_, HashMap<HostId, (Instant, String)>> {
        self.refused.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Keeps `connection` open for [`HOLD_IDLE`] after its last use. One
    /// task per held host drops it once that passes. O(1).
    fn hold(&self, id: &HostId, connection: Arc<dyn SshConnection>) {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        if let Some(known) = held.get_mut(id) {
            if !same_connection(&known.connection, &connection) {
                known.connection = connection;
            }
            known.used = now;
            return;
        }
        held.insert(
            id.clone(),
            Held {
                connection,
                used: now,
            },
        );
        drop(held);
        let held = Arc::downgrade(&self.held);
        let id = id.clone();
        tokio::spawn(async move {
            let mut until = now + HOLD_IDLE;
            loop {
                tokio::time::sleep_until(until).await;
                let Some(held) = held.upgrade() else { return };
                let mut held = held.lock().unwrap_or_else(PoisonError::into_inner);
                match held.get(&id) {
                    Some(known) if known.used + HOLD_IDLE > Instant::now() => {
                        until = known.used + HOLD_IDLE;
                    }
                    Some(_) => {
                        held.remove(&id);
                        return;
                    }
                    None => return,
                }
            }
        });
    }

    /// The account the connection logs in as, asked once per connection.
    /// `None` when the host runs no commands.
    async fn account(
        &self,
        id: &HostId,
        slots: &Arc<Semaphore>,
        connection: &Arc<dyn SshConnection>,
    ) -> Option<Account> {
        if let Some(known) = learnt(&self.accounts, id, connection) {
            return known;
        }
        let account = run_command(
            slots,
            connection,
            "sh -c 'id -u && id -G'",
            4096,
            Duration::from_secs(10),
        )
        .await
        .ok()
        .filter(|out| out.code == Some(0))
        .and_then(|out| parse_account(&String::from_utf8_lossy(&out.stdout)));
        learn(&self.accounts, id, connection, account.clone());
        account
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
    /// answers `/C:/Users/me`), else POSIX. Remembered per connection.
    async fn family_of(
        &self,
        id: &HostId,
        connection: &Arc<dyn SshConnection>,
    ) -> Result<OsFamily, String> {
        if let Some(family) = learnt(&self.families, id, connection) {
            return Ok(family);
        }
        let sftp = open_sftp(&self.slots(id, connection), connection).await?;
        let home = sftp.canonicalize(".").await.map_err(|e| e.to_string())?;
        let family = family_of_login_dir(&home);
        learn(&self.families, id, connection, family);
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
        if path.family() == OsFamily::Posix && shell_safe(path.as_str()) {
            // A shell proves both permissions in one round trip: search to
            // enter, read to list. O(1) whatever the folder holds. SFTP is
            // asked too below: the browser lists through it, and a server
            // can allow the shell and refuse SFTP the folder.
            let command = format!(
                "sh -c 'cd -- \"$1\" && test -r . && pwd' sh {}",
                sh_quote(path.as_str())
            );
            match run_command(&slots, &connection, &command, 4096, Duration::from_secs(10)).await {
                Ok(out) if out.code == Some(0) => {}
                Ok(out) if out.code.is_some() => {
                    return Err(FolderProblem::Unreadable(
                        "the folder cannot be opened (no read or search permission)".to_owned(),
                    ));
                }
                // No commands here (an SFTP-only account): SFTP alone decides.
                _ => {}
            }
        }
        // Opening the folder for a listing needs read permission. Nothing is
        // read from it, so a huge folder costs the same as an empty one.
        sftp.open_dir(&remote).await.map_err(|e| sftp_problem(&e))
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
        let unreachable = FolderProblem::Unreachable;
        let (id, connection) = self.connection(host).await.map_err(unreachable)?;
        let slots = self.slots(&id, &connection);
        let sftp = open_sftp(&slots, &connection).await.map_err(unreachable)?;
        let remote = sftp_path(path);
        let entry = sftp.stat(&remote).await.map_err(|e| sftp_problem(&e))?;
        if entry.kind != EntryKind::Dir {
            return Err(FolderProblem::NotADirectory);
        }
        // Past the cap the entries read so far still show, marked incomplete.
        let (entries, complete) = sftp
            .list_partial(&remote)
            .await
            .map_err(|e| sftp_problem(&e))?;
        let account = if path.family() == OsFamily::Posix {
            self.account(&id, &slots, &connection).await
        } else {
            None
        };
        let mut scan = FolderScan {
            folders: Vec::new(),
            complete,
            links_skipped: 0,
        };
        let mut links = Vec::new();
        for entry in entries {
            match entry.kind {
                EntryKind::Dir => scan
                    .folders
                    .push(sub_folder(&entry, false, account.as_ref())),
                EntryKind::Link if links.len() < MAX_LINKS => links.push(entry.name),
                EntryKind::Link => scan.links_skipped += 1,
                EntryKind::File | EntryKind::Other => {}
            }
        }
        scan.folders
            .extend(follow_links(&sftp, &remote, links, account.as_ref()).await);
        Ok(scan)
    }
}

/// Stats each link (`stat` follows it) at most [`LINK_STATS`] at a time and
/// keeps those that lead to a folder. A broken link, or one to a file, is
/// left out. O(links) round trips, [`LINK_STATS`] deep.
async fn follow_links(
    sftp: &Arc<dyn SftpPort>,
    dir: &str,
    names: Vec<String>,
    account: Option<&Account>,
) -> Vec<SubFolder> {
    let mut found = Vec::new();
    let mut running = tokio::task::JoinSet::new();
    let mut names = names.into_iter();
    loop {
        while running.len() < LINK_STATS {
            let Some(name) = names.next() else { break };
            let sftp = Arc::clone(sftp);
            let target = format!("{}/{name}", dir.trim_end_matches('/'));
            running.spawn(async move {
                let target = sftp
                    .stat(&target)
                    .await
                    .ok()
                    .filter(|e| e.kind == EntryKind::Dir);
                (name, target)
            });
        }
        let Some(done) = running.join_next().await else {
            break;
        };
        if let Ok((name, Some(target))) = done {
            found.push(sub_folder(&RemoteEntry { name, ..target }, true, account));
        }
    }
    found
}

/// The SFTP client decodes names lossily: a replacement character means the
/// host's bytes were not text, and the name would open another folder.
fn sub_folder(entry: &RemoteEntry, link: bool, account: Option<&Account>) -> SubFolder {
    SubFolder {
        exact_name: !entry.name.contains('\u{fffd}'),
        name: entry.name.clone(),
        link,
        denied: account.and_then(|a| denied_by_mode(entry, a)),
    }
}

/// Why `account` cannot open a folder, from its mode bits and owner: it
/// needs read to list and search to enter. `None` when it may, or when the
/// server sent no mode or owner. Root may open any folder. An ACL can
/// grant or deny more than the bits say; the check when the folder is
/// picked still has the last word.
fn denied_by_mode(entry: &RemoteEntry, account: &Account) -> Option<String> {
    let (Some(mode), Some(owner), Some(group)) = (entry.mode, entry.owner, entry.group) else {
        return None;
    };
    if account.uid == 0 {
        return None;
    }
    let bits = if owner == account.uid {
        mode >> 6
    } else if account.groups.contains(&group) {
        mode >> 3
    } else {
        mode
    };
    (bits & 0o5 != 0o5).then(|| "your account has no read and search permission here".to_owned())
}

/// `id -u`, then `id -G`, one per line.
fn parse_account(out: &str) -> Option<Account> {
    let mut lines = out.lines();
    let uid = lines.next()?.trim().parse().ok()?;
    let groups = lines
        .next()
        .unwrap_or_default()
        .split_whitespace()
        .filter_map(|g| g.parse().ok())
        .collect();
    Some(Account { uid, groups })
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
/// zsh, ksh, fish, csh and tcsh read back `text`, and PowerShell reads one
/// word that runs nothing.
///
/// Plain runs go in single quotes. Three kinds of character leave them:
/// - `'`, and U+2018 to U+201B, which PowerShell also takes as single
///   quotes, go in double quotes: `"'"`.
/// - A backslash goes out bare as `\\`: fish reads `\\` and `\'` inside
///   single quotes as escapes, so a name ending in a backslash would close
///   the quote under fish.
/// - `!` goes out as `\!`: tcsh expands history even under `-c`, also in
///   single quotes.
///
/// Every shell above reads `\\`, `\!` and a double-quoted quote as that
/// one character. PowerShell keeps the backslash of `\\` and `\!`, so a
/// word with either reaches the command changed, but still as one word. A
/// control character (a newline breaks a csh word) is refused by the
/// callers. O(text length).
fn sh_quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    let mut open = false;
    for c in text.chars() {
        let bare = match c {
            '\'' | '\u{2018}'..='\u{201B}' => Some(format!("\"{c}\"")),
            '\\' => Some("\\\\".to_owned()),
            '!' => Some("\\!".to_owned()),
            _ => None,
        };
        if let Some(piece) = bare {
            if open {
                out.push('\'');
                open = false;
            }
            out.push_str(&piece);
        } else {
            if !open {
                out.push('\'');
                open = true;
            }
            out.push(c);
        }
    }
    if out.is_empty() {
        out.push_str("''");
    } else if open {
        out.push('\'');
    }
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
    // The whole call's deadline can drop this future mid-read; the guard
    // then ends the command, so nothing keeps running on the host.
    let mut ending = EndOnDrop {
        terminator: &*stream.terminator,
        armed: true,
    };
    let mut bytes = Vec::new();
    let events = &mut stream.events;
    let read = async {
        while let Some(event) = events.recv().await {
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
    // An exit or a lost link needs no kill; a cap or a timeout does, by
    // the guard's drop.
    ending.armed = matches!(outcome, Ok(Ok((_, true))) | Err(_));
    drop(ending);
    match outcome {
        Ok(Ok((code, truncated))) => Ok(ExecOutput {
            code,
            stdout: bytes,
            truncated,
        }),
        Ok(Err(e)) => Err(e),
        Err(_) => Err(ExecError::TimedOut),
    }
}

/// Kills a command's channel when dropped while armed.
struct EndOnDrop<'a> {
    terminator: &'a dyn Terminator,
    armed: bool,
}

impl Drop for EndOnDrop<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.terminator.kill();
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
                .unwrap_or(Err(FolderProblem::TimedOut))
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
                .unwrap_or(Err(FolderProblem::TimedOut))
        })
    }

    fn home<'a>(&'a self, host: &'a HostRef) -> BoxFuture<'a, Result<HostPath, FolderProblem>> {
        Box::pin(async move {
            tokio::time::timeout(PROBE_TIMEOUT, self.home_of(host))
                .await
                .unwrap_or(Err(FolderProblem::TimedOut))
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
                .unwrap_or(Err(FolderProblem::TimedOut))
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

// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::BTreeMap;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use tauminus_domain::{Forward, Host, HostName, Inventory, Label, ProjectList, ProjectOrigin};
use tokio::sync::{mpsc, watch};

use crate::fakes::login;
use crate::ports::{
    ConnectError, ControlChannel, Download, ForwardHandle, HostStore, ProjectStore, RemoteEntry,
    SftpPort, SshConnector, StoreError, TerminalInput, TerminalStream, Terminator,
    TransferProgress, TunnelError, Upload,
};
use crate::projects::Projects;

use super::*;

/// What the fake server answers for a path.
type Stat = Result<EntryKind, &'static str>;

#[derive(Default)]
struct FakeSftp {
    home: StdMutex<String>,
    stats: StdMutex<BTreeMap<String, Stat>>,
    lists: StdMutex<BTreeMap<String, &'static str>>,
    entries: StdMutex<BTreeMap<String, Vec<(String, EntryKind)>>>,
    stat_calls: StdMutex<Vec<String>>,
    canonicalized: AtomicUsize,
    stall_canonicalize: std::sync::atomic::AtomicBool,
    /// Mode, owner and group by full path, as the server reports them.
    perms: StdMutex<BTreeMap<String, (u32, u32, u32)>>,
}

impl FakeSftp {
    fn with_perms(&self, path: &str, mut entry: RemoteEntry) -> RemoteEntry {
        if let Some((mode, owner, group)) = self.perms.lock().unwrap().get(path).copied() {
            entry.mode = Some(mode);
            entry.owner = Some(owner);
            entry.group = Some(group);
        }
        entry
    }
}

fn entry(kind: EntryKind) -> RemoteEntry {
    RemoteEntry {
        name: "x".into(),
        kind,
        size: 0,
        modified: None,
        mode: None,
        owner: None,
        group: None,
    }
}

impl SftpPort for FakeSftp {
    fn list<'a>(&'a self, dir: &'a str) -> BoxFuture<'a, Result<Vec<RemoteEntry>, SftpError>> {
        let refused = self.lists.lock().unwrap().get(dir).copied();
        let found = self.entries.lock().unwrap().get(dir).cloned();
        Box::pin(async move {
            match refused {
                Some("too many") => Err(SftpError::TooMany(100_000)),
                Some(why) => Err(SftpError::Server(why.to_owned())),
                None => Ok(found
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(name, kind)| {
                        let full = format!("{}/{name}", dir.trim_end_matches('/'));
                        self.with_perms(
                            &full,
                            RemoteEntry {
                                name,
                                ..entry(kind)
                            },
                        )
                    })
                    .collect()),
            }
        })
    }
    fn stat<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<RemoteEntry, SftpError>> {
        self.stat_calls.lock().unwrap().push(path.to_owned());
        let found = self.stats.lock().unwrap().get(path).copied();
        Box::pin(async move {
            match found {
                Some(Ok(kind)) => Ok(self.with_perms(path, entry(kind))),
                Some(Err(why)) => Err(SftpError::Server(why.to_owned())),
                None => Err(SftpError::Server("No such file".to_owned())),
            }
        })
    }
    fn canonicalize<'a>(&'a self, _path: &'a str) -> BoxFuture<'a, Result<String, SftpError>> {
        self.canonicalized.fetch_add(1, Ordering::SeqCst);
        let home = self.home.lock().unwrap().clone();
        let stall = self.stall_canonicalize.load(Ordering::SeqCst);
        Box::pin(async move {
            if stall {
                std::future::pending::<()>().await;
            }
            Ok(home)
        })
    }
    fn mkdir<'a>(&'a self, _p: &'a str) -> BoxFuture<'a, Result<(), SftpError>> {
        Box::pin(async { Err(SftpError::Closed) })
    }
    fn remove_file<'a>(&'a self, _p: &'a str) -> BoxFuture<'a, Result<(), SftpError>> {
        Box::pin(async { Err(SftpError::Closed) })
    }
    fn remove_dir<'a>(&'a self, _p: &'a str) -> BoxFuture<'a, Result<(), SftpError>> {
        Box::pin(async { Err(SftpError::Closed) })
    }
    fn rename<'a>(&'a self, _f: &'a str, _t: &'a str) -> BoxFuture<'a, Result<(), SftpError>> {
        Box::pin(async { Err(SftpError::Closed) })
    }
    fn chmod<'a>(&'a self, _p: &'a str, _m: u32) -> BoxFuture<'a, Result<(), SftpError>> {
        Box::pin(async { Err(SftpError::Closed) })
    }
    fn download<'a>(
        &'a self,
        _j: &'a Download,
        _p: watch::Sender<TransferProgress>,
        _c: watch::Receiver<()>,
    ) -> BoxFuture<'a, Result<u64, SftpError>> {
        Box::pin(async { Err(SftpError::Closed) })
    }
    fn upload<'a>(
        &'a self,
        _j: &'a Upload,
        _p: watch::Sender<TransferProgress>,
        _c: watch::Receiver<()>,
    ) -> BoxFuture<'a, Result<u64, SftpError>> {
        Box::pin(async { Err(SftpError::Closed) })
    }
    fn open_read<'a>(
        &'a self,
        _p: &'a str,
    ) -> BoxFuture<'a, Result<Arc<dyn crate::ports::RemoteRead>, SftpError>> {
        Box::pin(async { Err(SftpError::Closed) })
    }
    fn open_write<'a>(
        &'a self,
        _j: &'a crate::ports::HostCopy,
        _s: &'a RemoteEntry,
    ) -> BoxFuture<'a, Result<Arc<dyn crate::ports::RemoteWrite>, SftpError>> {
        Box::pin(async { Err(SftpError::Closed) })
    }
    fn resume_plan<'a>(
        &'a self,
        _j: &'a crate::ports::TransferJob,
    ) -> BoxFuture<'a, Result<tauminus_domain::Start, SftpError>> {
        Box::pin(async { Err(SftpError::Closed) })
    }
    fn discard<'a>(
        &'a self,
        _j: &'a crate::ports::TransferJob,
    ) -> BoxFuture<'a, Result<(), SftpError>> {
        Box::pin(async { Err(SftpError::Closed) })
    }
}

/// What a command prints, by a word in it.
#[derive(Clone)]
enum Reply {
    Out(&'static str, u32),
    Lost,
    Hang,
}

/// How a channel open goes.
#[derive(Clone, Copy)]
enum OpenMode {
    Normal,
    /// The server never confirms.
    Stall,
    /// The server confirms after this long, whoever still waits.
    Late(Duration),
}

struct Killer(Arc<AtomicUsize>);

impl Terminator for Killer {
    fn terminate(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[derive(Default)]
struct FakeConn {
    sftp: Arc<FakeSftp>,
    /// Commands sent on a channel (not merely opened).
    commands: Arc<StdMutex<Vec<String>>>,
    replies: Arc<StdMutex<Vec<(&'static str, Reply)>>>,
    kills: Arc<AtomicUsize>,
    /// Channels opened and then closed without a command.
    closed_channels: Arc<AtomicUsize>,
    /// Session opens begun.
    sessions: Arc<AtomicUsize>,
    /// This many opens go normally before `mode` applies.
    normal_opens: AtomicUsize,
    mode: StdMutex<Option<OpenMode>>,
    /// Queueing a command on a new channel never finishes.
    dispatch_pending: std::sync::atomic::AtomicBool,
    /// False once the connection has ended: the pool logs in again.
    ended: std::sync::atomic::AtomicBool,
}

impl FakeConn {
    fn reply_with(&self, word: &'static str, reply: Reply) {
        self.replies.lock().unwrap().push((word, reply));
    }

    fn set_mode(&self, mode: OpenMode) {
        *self.mode.lock().unwrap() = Some(mode);
    }
}

struct FakeChannel {
    commands: Arc<StdMutex<Vec<String>>>,
    replies: Arc<StdMutex<Vec<(&'static str, Reply)>>>,
    kills: Arc<AtomicUsize>,
    closed_channels: Arc<AtomicUsize>,
    /// Queueing the command never finishes, as a full send queue would.
    dispatch_pending: bool,
    sent: StdMutex<Option<String>>,
}

impl ControlChannel for FakeChannel {
    fn exec(&self, command: String) -> BoxFuture<'_, Result<(), ConnectError>> {
        Box::pin(async move {
            if self.dispatch_pending {
                std::future::pending::<()>().await;
            }
            // Recorded when the queueing completes, not when it starts.
            self.commands.lock().unwrap().push(command.clone());
            *self.sent.lock().unwrap() = Some(command);
            Ok(())
        })
    }

    fn stream(self: Box<Self>) -> TerminalStream {
        let command = self.sent.lock().unwrap().clone().unwrap_or_default();
        let reply = self
            .replies
            .lock()
            .unwrap()
            .iter()
            .find(|(word, _)| command.contains(word))
            .map(|(_, r)| r.clone());
        let (events_tx, events) = mpsc::channel(8);
        let (input, _unused) = mpsc::channel::<TerminalInput>(1);
        match reply {
            None | Some(Reply::Lost) => {
                events_tx.try_send(TerminalEvent::Lost).unwrap();
            }
            Some(Reply::Out(text, code)) => {
                events_tx
                    .try_send(TerminalEvent::Output(text.as_bytes().to_vec()))
                    .unwrap();
                events_tx
                    .try_send(TerminalEvent::Exited { code: Some(code) })
                    .unwrap();
            }
            Some(Reply::Hang) => {
                // Keep the sender alive so the stream never ends.
                std::mem::forget(events_tx);
            }
        }
        TerminalStream {
            input,
            events,
            terminator: Box::new(Killer(Arc::clone(&self.kills))),
        }
    }

    fn close(self: Box<Self>) -> BoxFuture<'static, ()> {
        self.closed_channels.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {})
    }
}

impl SshConnection for FakeConn {
    fn open_shell<'a>(
        &'a self,
        _size: tauminus_domain::TerminalSize,
        _options: &'a tauminus_domain::SessionOptions,
    ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>> {
        Box::pin(async { Err(ConnectError::Cancelled) })
    }
    fn start_forward<'a>(
        &'a self,
        _forward: &'a Forward,
    ) -> BoxFuture<'a, Result<ForwardHandle, TunnelError>> {
        Box::pin(async { Err(TunnelError::Closed) })
    }
    fn open_control<'a>(
        &'a self,
        _command: &'a str,
    ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>> {
        // The adapter opens and runs in two steps.
        Box::pin(async { Err(ConnectError::Cancelled) })
    }
    fn open_session(&self) -> BoxFuture<'_, Result<Box<dyn ControlChannel>, ConnectError>> {
        self.sessions.fetch_add(1, Ordering::SeqCst);
        let mode = if self
            .normal_opens
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            OpenMode::Normal
        } else {
            self.mode.lock().unwrap().unwrap_or(OpenMode::Normal)
        };
        let channel = FakeChannel {
            commands: Arc::clone(&self.commands),
            replies: Arc::clone(&self.replies),
            kills: Arc::clone(&self.kills),
            closed_channels: Arc::clone(&self.closed_channels),
            dispatch_pending: self.dispatch_pending.load(Ordering::SeqCst),
            sent: StdMutex::new(None),
        };
        Box::pin(async move {
            match mode {
                OpenMode::Normal => {}
                OpenMode::Stall => std::future::pending::<()>().await,
                OpenMode::Late(after) => tokio::time::sleep(after).await,
            }
            Ok(Box::new(channel) as Box<dyn ControlChannel>)
        })
    }
    fn open_sftp(&self) -> BoxFuture<'_, Result<Arc<dyn SftpPort>, ConnectError>> {
        let sftp = Arc::clone(&self.sftp) as Arc<dyn SftpPort>;
        Box::pin(async move { Ok(sftp) })
    }
    fn is_open(&self) -> bool {
        !self.ended.load(Ordering::SeqCst)
    }
    fn closed(&self) -> BoxFuture<'_, ()> {
        Box::pin(std::future::pending())
    }
}

struct FakeSsh {
    conn: StdMutex<Arc<FakeConn>>,
    logins: AtomicUsize,
    /// The login asks for a password and fails without one.
    asks: std::sync::atomic::AtomicBool,
}

impl SshConnector for FakeSsh {
    fn connection<'a>(
        &'a self,
        _target: &'a tauminus_domain::SshTarget,
        prompter: Arc<dyn Prompter>,
        _credentials: Arc<crate::ports::Credentials>,
        _forward_agent: bool,
    ) -> BoxFuture<'a, Result<Arc<dyn SshConnection>, ConnectError>> {
        self.logins.fetch_add(1, Ordering::SeqCst);
        let asks = self.asks.load(Ordering::SeqCst);
        let conn = Arc::clone(&self.conn.lock().unwrap()) as Arc<dyn SshConnection>;
        Box::pin(async move {
            if asks {
                let answer = prompter
                    .ask(Prompt::Password {
                        endpoint: "ops@web.internal".into(),
                    })
                    .await;
                if !matches!(answer, Answer::Secret(_)) {
                    return Err(ConnectError::Cancelled);
                }
            }
            Ok(conn)
        })
    }
    fn run_script<'a>(
        &'a self,
        _target: &'a tauminus_domain::SshTarget,
        _prompter: Arc<dyn Prompter>,
        _credentials: Arc<crate::ports::Credentials>,
        _script: &'a str,
    ) -> BoxFuture<'a, Result<crate::ports::ScriptOutcome, ConnectError>> {
        Box::pin(async { Err(ConnectError::Cancelled) })
    }
}

struct FixedLogins {
    missing: bool,
    stall: std::sync::atomic::AtomicBool,
}

impl LoginSource for FixedLogins {
    fn login<'a>(&'a self, host: &'a HostId) -> BoxFuture<'a, Result<Login, String>> {
        let missing = self.missing;
        let stall = self.stall.load(Ordering::SeqCst);
        let id = host.to_string();
        Box::pin(async move {
            if stall {
                std::future::pending::<()>().await;
            }
            if missing {
                return Err(format!("no saved host {id}"));
            }
            Ok(login(&id, "web.internal"))
        })
    }

    /// No vault here: the whole login is the key.
    fn live_key<'a>(&'a self, host: &'a HostId) -> BoxFuture<'a, Result<LiveKey, String>> {
        Box::pin(async move { self.login(host).await.map(|login| LiveKey::of(&login)) })
    }
}

struct Rig {
    logins: Arc<FixedLogins>,
    conn: Arc<FakeConn>,
    connector: Arc<FakeSsh>,
    hosts: SshHosts,
    web: HostRef,
}

fn rig_with(missing: bool) -> Rig {
    let conn = Arc::new(FakeConn::default());
    *conn.sftp.home.lock().unwrap() = "/home/ops".to_owned();
    let connector = Arc::new(FakeSsh {
        conn: StdMutex::new(Arc::clone(&conn)),
        logins: AtomicUsize::new(0),
        asks: std::sync::atomic::AtomicBool::default(),
    });
    let connections = Arc::new(Connections::new(
        Arc::clone(&connector) as Arc<dyn SshConnector>
    ));
    let logins = Arc::new(FixedLogins {
        missing,
        stall: std::sync::atomic::AtomicBool::default(),
    });
    Rig {
        hosts: SshHosts::new(Arc::clone(&logins) as Arc<dyn LoginSource>, connections),
        logins,
        conn,
        connector,
        web: HostRef::Saved(HostId::parse("web").unwrap()),
    }
}

fn rig() -> Rig {
    rig_with(false)
}

fn path(family: OsFamily, text: &str) -> HostPath {
    HostPath::parse(family, text).unwrap()
}

impl Rig {
    fn dyn_conn(&self) -> Arc<dyn SshConnection> {
        Arc::clone(&self.conn) as Arc<dyn SshConnection>
    }
    /// The open slots of the first connection.
    fn slots(&self) -> Arc<Semaphore> {
        self.hosts
            .slots(&HostId::parse("web").unwrap(), &self.dyn_conn())
    }
    fn dir(&self, p: &str) {
        self.conn
            .sftp
            .stats
            .lock()
            .unwrap()
            .insert(p.to_owned(), Ok(EntryKind::Dir));
    }
    fn reply(&self, word: &'static str, reply: Reply) {
        self.conn.replies.lock().unwrap().push((word, reply));
    }
}

#[tokio::test]
async fn the_family_comes_from_the_login_directory_and_is_asked_once() {
    let r = rig();
    assert_eq!(r.hosts.family(&r.web).await, Ok(OsFamily::Posix));
    assert_eq!(r.hosts.family(&r.web).await, Ok(OsFamily::Posix));
    assert_eq!(r.conn.sftp.canonicalized.load(Ordering::SeqCst), 1);
    assert_eq!(
        r.connector.logins.load(Ordering::SeqCst),
        1,
        "one connection reused"
    );
    let w = rig();
    *w.conn.sftp.home.lock().unwrap() = "/C:/Users/me".to_owned();
    assert_eq!(w.hosts.family(&w.web).await, Ok(OsFamily::Windows));
    assert_eq!(family_of_login_dir("C:/Users/me"), OsFamily::Windows);
    assert_eq!(family_of_login_dir("/Users/me"), OsFamily::Posix);
}

#[tokio::test]
async fn a_folder_the_shell_enters_but_sftp_cannot_open_is_unreadable() {
    let r = rig();
    // The shell may enter and read it; SFTP, which the browser lists
    // through, refuses it (a chroot, a ForceCommand, an ACL on sftp-server).
    r.reply("cd --", Reply::Out("/srv/api\n", 0));
    r.dir("/srv/api");
    r.conn
        .sftp
        .lists
        .lock()
        .unwrap()
        .insert("/srv/api".into(), "Permission denied");
    let out = r
        .hosts
        .probe(&r.web, &path(OsFamily::Posix, "/srv/api"))
        .await;
    assert!(
        matches!(&out, Err(FolderProblem::Unreadable(m)) if m.contains("Permission denied")),
        "{out:?}"
    );
    assert!(
        r.conn
            .commands
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.contains("cd --")),
        "the shell was asked first"
    );
}

#[tokio::test]
async fn a_folder_is_missing_a_file_unreadable_or_fine() {
    let r = rig();
    r.reply("cd --", Reply::Out("/srv/api\n", 0));
    r.dir("/srv/api");
    let p = path(OsFamily::Posix, "/srv/api");
    assert_eq!(r.hosts.probe(&r.web, &p).await, Ok(()));
    let gone = path(OsFamily::Posix, "/srv/gone");
    assert_eq!(
        r.hosts.probe(&r.web, &gone).await,
        Err(FolderProblem::Missing)
    );
    r.conn
        .sftp
        .stats
        .lock()
        .unwrap()
        .insert("/srv/file".into(), Ok(EntryKind::File));
    assert_eq!(
        r.hosts
            .probe(&r.web, &path(OsFamily::Posix, "/srv/file"))
            .await,
        Err(FolderProblem::NotADirectory)
    );
    r.dir("/srv/locked");
    r.conn
        .sftp
        .lists
        .lock()
        .unwrap()
        .insert("/srv/locked".into(), "Permission denied");
    // An account that runs no commands: the listing decides.
    r.conn.replies.lock().unwrap().clear();
    let locked = r
        .hosts
        .probe(&r.web, &path(OsFamily::Posix, "/srv/locked"))
        .await;
    assert!(
        matches!(&locked, Err(FolderProblem::Unreadable(m)) if m.contains("Permission denied")),
        "{locked:?}"
    );
}

#[tokio::test]
async fn a_folder_that_lists_but_cannot_be_entered_is_unreadable() {
    let r = rig();
    r.dir("/srv/noexec");
    r.reply("cd --", Reply::Out("", 1));
    let out = r
        .hosts
        .probe(&r.web, &path(OsFamily::Posix, "/srv/noexec"))
        .await;
    assert!(matches!(out, Err(FolderProblem::Unreadable(m)) if m.contains("search")));
    let commands = r.conn.commands.lock().unwrap().clone();
    assert_eq!(
        commands,
        ["sh -c 'cd -- \"$1\" && test -r . && pwd' sh '/srv/noexec'"]
    );
}

#[tokio::test]
async fn an_sftp_only_account_skips_the_enter_check() {
    let r = rig();
    r.dir("/srv/api");
    // No reply scripted: opening the channel is refused.
    assert_eq!(
        r.hosts
            .probe(&r.web, &path(OsFamily::Posix, "/srv/api"))
            .await,
        Ok(())
    );
}

#[tokio::test]
async fn a_path_with_a_quote_reaches_the_shell_as_one_word() {
    let r = rig();
    r.dir("/srv/it's");
    r.reply("cd --", Reply::Out("", 0));
    r.hosts
        .probe(&r.web, &path(OsFamily::Posix, "/srv/it's"))
        .await
        .unwrap();
    let commands = r.conn.commands.lock().unwrap().clone();
    assert_eq!(
        commands[0],
        r#"sh -c 'cd -- "$1" && test -r . && pwd' sh '/srv/it'"'"'s'"#
    );
}

#[tokio::test]
async fn a_windows_folder_is_checked_over_sftp_only_with_a_drive_path() {
    let r = rig();
    r.dir("/C:/Work/App");
    let p = path(OsFamily::Windows, r"C:\Work\App");
    assert_eq!(r.hosts.probe(&r.web, &p).await, Ok(()));
    assert_eq!(
        r.conn.sftp.stat_calls.lock().unwrap().clone(),
        ["/C:/Work/App"]
    );
    assert!(
        r.conn.commands.lock().unwrap().is_empty(),
        "no shell is guessed"
    );
}

#[tokio::test]
async fn an_unusable_login_is_unreachable_and_names_the_cause() {
    let r = rig_with(true);
    let out = r.hosts.probe(&r.web, &path(OsFamily::Posix, "/a")).await;
    assert!(matches!(out, Err(FolderProblem::Unreachable(m)) if m.contains("no saved host web")));
    assert!(matches!(
        r.hosts.family(&r.web).await,
        Err(FolderProblem::Unreachable(_))
    ));
    let run = r
        .hosts
        .run(&r.web, ExecRequest::new(vec!["true".into()]))
        .await;
    assert!(matches!(run, Err(ExecError::Unreachable(_))));
    // This computer is not this adapter's.
    assert!(matches!(
        r.hosts
            .probe(&HostRef::Local, &path(OsFamily::Posix, "/a"))
            .await,
        Err(FolderProblem::Unreachable(_))
    ));
}

#[tokio::test]
async fn a_command_runs_as_one_quoted_line_without_stderr() {
    let r = rig();
    r.reply("exec", Reply::Out("/srv/api\n", 0));
    let mut request = ExecRequest::new(vec![
        "git".into(),
        "-C".into(),
        "/srv/it's".into(),
        "rev-parse".into(),
    ]);
    request.env = vec![("GIT_TERMINAL_PROMPT".into(), "0".into())];
    request.env_remove = vec!["GIT_DIR".into(), "GIT_CONFIG*".into()];
    let out = r.hosts.run(&r.web, request).await.unwrap();
    assert_eq!(out.stdout, b"/srv/api\n");
    assert_eq!(out.code, Some(0));
    let commands = r.conn.commands.lock().unwrap().clone();
    assert_eq!(
        commands.last().unwrap(),
        r#"sh -c 'exec "$@" 2>/dev/null' sh 'env' '-u' 'GIT_DIR' '-u' 'GIT_CONFIG' 'GIT_TERMINAL_PROMPT=0' 'git' '-C' '/srv/it'"'"'s' 'rev-parse'"#
    );
}

#[tokio::test]
async fn a_live_only_request_never_logs_in_and_uses_an_open_connection() {
    let r = rig();
    r.reply("remote", Reply::Out("git@github.com:o/r.git\n", 0));
    let live_only = || {
        let mut request = ExecRequest::new(vec!["remote".into()]);
        request.live_only = true;
        request
    };
    assert_eq!(
        r.hosts.run(&r.web, live_only()).await,
        Err(ExecError::Unreachable("not connected".into()))
    );
    assert_eq!(r.connector.logins.load(Ordering::SeqCst), 0);
    // Once something else opened the connection, the request runs over it.
    r.hosts
        .run(&r.web, ExecRequest::new(vec!["remote".into()]))
        .await
        .unwrap();
    let out = r.hosts.run(&r.web, live_only()).await.unwrap();
    assert_eq!(out.stdout, b"git@github.com:o/r.git\n");
    assert_eq!(r.connector.logins.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn output_is_capped_a_lost_link_reported_and_a_hang_times_out() {
    let r = rig();
    r.reply("big", Reply::Out("0123456789", 0));
    let request = ExecRequest::new(vec!["big".into()]).limited(4, Duration::from_secs(5));
    let out = r.hosts.run(&r.web, request).await.unwrap();
    assert!(out.truncated);
    assert_eq!(out.stdout, b"0123");
    assert_eq!(r.conn.kills.load(Ordering::SeqCst), 1);
    r.reply("lost", Reply::Lost);
    let lost = r
        .hosts
        .run(&r.web, ExecRequest::new(vec!["lost".into()]))
        .await;
    assert!(matches!(lost, Err(ExecError::Unreachable(_))));
    r.reply("hang", Reply::Hang);
    let request = ExecRequest::new(vec!["hang".into()]).limited(10, Duration::from_millis(50));
    assert_eq!(r.hosts.run(&r.web, request).await, Err(ExecError::TimedOut));
    assert_eq!(
        r.conn.kills.load(Ordering::SeqCst),
        2,
        "the channel is ended"
    );
}

#[tokio::test]
async fn a_windows_host_runs_no_commands() {
    let r = rig();
    *r.conn.sftp.home.lock().unwrap() = "/C:/Users/me".to_owned();
    let out = r
        .hosts
        .run(&r.web, ExecRequest::new(vec!["git".into()]))
        .await;
    assert!(matches!(out, Err(ExecError::Spawn(m)) if m.contains("Windows")));
    assert!(r.conn.commands.lock().unwrap().is_empty());
}

struct Tag(&'static str);

impl HostExec for Tag {
    fn run<'a>(
        &'a self,
        _host: &'a HostRef,
        _request: ExecRequest,
    ) -> BoxFuture<'a, Result<ExecOutput, ExecError>> {
        let tag = self.0;
        Box::pin(async move {
            Ok(ExecOutput {
                code: Some(0),
                stdout: tag.as_bytes().to_vec(),
                truncated: false,
            })
        })
    }
}

impl HostFolders for Tag {
    fn family<'a>(&'a self, _host: &'a HostRef) -> BoxFuture<'a, Result<OsFamily, FolderProblem>> {
        let family = if self.0 == "local" {
            OsFamily::Posix
        } else {
            OsFamily::Windows
        };
        Box::pin(async move { Ok(family) })
    }
    fn probe<'a>(
        &'a self,
        _host: &'a HostRef,
        _path: &'a HostPath,
    ) -> BoxFuture<'a, Result<(), FolderProblem>> {
        let tag = self.0;
        Box::pin(async move { Err(FolderProblem::Unreachable(tag.to_owned())) })
    }
    fn home<'a>(&'a self, _host: &'a HostRef) -> BoxFuture<'a, Result<HostPath, FolderProblem>> {
        let tag = self.0;
        Box::pin(async move { Ok(path(OsFamily::Posix, &format!("/{tag}"))) })
    }
    fn list<'a>(
        &'a self,
        _host: &'a HostRef,
        _path: &'a HostPath,
    ) -> BoxFuture<'a, Result<FolderScan, FolderProblem>> {
        let tag = self.0;
        Box::pin(async move {
            Ok(FolderScan {
                folders: vec![SubFolder::named(tag)],
                complete: true,
                links_skipped: 0,
            })
        })
    }
}

#[tokio::test]
async fn the_router_sends_each_host_to_its_adapter() {
    let routed = Routed {
        local: Arc::new(Tag("local")),
        saved: Arc::new(Tag("saved")),
    };
    let web = HostRef::Saved(HostId::parse("web").unwrap());
    let call = |host: HostRef| {
        let routed = &routed;
        async move {
            routed
                .run(&host, ExecRequest::new(vec![]))
                .await
                .unwrap()
                .stdout
        }
    };
    assert_eq!(call(HostRef::Local).await, b"local");
    assert_eq!(call(web.clone()).await, b"saved");
    assert_eq!(routed.family(&HostRef::Local).await, Ok(OsFamily::Posix));
    assert_eq!(routed.family(&web).await, Ok(OsFamily::Windows));
    let p = path(OsFamily::Posix, "/a");
    assert_eq!(
        routed.probe(&web, &p).await,
        Err(FolderProblem::Unreachable("saved".into()))
    );
    assert_eq!(routed.home(&web).await, Ok(path(OsFamily::Posix, "/saved")));
    assert_eq!(
        routed.home(&HostRef::Local).await,
        Ok(path(OsFamily::Posix, "/local"))
    );
    assert_eq!(
        routed.list(&web, &p).await.unwrap().folders[0].name,
        "saved"
    );
    assert_eq!(
        routed.list(&HostRef::Local, &p).await.unwrap().folders[0].name,
        "local"
    );
}

impl Rig {
    fn entries(&self, dir: &str, entries: &[(&str, EntryKind)]) {
        self.dir(dir);
        self.conn.sftp.entries.lock().unwrap().insert(
            dir.to_owned(),
            entries.iter().map(|(n, k)| ((*n).to_owned(), *k)).collect(),
        );
    }
}

#[tokio::test]
async fn a_remote_listing_keeps_folders_and_links_that_lead_to_folders() {
    let r = rig();
    r.entries(
        "/srv",
        &[
            ("app", EntryKind::Dir),
            ("notes.txt", EntryKind::File),
            ("sock", EntryKind::Other),
            ("to-dir", EntryKind::Link),
            ("to-file", EntryKind::Link),
            ("broken", EntryKind::Link),
            ("caf\u{fffd}", EntryKind::Dir),
            ("a'b\\c", EntryKind::Dir),
        ],
    );
    r.dir("/srv/to-dir");
    r.conn
        .sftp
        .stats
        .lock()
        .unwrap()
        .insert("/srv/to-file".into(), Ok(EntryKind::File));
    let scan = r
        .hosts
        .list(&r.web, &path(OsFamily::Posix, "/srv"))
        .await
        .unwrap();
    assert!(scan.complete);
    let mut got: Vec<_> = scan
        .folders
        .iter()
        .map(|f| (f.name.as_str(), f.exact_name, f.link))
        .collect();
    got.sort_unstable();
    assert_eq!(
        got,
        [
            ("a'b\\c", true, false),
            ("app", true, false),
            ("caf\u{fffd}", false, false),
            ("to-dir", true, true),
        ]
    );
    // The listing is SFTP only: the one command asks who the account is,
    // and no name reached a shell.
    assert_eq!(*r.conn.commands.lock().unwrap(), ["sh -c 'id -u && id -G'"]);
}

#[tokio::test]
async fn a_remote_listing_follows_at_most_its_share_of_links() {
    let r = rig();
    let names: Vec<String> = (0..MAX_LINKS + 3).map(|i| format!("l{i}")).collect();
    let entries: Vec<(&str, EntryKind)> = names
        .iter()
        .map(|n| (n.as_str(), EntryKind::Link))
        .collect();
    r.entries("/", &entries);
    for n in &names {
        r.dir(&format!("/{n}"));
    }
    let scan = r
        .hosts
        .list(&r.web, &path(OsFamily::Posix, "/"))
        .await
        .unwrap();
    // The listing itself is whole; the links past the share are counted.
    assert!(scan.complete);
    assert_eq!(scan.links_skipped, 3);
    assert_eq!(scan.folders.len(), MAX_LINKS);
    // One stat for the folder itself, one per followed link.
    assert_eq!(r.conn.sftp.stat_calls.lock().unwrap().len(), MAX_LINKS + 1);
}

#[tokio::test]
async fn a_remote_listing_reports_each_failure_with_its_cause() {
    let r = rig();
    let at = |t: &str| path(OsFamily::Posix, t);
    assert_eq!(
        r.hosts.list(&r.web, &at("/nope")).await,
        Err(FolderProblem::Missing)
    );
    r.conn
        .sftp
        .stats
        .lock()
        .unwrap()
        .insert("/f".into(), Ok(EntryKind::File));
    assert_eq!(
        r.hosts.list(&r.web, &at("/f")).await,
        Err(FolderProblem::NotADirectory)
    );
    r.dir("/root");
    r.conn
        .sftp
        .lists
        .lock()
        .unwrap()
        .insert("/root".into(), "Permission denied");
    assert!(matches!(
        r.hosts.list(&r.web, &at("/root")).await,
        Err(FolderProblem::Unreadable(m)) if m.contains("Permission denied")
    ));
    // Too big to list is still a folder: empty and incomplete.
    r.dir("/huge");
    r.conn
        .sftp
        .lists
        .lock()
        .unwrap()
        .insert("/huge".into(), "too many");
    assert_eq!(
        r.hosts.list(&r.web, &at("/huge")).await,
        Ok(FolderScan::default())
    );
    let gone = rig_with(true);
    assert!(matches!(
        gone.hosts.list(&gone.web, &at("/")).await,
        Err(FolderProblem::Unreachable(_))
    ));
    assert!(matches!(
        gone.hosts.home(&gone.web).await,
        Err(FolderProblem::Unreachable(_))
    ));
}

#[tokio::test]
async fn a_remote_home_is_the_login_folder_in_the_host_s_own_form() {
    let r = rig();
    assert_eq!(
        r.hosts.home(&r.web).await,
        Ok(path(OsFamily::Posix, "/home/ops"))
    );
    let w = rig();
    *w.conn.sftp.home.lock().unwrap() = "/C:/Users/me".to_owned();
    assert_eq!(
        w.hosts.home(&w.web).await,
        Ok(path(OsFamily::Windows, r"C:\Users\me"))
    );
    w.entries("/C:/Users", &[("me", EntryKind::Dir)]);
    let scan = w
        .hosts
        .list(&w.web, &path(OsFamily::Windows, r"C:\Users"))
        .await
        .unwrap();
    assert_eq!(scan.folders, [SubFolder::named("me")]);
    w.entries("/C:/", &[("Work", EntryKind::Dir)]);
    let scan = w
        .hosts
        .list(&w.web, &path(OsFamily::Windows, r"C:\"))
        .await
        .unwrap();
    assert_eq!(scan.folders, [SubFolder::named("Work")]);
}

#[derive(Default)]
struct MemoryHosts(StdMutex<Option<Inventory>>);

impl HostStore for MemoryHosts {
    fn load(&self) -> BoxFuture<'_, Result<(Inventory, crate::ports::StoreVersion), StoreError>> {
        let inventory = self.0.lock().unwrap().clone().unwrap_or_default();
        Box::pin(async move { Ok((inventory, crate::ports::StoreVersion(None))) })
    }
    fn save<'a>(
        &'a self,
        inventory: &'a Inventory,
        _read: crate::ports::StoreVersion,
    ) -> BoxFuture<'a, Result<crate::ports::StoreVersion, StoreError>> {
        Box::pin(async move {
            *self.0.lock().unwrap() = Some(inventory.clone());
            Ok(crate::ports::StoreVersion(None))
        })
    }
    fn new_id(&self) -> String {
        "x".to_owned()
    }
}

#[derive(Default)]
struct MemoryProjects(AtomicUsize);

impl ProjectStore for MemoryProjects {
    fn load(&self) -> BoxFuture<'_, Result<ProjectList, StoreError>> {
        Box::pin(async { Ok(ProjectList::default()) })
    }
    fn save<'a>(&'a self, _p: &'a ProjectList) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async { Ok(()) })
    }
    fn new_id(&self) -> String {
        format!("p{}", self.0.fetch_add(1, Ordering::SeqCst))
    }
}

#[tokio::test]
async fn a_project_is_added_on_a_saved_host_end_to_end() {
    let r = rig();
    r.dir("/srv/api");
    r.reply("cd --", Reply::Out("/srv/api\n", 0));
    r.reply("rev-parse", Reply::Out("/srv/api\n", 0));
    r.reply("symbolic-ref", Reply::Out("main\n", 0));
    let book = Arc::new(
        HostBook::open(Arc::new(MemoryHosts::default()))
            .await
            .unwrap(),
    );
    let host = Host::new(
        HostId::parse("web").unwrap(),
        Label::parse("web").unwrap(),
        HostName::parse("web.internal").unwrap(),
    );
    book.edit(|i| i.put_host(host)).await.unwrap();
    let ssh = Arc::new(r.hosts);
    let projects = Projects::open(
        Arc::new(MemoryProjects::default()),
        Arc::clone(&ssh) as Arc<dyn HostFolders>,
        ssh as Arc<dyn HostExec>,
        book,
        None,
    )
    .await
    .unwrap();
    let added = projects
        .add(r.web.clone(), "/srv/api/", None, ProjectOrigin::Manual)
        .await
        .unwrap();
    assert_eq!(added.project.path.as_str(), "/srv/api");
    assert_eq!(added.project.name.as_str(), "api");
    let git = added.git.unwrap();
    assert_eq!(git.root.as_str(), "/srv/api");
    assert_eq!(git.branch.as_deref(), Some("main"));
    assert!(git.confirmed);
    // A missing folder on the host is a path error and adds nothing.
    let err = projects
        .add(r.web.clone(), "/srv/gone", None, ProjectOrigin::Manual)
        .await
        .unwrap_err();
    assert_eq!(err.field(), Some("path"));
    assert_eq!(projects.list().await.len(), 1);
    assert_eq!(r.connector.logins.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn a_stalled_login_ends_every_call_at_its_deadline() {
    let r = rig();
    r.logins.stall.store(true, Ordering::SeqCst);
    let request = ExecRequest::new(vec!["true".into()]).limited(10, Duration::from_secs(3));
    assert_eq!(r.hosts.run(&r.web, request).await, Err(ExecError::TimedOut));
    let p = path(OsFamily::Posix, "/srv/api");
    assert_eq!(
        r.hosts.probe(&r.web, &p).await,
        Err(FolderProblem::TimedOut)
    );
    assert_eq!(r.hosts.family(&r.web).await, Err(FolderProblem::TimedOut));
}

#[tokio::test(start_paused = true)]
async fn stalled_os_discovery_ends_at_the_deadline() {
    let r = rig();
    r.conn.sftp.stall_canonicalize.store(true, Ordering::SeqCst);
    let request = ExecRequest::new(vec!["true".into()]).limited(10, Duration::from_secs(3));
    let started = Instant::now();
    assert_eq!(r.hosts.run(&r.web, request).await, Err(ExecError::TimedOut));
    assert_eq!(started.elapsed(), Duration::from_secs(3));
    assert_eq!(r.hosts.family(&r.web).await, Err(FolderProblem::TimedOut));
}

#[tokio::test(start_paused = true)]
async fn a_channel_that_never_opens_ends_at_the_deadline() {
    let r = rig();
    r.conn.set_mode(OpenMode::Stall);
    let request = ExecRequest::new(vec!["hangopen".into()]).limited(10, Duration::from_secs(3));
    let started = Instant::now();
    assert_eq!(r.hosts.run(&r.web, request).await, Err(ExecError::TimedOut));
    assert_eq!(
        started.elapsed(),
        Duration::from_secs(3),
        "the whole request, not a part"
    );
    // A folder check whose enter-check channel never opens ends too.
    r.dir("/srv/api");
    r.conn.set_mode(OpenMode::Stall);
    assert_eq!(
        r.hosts
            .probe(&r.web, &path(OsFamily::Posix, "/srv/api"))
            .await,
        Err(FolderProblem::TimedOut)
    );
}

#[tokio::test(start_paused = true)]
async fn an_add_whose_git_never_answers_still_ends_saved_with_no_git() {
    let r = rig();
    r.dir("/srv/api");
    // The folder check passes; both git calls then stall at the channel.
    r.reply("cd --", Reply::Out("/srv/api\n", 0));
    // The cd check's channel opens; the two git channels never do.
    r.conn.normal_opens.store(1, Ordering::SeqCst);
    r.conn.set_mode(OpenMode::Stall);
    let book = Arc::new(
        HostBook::open(Arc::new(MemoryHosts::default()))
            .await
            .unwrap(),
    );
    let host = Host::new(
        HostId::parse("web").unwrap(),
        Label::parse("web").unwrap(),
        HostName::parse("web.internal").unwrap(),
    );
    book.edit(|i| i.put_host(host)).await.unwrap();
    let ssh = Arc::new(r.hosts);
    let projects = Projects::open(
        Arc::new(MemoryProjects::default()),
        Arc::clone(&ssh) as Arc<dyn HostFolders>,
        ssh as Arc<dyn HostExec>,
        book,
        None,
    )
    .await
    .unwrap();
    let started = Instant::now();
    let added = projects
        .add(r.web.clone(), "/srv/api", None, ProjectOrigin::Manual)
        .await
        .unwrap();
    assert_eq!(added.git, None);
    assert!(
        started.elapsed() <= Duration::from_secs(11),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(projects.list().await.len(), 1, "the project is saved");
}

#[tokio::test(start_paused = true)]
async fn a_channel_confirmed_after_the_ceiling_is_closed_without_a_command() {
    let r = rig();
    r.reply("late", Reply::Out("x", 0));
    r.conn.set_mode(OpenMode::Late(Duration::from_secs(90)));
    let request = ExecRequest::new(vec!["late".into()]).limited(10, Duration::from_secs(3));
    assert_eq!(r.hosts.run(&r.web, request).await, Err(ExecError::TimedOut));
    let slots = r.slots();
    // The caller is gone and the open is outstanding, holding its slot.
    assert_eq!(slots.available_permits(), OPENS_PER_HOST - 1);
    // Well past a minute: the open is not dropped and the slot not recycled.
    tokio::time::sleep(Duration::from_secs(70)).await;
    assert_eq!(slots.available_permits(), OPENS_PER_HOST - 1);
    assert_eq!(r.conn.closed_channels.load(Ordering::SeqCst), 0);
    tokio::time::sleep(Duration::from_secs(25)).await;
    // The channel arrived at 90 s: closed, no command ever sent, slot freed.
    assert_eq!(r.conn.closed_channels.load(Ordering::SeqCst), 1);
    assert!(
        r.conn.commands.lock().unwrap().is_empty(),
        "no command was dispatched"
    );
    assert_eq!(r.conn.kills.load(Ordering::SeqCst), 0);
    assert_eq!(slots.available_permits(), OPENS_PER_HOST);
}

#[tokio::test(start_paused = true)]
async fn a_channel_that_arrives_while_the_caller_waits_gets_its_command() {
    let r = rig();
    r.reply("soon", Reply::Out("ok\n", 0));
    r.conn.set_mode(OpenMode::Late(Duration::from_secs(1)));
    let request = ExecRequest::new(vec!["soon".into()]).limited(10, Duration::from_secs(3));
    let out = r.hosts.run(&r.web, request).await.unwrap();
    assert_eq!(out.stdout, b"ok\n");
    assert_eq!(r.conn.commands.lock().unwrap().len(), 1);
    assert_eq!(r.conn.closed_channels.load(Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn a_dead_peer_cannot_grow_the_open_tasks_past_the_cap() {
    let r = rig();
    r.conn.set_mode(OpenMode::Stall);
    let slots = r.slots();
    for _ in 0..OPENS_PER_HOST {
        let request = ExecRequest::new(vec!["dead".into()]).limited(10, Duration::from_secs(1));
        assert_eq!(r.hosts.run(&r.web, request).await, Err(ExecError::TimedOut));
    }
    assert_eq!(slots.available_permits(), 0);
    assert_eq!(r.conn.sessions.load(Ordering::SeqCst), OPENS_PER_HOST);
    // A fifth fails at once: no waiting, no new open.
    let started = Instant::now();
    let request = ExecRequest::new(vec!["dead".into()]).limited(10, Duration::from_secs(1));
    let out = r.hosts.run(&r.web, request).await;
    assert!(matches!(out, Err(ExecError::Unreachable(m)) if m.contains("too many")));
    assert_eq!(started.elapsed(), Duration::ZERO);
    assert_eq!(r.conn.sessions.load(Ordering::SeqCst), OPENS_PER_HOST);
    // Minutes later the tasks are still the same four: nothing recycles them.
    tokio::time::sleep(Duration::from_secs(600)).await;
    assert_eq!(slots.available_permits(), 0);
    assert_eq!(r.conn.sessions.load(Ordering::SeqCst), OPENS_PER_HOST);
    // Another host has slots of its own.
    assert_eq!(
        r.hosts
            .slots(&HostId::parse("db").unwrap(), &r.dyn_conn())
            .available_permits(),
        OPENS_PER_HOST
    );
}

#[tokio::test(start_paused = true)]
async fn a_command_still_being_queued_when_the_caller_leaves_is_not_sent() {
    let r = rig();
    r.reply("queued", Reply::Out("x", 0));
    // The channel confirms at once; queueing the command never finishes.
    r.conn.dispatch_pending.store(true, Ordering::SeqCst);
    let request = ExecRequest::new(vec!["queued".into()]).limited(10, Duration::from_secs(3));
    assert_eq!(r.hosts.run(&r.web, request).await, Err(ExecError::TimedOut));
    // Let the task see the caller gone.
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert!(
        r.conn.commands.lock().unwrap().is_empty(),
        "no command was enqueued"
    );
    assert_eq!(
        r.conn.closed_channels.load(Ordering::SeqCst),
        1,
        "the channel was closed"
    );
    assert_eq!(r.slots().available_permits(), OPENS_PER_HOST);
}

#[tokio::test(start_paused = true)]
async fn a_new_connection_for_the_host_gets_fresh_open_slots() {
    let r = rig();
    r.conn.set_mode(OpenMode::Stall);
    let old = r.slots();
    for _ in 0..OPENS_PER_HOST {
        let request = ExecRequest::new(vec!["dead".into()]).limited(10, Duration::from_secs(1));
        assert_eq!(r.hosts.run(&r.web, request).await, Err(ExecError::TimedOut));
    }
    assert_eq!(old.available_permits(), 0);
    // The host is repointed: the old connection ends, the pool logs in again
    // and hands out a different one.
    let fresh = Arc::new(FakeConn::default());
    *fresh.sftp.home.lock().unwrap() = "/home/ops".to_owned();
    fresh.reply_with("hello", Reply::Out("hi\n", 0));
    r.conn.ended.store(true, Ordering::SeqCst);
    *r.connector.conn.lock().unwrap() = Arc::clone(&fresh);
    let request = ExecRequest::new(vec!["hello".into()]).limited(10, Duration::from_secs(5));
    let out = r.hosts.run(&r.web, request).await.unwrap();
    assert_eq!(out.stdout, b"hi\n");
    assert_eq!(r.connector.logins.load(Ordering::SeqCst), 2);
    // The old set stays exhausted by its own pending opens; the new one is whole.
    assert_eq!(old.available_permits(), 0);
    let new = r.hosts.slots(
        &HostId::parse("web").unwrap(),
        &(Arc::clone(&fresh) as Arc<dyn SshConnection>),
    );
    assert!(!Arc::ptr_eq(&old, &new));
    assert_eq!(new.available_permits(), OPENS_PER_HOST);
}

#[tokio::test(start_paused = true)]
async fn the_old_connection_keeps_its_exhausted_set_after_a_new_one_appears() {
    let r = rig();
    r.conn.set_mode(OpenMode::Stall);
    let a = r.slots();
    for _ in 0..OPENS_PER_HOST {
        let request = ExecRequest::new(vec!["dead".into()]).limited(10, Duration::from_secs(1));
        assert_eq!(r.hosts.run(&r.web, request).await, Err(ExecError::TimedOut));
    }
    assert_eq!(a.available_permits(), 0);
    // A second connection for the same host id appears and is used.
    let fresh = Arc::new(FakeConn::default());
    let id = HostId::parse("web").unwrap();
    let b = r
        .hosts
        .slots(&id, &(Arc::clone(&fresh) as Arc<dyn SshConnection>));
    assert_eq!(b.available_permits(), OPENS_PER_HOST);
    // A request still on the first one looks its set up again: the same
    // semaphore, still exhausted, not four fresh permits.
    let again = r.slots();
    assert!(Arc::ptr_eq(&a, &again));
    assert_eq!(again.available_permits(), 0);
    assert!(!Arc::ptr_eq(&a, &b));
    // And B's set is still B's.
    let b_again = r
        .hosts
        .slots(&id, &(Arc::clone(&fresh) as Arc<dyn SshConnection>));
    assert!(Arc::ptr_eq(&b, &b_again));
}

#[tokio::test]
async fn sets_of_dead_connections_are_dropped_on_lookup() {
    let r = rig();
    let id = HostId::parse("web").unwrap();
    let _first = r.slots();
    for _ in 0..3 {
        let gone = Arc::new(FakeConn::default());
        let _ = r
            .hosts
            .slots(&id, &(Arc::clone(&gone) as Arc<dyn SshConnection>));
        // `gone` drops here: its weak entry is dead.
    }
    let _ = r.slots();
    let opens = r.hosts.opens.lock().unwrap();
    assert_eq!(
        opens.get(&id).unwrap().len(),
        1,
        "only the live connection's set"
    );
}

/// Host `web` whose identity `deploy` (user `deploy`) sits in an unlocked
/// vault, reached through the book's logins as the desktop wires them.
struct BookRig {
    hosts: SshHosts,
    vault: Arc<Vault>,
    conn: Arc<FakeConn>,
    connector: Arc<FakeSsh>,
    web: HostRef,
}

async fn book_rig() -> BookRig {
    use crate::vault::IdentityInput;
    use crate::vault::tests::{secret, vault};
    let (_, vault) = vault();
    vault.create(secret("correct horse")).await.unwrap();
    let identity = vault
        .save_identity(IdentityInput {
            name: "deploy".into(),
            user: Some("deploy".into()),
            password: Some(secret("pw")),
            ..IdentityInput::default()
        })
        .await
        .unwrap();
    let book = Arc::new(
        HostBook::open(Arc::new(MemoryHosts::default()))
            .await
            .unwrap(),
    );
    let mut host = Host::new(
        HostId::parse("web").unwrap(),
        Label::parse("web").unwrap(),
        HostName::parse("web.internal").unwrap(),
    );
    host.settings.identity = Some(tauminus_domain::IdentityId::parse(&identity).unwrap());
    book.edit(|i| i.put_host(host)).await.unwrap();
    let conn = Arc::new(FakeConn::default());
    let connector = Arc::new(FakeSsh {
        conn: StdMutex::new(Arc::clone(&conn)),
        logins: AtomicUsize::new(0),
        asks: std::sync::atomic::AtomicBool::default(),
    });
    let connections = Arc::new(Connections::new(
        Arc::clone(&connector) as Arc<dyn SshConnector>
    ));
    let logins = Arc::new(BookLogins {
        book,
        vault: Arc::clone(&vault),
        local_user: Some(UserName::parse("me").unwrap()),
    });
    BookRig {
        hosts: SshHosts::new(logins, connections),
        vault,
        conn,
        connector,
        web: HostRef::Saved(HostId::parse("web").unwrap()),
    }
}

fn live_only(word: &str) -> ExecRequest {
    let mut request = ExecRequest::new(vec![word.into()]);
    request.live_only = true;
    request
}

/// Tree rows ask for their forge mark in the background, every minute
/// while a host is not connected. That must not keep the vault open.
#[tokio::test(start_paused = true)]
async fn live_only_lookups_leave_the_vault_to_lock_when_idle() {
    let r = book_rig().await;
    // 4 rows' re-asks over 40 minutes, every 10; the vault locks after 15.
    for _ in 0..4 {
        tokio::time::advance(Duration::from_mins(10)).await;
        assert_eq!(
            r.hosts.run(&r.web, live_only("remote")).await,
            Err(ExecError::Unreachable("not connected".into()))
        );
    }
    assert!(
        !r.vault.status().await.unlocked,
        "the vault stayed open after 40 idle minutes"
    );
    assert_eq!(r.connector.logins.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_live_only_lookup_finds_an_identity_login_while_the_vault_is_locked() {
    let r = book_rig().await;
    r.conn
        .reply_with("remote", Reply::Out("git@github.com:o/r.git\n", 0));
    // A shell or another feature logged in as the identity's user.
    r.hosts
        .run(&r.web, ExecRequest::new(vec!["remote".into()]))
        .await
        .unwrap();
    r.vault.lock().await;
    let out = r.hosts.run(&r.web, live_only("remote")).await.unwrap();
    assert_eq!(out.stdout, b"git@github.com:o/r.git\n");
    assert_eq!(r.connector.logins.load(Ordering::SeqCst), 1);
    assert!(!r.vault.status().await.unlocked);
}

/// How fish reads a line of words: inside single quotes `\\` and `\'` are
/// escapes, outside them a backslash escapes the next character. Only what
/// `sh_quote` writes is modelled; `None` when the quotes do not close.
fn fish_words(line: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut chars = line.chars();
    let mut quoted = false;
    let mut started = false;
    while let Some(c) = chars.next() {
        match (quoted, c) {
            (true, '\\') => match chars.next()? {
                e @ ('\\' | '\'') => word.push(e),
                other => {
                    word.push('\\');
                    word.push(other);
                }
            },
            (true, '\'') => quoted = false,
            (true, c) => word.push(c),
            (false, '\'') => {
                quoted = true;
                started = true;
            }
            (false, '\\') => {
                word.push(chars.next()?);
                started = true;
            }
            (false, '"') => {
                started = true;
                double_quoted(&mut chars, &mut word)?;
            }
            (false, ' ') => {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            // A `;` or anything else bare would be shell syntax.
            (false, _) => return None,
        }
    }
    if quoted {
        return None;
    }
    if started {
        words.push(word);
    }
    Some(words)
}

/// How a POSIX shell reads the same: nothing is special inside single quotes.
fn posix_words(line: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut chars = line.chars();
    let mut started = false;
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                started = true;
                loop {
                    match chars.next()? {
                        '\'' => break,
                        c => word.push(c),
                    }
                }
            }
            '\\' => {
                word.push(chars.next()?);
                started = true;
            }
            '"' => {
                started = true;
                double_quoted(&mut chars, &mut word)?;
            }
            ' ' => {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            _ => return None,
        }
    }
    if started {
        words.push(word);
    }
    Some(words)
}

/// The inside of a double-quoted run as `sh_quote` writes it: quote
/// characters only. Anything a shell expands there (`$`, a backquote, a
/// backslash) is `None`, as `sh_quote` never writes it.
fn double_quoted(chars: &mut std::str::Chars<'_>, word: &mut String) -> Option<()> {
    loop {
        match chars.next()? {
            '"' => return Some(()),
            '$' | '`' | '\\' => return None,
            c => word.push(c),
        }
    }
}

/// PowerShell's single quotes: `'` and U+2018 to U+201B.
fn pwsh_single(c: char) -> bool {
    matches!(c, '\'' | '\u{2018}'..='\u{201B}')
}

/// PowerShell's double quotes: `"` and U+201C to U+201E.
fn pwsh_double(c: char) -> bool {
    matches!(c, '"' | '\u{201C}'..='\u{201E}')
}

/// How PowerShell reads a line of words in argument mode, for what
/// `sh_quote` writes: any of its single quotes opens and closes a literal
/// run (a doubled one inside is an escaped quote), any of its double quotes
/// a run where a backquote or `$` would expand, and a bare backslash or `!`
/// is a plain character. Anything else bare (`;`, `|`, `&`, a letter) is
/// `None`: it could start a statement.
fn pwsh_words(line: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut chars = line.chars().peekable();
    let mut started = false;
    while let Some(c) = chars.next() {
        if pwsh_single(c) {
            started = true;
            loop {
                let c = chars.next()?;
                if pwsh_single(c) {
                    if chars.peek().copied().is_some_and(pwsh_single) {
                        return None;
                    }
                    break;
                }
                word.push(c);
            }
        } else if pwsh_double(c) {
            started = true;
            loop {
                let c = chars.next()?;
                if pwsh_double(c) {
                    break;
                }
                if c == '`' || c == '$' {
                    return None;
                }
                word.push(c);
            }
        } else if c == '\\' || c == '!' {
            word.push(c);
            started = true;
        } else if c == ' ' {
            if started {
                words.push(std::mem::take(&mut word));
                started = false;
            }
        } else {
            return None;
        }
    }
    if started {
        words.push(word);
    }
    Some(words)
}

const HOSTILE: &[&str] = &[
    "/srv/plain",
    "/srv/with space",
    "/srv/it's",
    "/srv/ends\\",
    "/srv/a\\'; touch /tmp/pwned #",
    "/srv/x\\\\'y",
    "/srv/$(id)`id`$HOME",
    "/srv/glob*?[a]{b,c}",
    "/srv/semi;amp&pipe|lt<gt>",
    "/srv/\"double\"",
    "/srv/bang!hist",
    "/srv/!!",
    "/srv/caf\u{e9}",
    "/tmp/x';Remove-Item ~ -r;'",
    "/tmp/x\u{2019};whoami;\u{2018}",
    "/tmp/\u{201B}\u{201A}\u{201C}\u{201D}\u{201E}$x`whoami`",
    "/srv/a'\\!'b",
    "''",
    "",
];

#[test]
fn a_quoted_word_reads_back_the_same_in_posix_shells_and_fish() {
    for text in HOSTILE {
        let quoted = sh_quote(text);
        let line = format!("{quoted} {quoted}");
        let want = vec![(*text).to_owned(), (*text).to_owned()];
        assert_eq!(posix_words(&line), Some(want.clone()), "sh: {text:?}");
        assert_eq!(fish_words(&line), Some(want), "fish: {text:?}");
    }
}

/// PowerShell, as some hosts' login shell, reads each word as one word and
/// runs nothing. It keeps the backslash of `\\` and `\!`, so those words
/// arrive changed.
#[test]
fn powershell_reads_each_quoted_word_as_one_word() {
    for text in HOSTILE {
        let quoted = sh_quote(text);
        let line = format!("{quoted} {quoted}");
        let seen = text.replace('\\', "\\\\").replace('!', "\\!");
        assert_eq!(
            pwsh_words(&line),
            Some(vec![seen.clone(), seen]),
            "pwsh: {text:?} as {quoted}"
        );
    }
}

#[test]
fn a_backslash_or_bang_never_sits_inside_quotes_where_fish_or_tcsh_would_read_it() {
    for text in HOSTILE {
        let quoted = sh_quote(text);
        let mut inside: Option<char> = None;
        for c in quoted.chars() {
            match (inside, c) {
                (None, '\'' | '"') => inside = Some(c),
                (Some(q), c) if c == q => inside = None,
                (Some(_), '\\' | '!') => panic!("{quoted}"),
                _ => {}
            }
        }
        assert_eq!(inside, None, "{quoted}");
    }
}

/// Every shell installed here prints each hostile word back unchanged.
/// Shells that are not installed are skipped; sh is always there on POSIX.
#[cfg(unix)]
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "a plain test thread, not a runtime worker: blocking stalls nothing"
)]
fn installed_shells_read_each_quoted_word_back() {
    let shells = ["sh", "dash", "bash", "zsh", "ksh", "fish", "tcsh", "csh"];
    let mut ran = 0;
    for shell in shells {
        for text in HOSTILE {
            let line = format!("printf '%s' {}", sh_quote(text));
            let Ok(out) = std::process::Command::new(shell)
                .arg("-c")
                .arg(&line)
                .env_remove("ENV")
                .output()
            else {
                break;
            };
            ran += 1;
            assert_eq!(
                String::from_utf8_lossy(&out.stdout),
                *text,
                "{shell}: {line}"
            );
        }
    }
    assert!(ran >= HOSTILE.len(), "no shell ran");
}

#[tokio::test]
async fn a_command_word_with_a_control_character_is_refused_before_it_is_sent() {
    let r = rig();
    let run = r
        .hosts
        .run(&r.web, ExecRequest::new(vec!["echo".into(), "a\nb".into()]))
        .await;
    assert!(matches!(run, Err(ExecError::Spawn(m)) if m.contains("control")));
    assert!(r.conn.commands.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_path_ending_in_a_backslash_stays_one_word_in_the_enter_check() {
    let r = rig();
    r.dir("/srv/a\\");
    r.reply("cd --", Reply::Out("", 0));
    r.hosts
        .probe(&r.web, &path(OsFamily::Posix, "/srv/a\\"))
        .await
        .unwrap();
    let commands = r.conn.commands.lock().unwrap().clone();
    assert_eq!(
        commands[0],
        r#"sh -c 'cd -- "$1" && test -r . && pwd' sh '/srv/a'\\"#
    );
}

/// Answers every password question, and counts them.
#[derive(Default)]
struct Answers(AtomicUsize);

impl Prompter for Answers {
    fn ask(&self, _prompt: Prompt) -> BoxFuture<'_, Answer> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Answer::Secret(crate::ports::Secret::new("pw".to_owned())) })
    }
}

#[tokio::test(start_paused = true)]
async fn a_host_that_asks_is_refused_quietly_until_connect_answers() {
    let r = rig();
    r.connector.asks.store(true, Ordering::SeqCst);
    r.entries("/srv", &[("app", EntryKind::Dir)]);
    let srv = path(OsFamily::Posix, "/srv");
    assert!(matches!(
        r.hosts.list(&r.web, &srv).await,
        Err(FolderProblem::Unreachable(_))
    ));
    assert_eq!(r.connector.logins.load(Ordering::SeqCst), 1);
    // A browse or check soon after does not log in again.
    assert!(r.hosts.list(&r.web, &srv).await.is_err());
    assert!(r.hosts.check(&r.web, &srv).await.is_err());
    assert_eq!(r.connector.logins.load(Ordering::SeqCst), 1);

    let answers = Arc::new(Answers::default());
    r.hosts
        .connect(&r.web, Arc::clone(&answers) as Arc<dyn Prompter>)
        .await
        .unwrap();
    assert_eq!(
        answers.0.load(Ordering::SeqCst),
        1,
        "the password was asked"
    );
    let scan = r.hosts.list(&r.web, &srv).await.unwrap();
    assert_eq!(scan.folders.len(), 1);
    // The held connection is used; nobody logs in again.
    assert_eq!(r.connector.logins.load(Ordering::SeqCst), 2);
}

#[tokio::test(start_paused = true)]
async fn a_refused_login_is_tried_again_after_the_pause() {
    let r = rig();
    r.connector.asks.store(true, Ordering::SeqCst);
    let srv = path(OsFamily::Posix, "/srv");
    assert!(r.hosts.list(&r.web, &srv).await.is_err());
    tokio::time::advance(RETRY_AFTER + Duration::from_secs(1)).await;
    r.connector.asks.store(false, Ordering::SeqCst);
    r.dir("/srv");
    assert!(r.hosts.list(&r.web, &srv).await.is_ok());
    assert_eq!(r.connector.logins.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_declined_connect_says_so() {
    let r = rig();
    r.connector.asks.store(true, Ordering::SeqCst);
    let failed = r.hosts.connect(&r.web, Arc::new(NoPrompts)).await;
    assert!(matches!(
        failed,
        Err(HostLoginError::Connect(ConnectError::Cancelled))
    ));
    let gone = rig_with(true)
        .hosts
        .connect(&r.web, Arc::new(NoPrompts))
        .await;
    assert!(matches!(gone, Err(HostLoginError::Login(_))));
    // This computer needs no login.
    assert!(
        r.hosts
            .connect(&HostRef::Local, Arc::new(NoPrompts))
            .await
            .is_ok()
    );
}

#[tokio::test(start_paused = true)]
async fn a_connection_is_held_while_used_and_let_go_when_idle() {
    let r = rig();
    r.dir("/srv");
    let srv = path(OsFamily::Posix, "/srv");
    r.hosts.check(&r.web, &srv).await.unwrap();
    let id = HostId::parse("web").unwrap();
    let held = |r: &Rig| r.hosts.held.lock().unwrap().contains_key(&id);
    assert!(held(&r));
    tokio::time::sleep(HOLD_IDLE.saturating_sub(Duration::from_secs(10))).await;
    // A use restarts the idle time.
    r.hosts.check(&r.web, &srv).await.unwrap();
    tokio::time::sleep(HOLD_IDLE.saturating_sub(Duration::from_secs(10))).await;
    assert!(held(&r));
    tokio::time::sleep(Duration::from_secs(20)).await;
    assert!(!held(&r));
}

#[tokio::test]
async fn a_remote_listing_marks_the_folders_the_account_cannot_open() {
    let r = rig();
    r.entries(
        "/srv",
        &[
            ("open", EntryKind::Dir),
            ("root-only", EntryKind::Dir),
            ("team", EntryKind::Dir),
            ("other-team", EntryKind::Dir),
            ("mine", EntryKind::Dir),
            ("no-mode", EntryKind::Dir),
            ("to-root-only", EntryKind::Link),
        ],
    );
    let perms = [
        ("/srv/open", (0o755, 0, 0)),
        ("/srv/root-only", (0o700, 0, 0)),
        ("/srv/team", (0o750, 0, 50)),
        ("/srv/other-team", (0o750, 0, 60)),
        ("/srv/mine", (0o700, 1000, 1000)),
        ("/srv/to-root-only", (0o700, 0, 0)),
    ];
    for (p, m) in perms {
        r.conn.sftp.perms.lock().unwrap().insert(p.to_owned(), m);
    }
    r.dir("/srv/to-root-only");
    r.reply("id -u", Reply::Out("1000\n1000 50\n", 0));
    let scan = r
        .hosts
        .list(&r.web, &path(OsFamily::Posix, "/srv"))
        .await
        .unwrap();
    let mut denied: Vec<_> = scan
        .folders
        .iter()
        .filter(|f| f.denied.is_some())
        .map(|f| f.name.as_str())
        .collect();
    denied.sort_unstable();
    assert_eq!(denied, ["other-team", "root-only", "to-root-only"]);
    // The account is asked once per connection.
    r.hosts
        .list(&r.web, &path(OsFamily::Posix, "/srv"))
        .await
        .unwrap();
    let asked = r
        .conn
        .commands
        .lock()
        .unwrap()
        .iter()
        .filter(|c| c.contains("id -u"))
        .count();
    assert_eq!(asked, 1);
}

/// A connection that lists `/srv/team`, owned by uid 2000 with mode 0700,
/// and answers `id` with `id`.
fn team_conn(id: &'static str) -> Arc<FakeConn> {
    let conn = Arc::new(FakeConn::default());
    *conn.sftp.home.lock().unwrap() = "/home/ops".to_owned();
    let stats = [("/srv", EntryKind::Dir), ("/srv/team", EntryKind::Dir)];
    for (p, kind) in stats {
        conn.sftp
            .stats
            .lock()
            .unwrap()
            .insert(p.to_owned(), Ok(kind));
    }
    conn.sftp
        .entries
        .lock()
        .unwrap()
        .insert("/srv".to_owned(), vec![("team".to_owned(), EntryKind::Dir)]);
    conn.sftp
        .perms
        .lock()
        .unwrap()
        .insert("/srv/team".to_owned(), (0o700, 2000, 2000));
    conn.reply_with("id -u", Reply::Out(id, 0));
    conn
}

#[tokio::test(start_paused = true)]
async fn a_later_login_as_another_account_is_asked_again_after_the_idle_drop() {
    let r = rig();
    let first = team_conn("1000\n1000\n");
    *r.connector.conn.lock().unwrap() = Arc::clone(&first);
    let srv = path(OsFamily::Posix, "/srv");
    let scan = r.hosts.list(&r.web, &srv).await.unwrap();
    assert!(scan.folders[0].denied.is_some(), "uid 1000 cannot open it");
    // The held connection is let go; the next login is uid 2000.
    tokio::time::sleep(HOLD_IDLE + Duration::from_secs(1)).await;
    assert!(r.hosts.held.lock().unwrap().is_empty());
    first.ended.store(true, Ordering::SeqCst);
    let second = team_conn("2000\n2000\n");
    *r.connector.conn.lock().unwrap() = Arc::clone(&second);
    let scan = r.hosts.list(&r.web, &srv).await.unwrap();
    assert_eq!(r.connector.logins.load(Ordering::SeqCst), 2);
    assert_eq!(scan.folders[0].denied, None, "uid 2000 owns it");
    let asked = |c: &FakeConn| {
        c.commands
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.contains("id -u"))
            .count()
    };
    assert_eq!((asked(&first), asked(&second)), (1, 1));
}

#[tokio::test]
async fn a_new_connection_reads_the_os_family_again() {
    let r = rig();
    assert_eq!(r.hosts.family(&r.web).await, Ok(OsFamily::Posix));
    // The host is repointed at a Windows machine.
    let fresh = Arc::new(FakeConn::default());
    *fresh.sftp.home.lock().unwrap() = "/C:/Users/me".to_owned();
    r.conn.ended.store(true, Ordering::SeqCst);
    *r.connector.conn.lock().unwrap() = Arc::clone(&fresh);
    assert_eq!(r.hosts.family(&r.web).await, Ok(OsFamily::Windows));
}

#[tokio::test]
async fn an_account_that_runs_no_commands_sees_no_folder_marked() {
    let r = rig();
    r.entries("/srv", &[("root-only", EntryKind::Dir)]);
    r.conn
        .sftp
        .perms
        .lock()
        .unwrap()
        .insert("/srv/root-only".to_owned(), (0o700, 0, 0));
    // No reply: the channel is lost, as on an SFTP-only account.
    let scan = r
        .hosts
        .list(&r.web, &path(OsFamily::Posix, "/srv"))
        .await
        .unwrap();
    assert_eq!(scan.folders[0].denied, None);
}

#[test]
fn mode_bits_decide_for_owner_group_and_others_and_root_sees_all() {
    let account = Account {
        uid: 1000,
        groups: vec![1000, 50],
    };
    let at = |mode, owner, group| RemoteEntry {
        mode: Some(mode),
        owner: Some(owner),
        group: Some(group),
        ..entry(EntryKind::Dir)
    };
    assert_eq!(denied_by_mode(&at(0o700, 1000, 0), &account), None);
    // Read without search cannot be entered; search without read cannot list.
    assert!(denied_by_mode(&at(0o600, 1000, 0), &account).is_some());
    assert!(denied_by_mode(&at(0o300, 1000, 0), &account).is_some());
    assert_eq!(denied_by_mode(&at(0o050, 0, 50), &account), None);
    // The owner's bits apply to the owner even when others may.
    assert!(denied_by_mode(&at(0o077, 1000, 50), &account).is_some());
    assert_eq!(denied_by_mode(&at(0o005, 0, 0), &account), None);
    assert!(denied_by_mode(&at(0o770, 0, 0), &account).is_some());
    let root = Account {
        uid: 0,
        groups: vec![0],
    };
    assert_eq!(denied_by_mode(&at(0o000, 1, 1), &root), None);
    assert_eq!(denied_by_mode(&entry(EntryKind::Dir), &account), None);
}

#[test]
fn the_account_is_read_from_id_output() {
    assert_eq!(
        parse_account("1000\n1000 4 27\n"),
        Some(Account {
            uid: 1000,
            groups: vec![1000, 4, 27]
        })
    );
    assert_eq!(
        parse_account("0\n"),
        Some(Account {
            uid: 0,
            groups: vec![]
        })
    );
    assert_eq!(parse_account("uid=1000\n"), None);
    assert_eq!(parse_account(""), None);
}

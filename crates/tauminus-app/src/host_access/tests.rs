// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::BTreeMap;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use tauminus_domain::{Forward, Host, HostName, Inventory, Label, ProjectList, ProjectOrigin};
use tokio::sync::{mpsc, watch};

use crate::fakes::login;
use crate::ports::{
    Answer, ConnectError, ControlChannel, Download, ForwardHandle, HostStore, ProjectStore, Prompt,
    Prompter, RemoteEntry, RemoteMetadata, SftpPort, SshConnector, StoreError, TerminalInput,
    TerminalStream, Terminator, TransferProgress, TunnelError, Upload,
};
use crate::projects::Projects;

use super::*;
use crate::ports::TerminalEvent;

/// What the fake server answers when asked for a path's raw attributes.
#[derive(Clone, Copy)]
enum Attributes {
    Present(RemoteMetadata),
    Denied,
}

/// What the fake server answers for a path.
type Stat = Result<EntryKind, &'static str>;

#[derive(Default)]
struct FakeSftp {
    home: StdMutex<String>,
    stats: StdMutex<BTreeMap<String, Stat>>,
    /// Raw attributes by path; a path not listed is explicitly missing.
    attributes: StdMutex<BTreeMap<String, Attributes>>,
    lists: StdMutex<BTreeMap<String, &'static str>>,
    entries: StdMutex<BTreeMap<String, Vec<(String, EntryKind)>>>,
    stat_calls: StdMutex<Vec<String>>,
    canonicalized: AtomicUsize,
    stall_canonicalize: AtomicBool,
    /// Mode, owner and group by full path, as the server reports them.
    perms: StdMutex<BTreeMap<String, (u32, u32, u32)>>,
}

impl FakeSftp {
    fn with_perms(&self, path: &str, mut entry: RemoteEntry) -> RemoteEntry {
        if let Some((mode, owner, group)) = self.perms.lock().unwrap().get(path).copied() {
            entry.mode = Some(mode);
            entry.uid = Some(owner);
            entry.gid = Some(group);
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
        uid: None,
        gid: None,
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
    fn snapshot_metadata<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<Option<RemoteMetadata>, SftpError>> {
        let found = self.attributes.lock().unwrap().get(path).copied();
        Box::pin(async move {
            match found {
                None => Ok(None),
                Some(Attributes::Present(entry)) => Ok(Some(entry)),
                Some(Attributes::Denied) => Err(SftpError::Server("permission denied".into())),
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
    WithholdClose(Duration),
    /// Runs until the channel is asked to end, then reports an exit status.
    EndsOnTerminate,
    /// Runs until the channel is asked to end, then the channel closes with no exit report.
    ClosesOnTerminate,
    /// The channel closes at once with no exit report from the server.
    ClosesAtOnce,
}

/// A terminator that makes the command exit, as a remote program that handles the request does.
struct EndsOnTerminate {
    events: StdMutex<Option<mpsc::Sender<TerminalEvent>>>,
    /// What the channel reports when asked to end.
    event: TerminalEvent,
    kills: Arc<AtomicUsize>,
}

impl Terminator for EndsOnTerminate {
    fn terminate(&self) {
        if let Some(events) = self.events.lock().unwrap().take() {
            let _ = events.try_send(self.event.clone());
        }
    }

    fn kill(&self) {
        self.kills.fetch_add(1, Ordering::SeqCst);
    }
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

struct ExecKiller(Killer, Arc<tokio::sync::Notify>);

impl Terminator for ExecKiller {
    fn terminate(&self) {
        self.0.terminate();
        self.1.notify_one();
    }
}

#[derive(Default)]
struct FakeConn {
    #[cfg(unix)]
    shell_home: StdMutex<Option<std::path::PathBuf>>,
    transport_closed: tokio::sync::Notify,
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
    dispatch_pending: AtomicBool,
    /// While set, queueing a command waits for this gate, as a full send queue waits for room.
    /// The command is recorded when the room comes, not before.
    send_gate: StdMutex<Option<Arc<tokio::sync::Notify>>>,
    /// False once the connection has ended: the pool logs in again.
    ended: AtomicBool,
    /// What a Unix socket opened on the server answers, request by request.
    /// `None` refuses the open.
    socket_replies: StdMutex<Option<Vec<&'static [u8]>>>,
    /// Paths of the Unix sockets opened.
    sockets: Arc<StdMutex<Vec<String>>>,
    /// Commands of the agent PTYs opened.
    agent_ptys: StdMutex<Vec<String>>,
    /// The next agent PTY is refused.
    refuse_agent_pty: AtomicBool,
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
    #[cfg(unix)]
    shell_home: Option<std::path::PathBuf>,
    commands: Arc<StdMutex<Vec<String>>>,
    replies: Arc<StdMutex<Vec<(&'static str, Reply)>>>,
    kills: Arc<AtomicUsize>,
    closed_channels: Arc<AtomicUsize>,
    /// Queueing the command never finishes, as a full send queue would.
    dispatch_pending: bool,
    send_gate: Option<Arc<tokio::sync::Notify>>,
    sent: StdMutex<Option<String>>,
}

impl ControlChannel for FakeChannel {
    fn exec(&self, command: String) -> BoxFuture<'_, Result<(), ConnectError>> {
        Box::pin(async move {
            if self.dispatch_pending {
                std::future::pending::<()>().await;
            }
            if let Some(gate) = &self.send_gate {
                gate.notified().await;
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
        let close = Arc::new(tokio::sync::Notify::new());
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
            Some(reply @ (Reply::Hang | Reply::WithholdClose(_))) => {
                let close = Arc::clone(&close);
                tokio::spawn(async move {
                    close.notified().await;
                    if let Reply::WithholdClose(delay) = reply {
                        tokio::time::sleep(delay).await;
                    }
                    let _ = events_tx.send(TerminalEvent::Lost).await;
                });
            }
            Some(Reply::ClosesAtOnce) => {
                events_tx.try_send(TerminalEvent::Closed).unwrap();
            }
            Some(reply @ (Reply::EndsOnTerminate | Reply::ClosesOnTerminate)) => {
                let event = if matches!(reply, Reply::EndsOnTerminate) {
                    TerminalEvent::Exited { code: Some(143) }
                } else {
                    TerminalEvent::Closed
                };
                return TerminalStream {
                    input,
                    events,
                    terminator: Box::new(EndsOnTerminate {
                        event,
                        events: StdMutex::new(Some(events_tx)),
                        kills: Arc::clone(&self.kills),
                    }),
                };
            }
        }
        TerminalStream {
            input,
            events,
            terminator: Box::new(ExecKiller(Killer(Arc::clone(&self.kills)), close)),
        }
    }

    #[cfg(unix)]
    fn exec_stream(
        self: Box<Self>,
        stdin: Option<Vec<u8>>,
        atomic_stdin: bool,
    ) -> ExecChannelStream {
        if let Some(home) = &self.shell_home {
            let command = self.sent.lock().unwrap().take().unwrap();
            return posix_exec_fixture(command, home.clone(), stdin, atomic_stdin);
        }
        ExecChannelStream::from_terminal(self.stream(), stdin)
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
            #[cfg(unix)]
            shell_home: self.shell_home.lock().unwrap().clone(),
            commands: Arc::clone(&self.commands),
            replies: Arc::clone(&self.replies),
            kills: Arc::clone(&self.kills),
            closed_channels: Arc::clone(&self.closed_channels),
            dispatch_pending: self.dispatch_pending.load(Ordering::SeqCst),
            send_gate: self.send_gate.lock().unwrap().clone(),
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
    fn open_streamlocal<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>> {
        self.sockets.lock().unwrap().push(path.to_owned());
        let Some(replies) = self.socket_replies.lock().unwrap().clone() else {
            return Box::pin(async { Err(ConnectError::Protocol("connection refused".into())) });
        };
        let (input, mut requests) = mpsc::channel::<TerminalInput>(4);
        let (outputs, events) = mpsc::channel(4);
        tokio::spawn(async move {
            for reply in replies {
                if requests.recv().await.is_none()
                    || outputs
                        .send(TerminalEvent::Output(reply.to_vec()))
                        .await
                        .is_err()
                {
                    return;
                }
            }
            std::future::pending::<()>().await;
        });
        let stream = TerminalStream {
            input,
            events,
            terminator: Box::new(Killer(Arc::clone(&self.kills))),
        };
        Box::pin(async move { Ok(stream) })
    }
    fn open_agent_pty<'a>(
        &'a self,
        _size: tauminus_domain::TerminalSize,
        command: &'a str,
        _fence: &'a crate::ports::AdmissionFence,
    ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>> {
        self.agent_ptys.lock().unwrap().push(command.to_owned());
        let refused = self.refuse_agent_pty.swap(false, Ordering::SeqCst);
        let (input, _requests) = mpsc::channel::<TerminalInput>(1);
        let (_events_tx, events) = mpsc::channel(1);
        let stream = TerminalStream {
            input,
            events,
            terminator: Box::new(Killer(Arc::clone(&self.kills))),
        };
        Box::pin(async move {
            if refused {
                Err(ConnectError::Protocol("the PTY was refused".into()))
            } else {
                Ok(stream)
            }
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
        Box::pin(async move {
            let closed = self.transport_closed.notified();
            tokio::pin!(closed);
            closed.as_mut().enable();
            if self.is_open() {
                closed.await;
            }
        })
    }
}

struct FakeSsh {
    conn: StdMutex<Arc<FakeConn>>,
    logins: AtomicUsize,
    /// The login asks for a password and fails without one.
    asks: AtomicBool,
    prompt: StdMutex<Option<Prompt>>,
    stall_after_decline: AtomicBool,
    answers: AtomicUsize,
    /// Refuses every connection, as an unreachable endpoint does.
    refuse: AtomicBool,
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
        let refuse = self.refuse.load(Ordering::SeqCst);
        let prompt = self.prompt.lock().unwrap().clone();
        Box::pin(async move {
            if refuse {
                return Err(ConnectError::Cancelled);
            }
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
            if let Some(prompt) = prompt {
                let answer = prompter.ask(prompt).await;
                if !matches!(answer, Answer::Cancel) {
                    self.answers.fetch_add(1, Ordering::SeqCst);
                } else if self.stall_after_decline.load(Ordering::SeqCst) {
                    std::future::pending::<()>().await;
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
    stall: AtomicBool,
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

impl SshHosts {
    fn slots(&self, host: &HostId, connection: &Arc<dyn SshConnection>) -> Arc<Semaphore> {
        self.exec_channels(host, connection).opens.permits
    }
}

struct Rig {
    logins: Arc<FixedLogins>,
    conn: Arc<FakeConn>,
    connector: Arc<FakeSsh>,
    hosts: SshHosts,
    web: HostRef,
}

use crate::host_links::{CheckedSnapshot, HostLinks, LinkFailure, LinkSource};

struct IdleSource(watch::Sender<u64>);
impl LinkSource for IdleSource {
    fn revisions(&self, _: &HostId) -> watch::Receiver<u64> {
        self.0.subscribe()
    }

    fn login<'a>(&'a self, _: &'a HostId) -> BoxFuture<'a, Result<Login, LinkFailure>> {
        Box::pin(std::future::pending())
    }

    fn refresh<'a>(
        &'a self,
        _: &'a HostId,
        _: &'a Arc<dyn SshConnection>,
    ) -> BoxFuture<'a, Result<CheckedSnapshot, String>> {
        Box::pin(std::future::pending())
    }
}

#[tokio::test]
async fn an_agent_lease_belongs_to_the_captured_host_incarnation() {
    let r = connected().await;
    let HostRef::Saved(id) = &r.web else {
        unreachable!()
    };
    let links = HostLinks::new(
        Arc::clone(&r.hosts.connections),
        Arc::new(IdleSource(watch::Sender::new(0))),
    );
    let old = links.agent_link(id);
    assert!(!old.retired());
    let acquiring = r.hosts.launch_lease(&r.web, Some(&old));

    links.remove(id);
    let restored = links.agent_link(id);
    let replacement = Arc::new(FakeConn::default());
    *r.connector.conn.lock().unwrap() = Arc::clone(&replacement);
    r.hosts.connect(&r.web, Arc::new(NoPrompts)).await.unwrap();

    assert!(
        matches!(acquiring.await, Err(crate::ports::AgentRuntimeError::Unavailable(reason))
        if reason == "the saved host link was removed")
    );
    let fresh = r.hosts.launch_lease(&r.web, Some(&restored)).await.unwrap();
    let replacement: Arc<dyn SshConnection> = replacement;
    assert!(Arc::ptr_eq(&fresh.connection, &replacement));
}

#[tokio::test]
async fn acknowledged_disable_revokes_a_pending_open_before_its_receiver_is_polled() {
    for success in [false, true] {
        let r = rig();
        let host = HostId::parse("web").unwrap();
        let conn = r.dyn_conn();
        let slots = r.hosts.exec_channels(&host, &conn).opens;
        let links = HostLinks::new(
            Arc::clone(&r.hosts.connections),
            Arc::new(IdleSource(watch::Sender::new(0))),
        );
        let (opening, started) = oneshot::channel();
        let (release, reply) = oneshot::channel();
        let (observed, eligibility) = oneshot::channel();
        let (closed, cleanup) = oneshot::channel();
        let mut caller = Box::pin(open_owned(
            &slots,
            OpenClass::Regular,
            conn,
            move |_, waiting| {
                Box::pin(async move {
                    opening.send(waiting()).unwrap();
                    reply.await.unwrap();
                    observed.send(waiting()).unwrap();
                    if success {
                        Ok(())
                    } else {
                        Err(ConnectError::Cancelled)
                    }
                })
            },
            std::convert::identity,
            move |()| async move { closed.send(()).unwrap() },
        ));
        tokio::select! {
            _ = &mut caller => panic!("the open has no reply yet"),
            admitted = started => assert!(admitted.unwrap()),
        }
        assert!(links.disable(&host, true).await);
        release.send(()).unwrap();
        assert!(
            !eligibility.await.unwrap(),
            "retry permission after Disable"
        );
        if success {
            cleanup.await.unwrap();
        }
        assert!(caller.await.is_err());
    }
}

fn rig_with(missing: bool) -> Rig {
    let conn = Arc::new(FakeConn::default());
    *conn.sftp.home.lock().unwrap() = "/home/ops".to_owned();
    let connector = Arc::new(FakeSsh {
        conn: StdMutex::new(Arc::clone(&conn)),
        logins: AtomicUsize::new(0),
        asks: AtomicBool::default(),
        prompt: StdMutex::default(),
        stall_after_decline: AtomicBool::new(false),
        answers: AtomicUsize::new(0),
        refuse: AtomicBool::default(),
    });
    let connections = Arc::new(Connections::new(
        Arc::clone(&connector) as Arc<dyn SshConnector>
    ));
    let logins = Arc::new(FixedLogins {
        missing,
        stall: AtomicBool::default(),
    });
    Rig {
        hosts: SshHosts::new(Arc::clone(&logins) as Arc<dyn LoginSource>, connections),
        logins,
        conn,
        connector,
        web: HostRef::Saved(HostId::parse("web").unwrap()),
    }
}

/// A host whose connection is not open: nothing has logged in.
fn disconnected() -> Rig {
    rig_with(false)
}

fn rig() -> Rig {
    disconnected()
}

/// A host already connected, as after Reconnect: folder lookups use it.
async fn connected() -> Rig {
    let r = disconnected();
    r.hosts.connect(&r.web, Arc::new(NoPrompts)).await.unwrap();
    r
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
    let r = connected().await;
    assert_eq!(r.hosts.family(&r.web).await, Ok(OsFamily::Posix));
    assert_eq!(r.hosts.family(&r.web).await, Ok(OsFamily::Posix));
    assert_eq!(r.conn.sftp.canonicalized.load(Ordering::SeqCst), 1);
    assert_eq!(
        r.connector.logins.load(Ordering::SeqCst),
        1,
        "one connection reused"
    );
    let w = connected().await;
    *w.conn.sftp.home.lock().unwrap() = "/C:/Users/me".to_owned();
    assert_eq!(w.hosts.family(&w.web).await, Ok(OsFamily::Windows));
    assert_eq!(family_of_login_dir("C:/Users/me"), OsFamily::Windows);
    assert_eq!(family_of_login_dir("/Users/me"), OsFamily::Posix);
}

#[tokio::test(start_paused = true)]
async fn a_background_project_command_stops_when_sign_in_needs_the_user() {
    struct Password;

    impl Prompter for Password {
        fn ask(&self, prompt: Prompt) -> BoxFuture<'_, Answer> {
            assert!(matches!(prompt, Prompt::Password { .. }));
            Box::pin(async { Answer::Secret(crate::ports::Secret::new("test password".into())) })
        }
    }

    let r = rig();
    let password = Prompt::Password {
        endpoint: "ops@web.internal".into(),
    };
    for prompt in [
        password.clone(),
        Prompt::UnknownHostKey {
            host: "web.internal".into(),
            port: 22,
            algorithm: "ssh-ed25519".into(),
            fingerprint: "SHA256:test".into(),
            certificate_expected: false,
        },
        Prompt::Passphrase {
            key_path: "key".into(),
        },
        Prompt::SecurityKeyTouch {
            key_path: "security-key".into(),
        },
    ] {
        *r.connector.prompt.lock().unwrap() = Some(prompt);
        for stall in [true, false] {
            r.connector
                .stall_after_decline
                .store(stall, Ordering::SeqCst);
            assert_eq!(
                r.hosts
                    .run(&r.web, ExecRequest::new(vec!["git".into()]))
                    .await,
                Err(ExecError::Unreachable("Sign-in needs you".into())),
            );
        }
    }
    assert_eq!(r.connector.answers.load(Ordering::SeqCst), 0);
    assert_eq!(r.conn.sftp.canonicalized.load(Ordering::SeqCst), 0);

    let login = r
        .logins
        .login(&HostId::parse("web").unwrap())
        .await
        .unwrap();
    *r.connector.prompt.lock().unwrap() = Some(password);
    let opened = r
        .hosts
        .connections
        .acquire(&login, Arc::new(Password))
        .await
        .unwrap();
    let reused = r
        .hosts
        .connections
        .acquire_background(&login)
        .await
        .unwrap();
    assert!(Arc::ptr_eq(&opened, &reused));
    assert_eq!(r.connector.answers.load(Ordering::SeqCst), 1);
    assert_eq!(r.connector.logins.load(Ordering::SeqCst), 9);
}

#[tokio::test(start_paused = true)]
async fn a_background_command_uses_its_deadline_while_an_interactive_login_waits() {
    struct WaitingPassword(tokio::sync::Notify);

    impl Prompter for WaitingPassword {
        fn ask(&self, prompt: Prompt) -> BoxFuture<'_, Answer> {
            assert!(matches!(prompt, Prompt::Password { .. }));
            self.0.notify_one();
            Box::pin(async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                Answer::Cancel
            })
        }
    }

    let r = rig();
    *r.connector.prompt.lock().unwrap() = Some(Prompt::Password {
        endpoint: "ops@web.internal".into(),
    });
    let prompt = Arc::new(WaitingPassword(tokio::sync::Notify::new()));
    let login = r
        .logins
        .login(&HostId::parse("web").unwrap())
        .await
        .unwrap();
    let connections = Arc::clone(&r.hosts.connections);
    let prompter = Arc::clone(&prompt) as Arc<dyn Prompter>;
    let opening = tokio::spawn(async move { connections.acquire(&login, prompter).await });
    tokio::time::timeout(Duration::from_secs(1), prompt.0.notified())
        .await
        .unwrap();

    let request = ExecRequest::new(vec!["git".into()]).limited(1_024, Duration::from_secs(1));
    assert_eq!(r.hosts.run(&r.web, request).await, Err(ExecError::TimedOut));
    assert_eq!(r.connector.logins.load(Ordering::SeqCst), 1);
    assert!(!opening.is_finished());
    opening.abort();
    assert!(matches!(opening.await, Err(error) if error.is_cancelled()));
}

#[tokio::test]
async fn a_folder_the_shell_enters_but_sftp_cannot_open_is_unreadable() {
    let r = connected().await;
    // The shell may enter and read it; SFTP, which the browser lists
    // through, refuses it (a chroot, a ForceCommand, an ACL on sftp-server).
    r.reply("cd --", Reply::Out("tauminus-folder-check:ok\n", 0));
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
    let r = connected().await;
    r.reply("cd --", Reply::Out("tauminus-folder-check:ok\n", 0));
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

/// The folder check as it is sent, up to the quoted path.
const CHECK: &str = "sh -c 'if cd -- \"$1\" 2>/dev/null; then if test -r .; then echo \
     tauminus-folder-check:ok; else echo tauminus-folder-check:no-read; fi; else echo tauminus-folder-check:no-search; fi' sh";

#[tokio::test]
async fn a_folder_that_lists_but_cannot_be_entered_is_unreadable() {
    let r = connected().await;
    r.dir("/srv/noexec");
    r.reply("cd --", Reply::Out("tauminus-folder-check:no-search\n", 0));
    let out = r
        .hosts
        .probe(&r.web, &path(OsFamily::Posix, "/srv/noexec"))
        .await;
    assert!(matches!(out, Err(FolderProblem::Unreadable(m)) if m.contains("search")));
    let commands = r.conn.commands.lock().unwrap().clone();
    assert_eq!(commands, [format!("{CHECK} '/srv/noexec'")]);
}

async fn probe_posix(r: &Rig, p: &str) -> Result<(), FolderProblem> {
    r.hosts.probe(&r.web, &path(OsFamily::Posix, p)).await
}

#[tokio::test]
async fn only_a_marker_the_check_prints_is_a_permission_denial() {
    // An account restricted to internal-sftp: the shell request is rejected
    // with a status and a message, while SFTP lists the folder.
    let r = connected().await;
    r.dir("/srv/child");
    r.reply(
        "cd --",
        Reply::Out("This service allows sftp connections only.\n", 1),
    );
    assert_eq!(probe_posix(&r, "/srv/child").await, Ok(()));
    // A status alone says nothing, even with a marker on it.
    let r = connected().await;
    r.dir("/srv/child");
    r.reply("cd --", Reply::Out("tauminus-folder-check:no-search\n", 1));
    assert_eq!(probe_posix(&r, "/srv/child").await, Ok(()));
    // An unrecognizable result from a script that ran leaves SFTP to decide,
    // and SFTP can still refuse.
    let r = connected().await;
    r.dir("/srv/child");
    r.reply("cd --", Reply::Out("welcome back\n", 0));
    assert_eq!(probe_posix(&r, "/srv/child").await, Ok(()));
    r.conn
        .sftp
        .lists
        .lock()
        .unwrap()
        .insert("/srv/child".to_owned(), "Permission denied");
    assert!(matches!(
        probe_posix(&r, "/srv/child").await,
        Err(FolderProblem::Unreadable(why)) if why.contains("Permission denied")
    ));
    // The real denials, each from its marker.
    for (marker, said) in [
        ("tauminus-folder-check:no-search\n", "search"),
        ("tauminus-folder-check:no-read\n", "read"),
    ] {
        let r = connected().await;
        r.dir("/srv/child");
        r.reply("cd --", Reply::Out(marker, 0));
        assert!(matches!(
            probe_posix(&r, "/srv/child").await,
            Err(FolderProblem::Unreadable(why)) if why.contains(said)
        ));
    }
}

/// Whether the folder check, whose shell printed `out`, calls /srv/child
/// unreadable while SFTP lists it.
async fn denied_when_the_shell_prints(out: &'static str) -> bool {
    let r = connected().await;
    r.dir("/srv/child");
    r.reply("cd --", Reply::Out(out, 0));
    matches!(
        probe_posix(&r, "/srv/child").await,
        Err(FolderProblem::Unreadable(_))
    )
}

#[tokio::test]
async fn the_marker_is_read_as_the_last_line_among_whatever_the_shell_printed() {
    // A banner before the denial: SFTP would list the folder, the denial counts.
    assert!(
        denied_when_the_shell_prints(
            "Welcome to web\nLast login: today\ntauminus-folder-check:no-search\n"
        )
        .await
    );
    // A banner after it, from an rc file, does not hide it either.
    assert!(denied_when_the_shell_prints("tauminus-folder-check:no-read\nbye\n").await);
    // A banner and no marker: SFTP decides, and it lists the folder.
    assert!(!denied_when_the_shell_prints("Welcome to web\nmotd\n").await);
    // Marker text inside a longer line is part of that line.
    assert!(
        !denied_when_the_shell_prints("note: tauminus-folder-check:no-search was printed\n").await
    );
    assert!(!denied_when_the_shell_prints("tauminus-folder-check:no-search too\n").await);
    // Two markers: the last one wins, either way round.
    assert!(
        !denied_when_the_shell_prints(
            "tauminus-folder-check:no-search\ntauminus-folder-check:ok\n"
        )
        .await
    );
    assert!(
        denied_when_the_shell_prints("tauminus-folder-check:ok\ntauminus-folder-check:no-read\n")
            .await
    );
}

#[tokio::test]
async fn an_sftp_only_account_skips_the_enter_check() {
    let r = connected().await;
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
    let r = connected().await;
    r.dir("/srv/it's");
    r.reply("cd --", Reply::Out("tauminus-folder-check:ok\n", 0));
    r.hosts
        .probe(&r.web, &path(OsFamily::Posix, "/srv/it's"))
        .await
        .unwrap();
    let commands = r.conn.commands.lock().unwrap().clone();
    assert_eq!(commands[0], format!(r#"{CHECK} '/srv/it'"'"'s'"#));
}

#[tokio::test]
async fn a_windows_folder_is_checked_over_sftp_only_with_a_drive_path() {
    let r = connected().await;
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
    let r = connected().await;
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
async fn pinned_ssh_exec_preserves_exit_and_rechecks_with_other_exec_slots_occupied() {
    for (reply, expected) in [
        (Reply::Out("", 0), None),
        (Reply::Out(PIN_FAILURE, 124), Some(pin_changed())),
        (
            Reply::Lost,
            Some(ExecError::Unreachable("the connection was lost".into())),
        ),
    ] {
        let conn = Arc::new(FakeConn::default());
        conn.reply_with(r"\0163\0164\0141\0147\0145", Reply::Out("written", 0));
        conn.reply_with(r"\0164\0162\0165\0145", reply);
        let channels = ExecChannels::new(watch::channel(0).1);
        let _other_first = channels.admit(OpenClass::Regular).unwrap();
        let _other_second = channels.admit(OpenClass::Regular).unwrap();
        let remote = SshBoundExec {
            connection: Arc::clone(&conn) as Arc<dyn SshConnection>,
            channels: channels.clone(),
            pending: Mutex::default(),
        };
        let mut request = ExecRequest::new(vec!["stage".into()]);
        request.pins.push(PathPin::Absent {
            path: "/attributes".into(),
        });
        let mut exec = remote.run(request);
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(exec.as_mut().poll(cx)))
                .await
                .is_pending()
        );
        // A queued caller receives the slot as soon as the command releases
        // it. This catches releasing and re-acquiring instead of reusing it.
        let waiting = channels.active.acquire();
        tokio::pin!(waiting);
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(waiting.as_mut().poll(cx)))
                .await
                .is_pending()
        );
        let output = exec.await.unwrap();
        assert_eq!(output.code, Some(0));
        assert_eq!(output.stdout, b"written");
        assert_eq!(output.post_pin_error, expected);
        assert_eq!(conn.sessions.load(Ordering::SeqCst), 2);
        assert!(waiting.await.is_ok());
    }
}

#[test]
fn a_closed_atomic_write_with_uncertain_admission_never_returns_clean_cancel() {
    let conn: Arc<dyn SshConnection> = Arc::new(FakeConn::default());
    let request = ExecRequest::new(vec!["write".into()]).drain_stdout();
    let pending = Mutex::default();
    for (state, uncertain) in [
        (ExecCloseState::PeerClosed, false),
        (ExecCloseState::PeerClosedAfterInput, true),
    ] {
        let run = ExecRun {
            stream: ExecChannelStream {
                events: mpsc::channel(1).1,
                closed: watch::channel(state).1,
                terminator: Box::new(Killer(Arc::default())),
            },
            permits: None,
            connection: Arc::clone(&conn),
        };
        let result = finish_admitted_exec(
            run,
            &request,
            Err(ExecError::Cancelled),
            state,
            true,
            Some(&pending),
        );
        if uncertain {
            assert!(matches!(result, Err(ExecError::Unresolved(_))));
            assert!(*pending.lock().unwrap().take().unwrap().borrow());
        } else {
            assert_eq!(result, Err(ExecError::Cancelled));
            assert!(pending.lock().unwrap().is_none());
        }
    }
}

#[tokio::test]
async fn tmux_state_keeps_a_failed_version_check_beside_a_listing_that_worked() {
    use crate::host_links::{TmuxSessionScan, TmuxVersionRead};

    let r = rig_with(true);
    let host = HostId::parse("web").unwrap();
    let lease = r.dyn_conn();
    // A wrapper lists the sessions, and answers `-V` with no version.
    r.reply("list-sessions", Reply::Out("123 456 $0 789\n", 0));
    r.reply("'-V'", Reply::Out("wrapper 1\n", 0));
    let (scan, version) = r.hosts.scan_tmux_state(&host, &lease).await.unwrap();
    assert!(matches!(scan, TmuxSessionScan::Sessions(sessions) if sessions.len() == 1));
    assert_eq!(
        version,
        TmuxVersionRead::Failed("The reply of tmux could not be read.".into())
    );
    // A tmux that names its version.
    r.conn.replies.lock().unwrap().clear();
    r.reply("list-sessions", Reply::Out("123 456 $0 789\n", 0));
    r.reply("'-V'", Reply::Out("tmux 3.1c\n", 0));
    let (_, version) = r.hosts.scan_tmux_state(&host, &lease).await.unwrap();
    assert_eq!(version, TmuxVersionRead::Read("3.1c".into()));
    // No tmux on the host: no check is asked for.
    r.conn.replies.lock().unwrap().clear();
    r.reply("list-sessions", Reply::Out("", 127));
    let before = r.conn.commands.lock().unwrap().len();
    let (scan, version) = r.hosts.scan_tmux_state(&host, &lease).await.unwrap();
    assert_eq!(scan, TmuxSessionScan::NotInstalled);
    assert_eq!(version, TmuxVersionRead::NotAsked);
    assert_eq!(r.conn.commands.lock().unwrap().len(), before + 1);
}

#[tokio::test]
async fn tmux_state_uses_the_exact_lease_and_its_existing_open_slots() {
    use crate::host_links::TmuxSessionScan;

    let r = rig_with(true);
    let host = HostId::parse("web").unwrap();
    let lease = r.dyn_conn();
    let full = r
        .slots()
        .try_acquire_many_owned(u32::try_from(OPENS_PER_HOST).unwrap())
        .unwrap();
    assert!(matches!(
        r.hosts.scan_tmux(&host, &lease).await,
        Err(ExecError::Unreachable(_))
    ));
    assert!(r.conn.commands.lock().unwrap().is_empty());
    drop(full);

    r.reply("list-sessions", Reply::Out("123 456 $0 789\n", 0));
    let scan = r.hosts.scan_tmux(&host, &lease).await.unwrap();
    assert!(
        matches!(scan, TmuxSessionScan::Sessions(sessions) if sessions.len() == 1 && sessions[0].created_seconds == 789)
    );
    assert_eq!(r.connector.logins.load(Ordering::SeqCst), 0);
    let commands = r.conn.commands.lock().unwrap();
    let [command] = commands.as_slice() else {
        panic!("expected one read-only command");
    };
    assert!(command.contains("'LC_ALL=C'"));
    assert!(command.contains(
        "'-u' 'TMUX' '-u' 'TMUX_PANE' '-u' 'HC_SESSION' '-u' 'HC_SOCKET' '-u' 'HC_TERMINAL_ID'"
    ));
    assert!(command.contains("d=\"${TMUX_TMPDIR:-/tmp}/tmux-$uid\""));
    assert!(command.contains("exit 126"));
    assert!(command.contains("tmux -S \"$d/default\""));
    assert!(command.contains("'list-sessions' '-F'"));
    assert!(command.contains("2>&1"));
}

#[tokio::test]
async fn tmux_state_checks_the_supplied_connections_os_instead_of_a_host_cache() {
    let r = rig();
    let host = HostId::parse("web").unwrap();
    // A family learnt for another connection of the host is no witness.
    let other: Arc<dyn SshConnection> = Arc::new(FakeConn::default());
    learn(&r.hosts.families, &host, &other, OsFamily::Posix);
    *r.conn.sftp.home.lock().unwrap() = "/C:/Users/ops".into();
    assert!(matches!(
        r.hosts.scan_tmux(&host, &r.dyn_conn()).await,
        Err(ExecError::Spawn(reason)) if reason.contains("Windows")
    ));
    assert!(r.conn.commands.lock().unwrap().is_empty());
}

#[tokio::test]
async fn dropping_a_tmux_state_read_terminates_the_owned_channel() {
    let r = rig();
    r.reply("list-sessions", Reply::Hang);
    let host = HostId::parse("web").unwrap();
    let lease = r.dyn_conn();
    let reader = tokio::spawn(async move { r.hosts.scan_tmux(&host, &lease).await });
    tokio::time::timeout(Duration::from_secs(1), async {
        while r.conn.commands.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    reader.abort();
    assert!(reader.await.unwrap_err().is_cancelled());
    tokio::time::timeout(Duration::from_secs(1), async {
        while r.conn.kills.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(r.conn.kills.load(Ordering::SeqCst), 1);
}

/// The state-path probe prints four `\0`-ended values, then `id -ru`.
const STATE_PATHS: &str = concat!("/home/ops\0/run/user/1000\0\0\0", "1000\n");
const HERDR_SOCKET: &str = "/run/user/1000/herdr-core/default.sock";
const JOURNAL: &str = "/home/ops/.local/state/tauminus/agents/events.jsonl";

fn attributes(kind: EntryKind, owner: u32, mode: u32) -> Attributes {
    Attributes::Present(RemoteMetadata {
        kind,
        mode: Some(mode),
        owner: Some(owner),
        len: None,
        mtime: None,
    })
}

impl Rig {
    /// The host answers the state-path probe, as `id -ru` ends it.
    fn state_paths(&self) {
        self.reply("XDG_RUNTIME_DIR", Reply::Out(STATE_PATHS, 0));
    }

    /// The directories above the Herdr socket exist and are private.
    fn herdr_directories(&self) {
        let mut files = self.conn.sftp.attributes.lock().unwrap();
        for (path, owner, mode) in [
            ("/", 0, 0o40_755),
            ("/run", 0, 0o40_755),
            ("/run/user", 0, 0o40_755),
            ("/run/user/1000", 1000, 0o40_700),
            ("/run/user/1000/herdr-core", 1000, 0o40_700),
        ] {
            files.insert(path.into(), attributes(EntryKind::Dir, owner, mode));
        }
    }

    fn herdr_socket(&self) {
        self.conn.sftp.attributes.lock().unwrap().insert(
            HERDR_SOCKET.into(),
            attributes(EntryKind::Other, 1000, 0o140_600),
        );
    }

    async fn sources(&self) -> Result<(HerdrScan, Option<JournalCursor>), ExecError> {
        let host = HostId::parse("web").unwrap();
        self.hosts
            .scan_snapshot_sources(&host, &self.dyn_conn())
            .await
    }
}

#[tokio::test]
async fn snapshot_sources_with_nothing_installed_are_absent_not_failed() {
    let r = rig();
    r.state_paths();
    r.conn
        .sftp
        .attributes
        .lock()
        .unwrap()
        .insert("/".into(), attributes(EntryKind::Dir, 0, 0o40_755));
    let (herdr, journal) = r.sources().await.unwrap();
    assert_eq!(herdr, HerdrScan::Absent);
    assert_eq!(journal, None);
    assert!(r.conn.sockets.lock().unwrap().is_empty());
}

#[tokio::test]
async fn snapshot_sources_report_a_running_core_through_the_unix_socket() {
    let r = rig();
    r.state_paths();
    r.herdr_directories();
    r.herdr_socket();
    *r.conn.socket_replies.lock().unwrap() = Some(vec![
        br#"{"jsonrpc":"2.0","id":1,"result":{"generation":1,"version":"0.1.22","framed":false,"core":{"id":"c1"}}}
"#,
        br#"{"jsonrpc":"2.0","id":2,"result":{"terminals":[{"address":"t3","created_ms":9,"name":null,"cwd":"/","labels":{},"state":"live"}]}}
"#,
    ]);
    let (herdr, journal) = r.sources().await.unwrap();
    let HerdrScan::Running { version, sessions } = herdr else {
        panic!("expected a running core");
    };
    assert_eq!(version, "0.1.22");
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].key.runtime_id.as_str(), "t3");
    assert_eq!(journal, None);
    assert_eq!(*r.conn.sockets.lock().unwrap(), [HERDR_SOCKET]);
}

#[tokio::test]
async fn a_stale_herdr_socket_fails_the_read_instead_of_reporting_absence() {
    let r = rig();
    r.state_paths();
    r.herdr_directories();
    r.herdr_socket();
    let error = r.sources().await.unwrap_err();
    assert!(
        matches!(&error, ExecError::Spawn(reason)
            if reason.contains("Start core in the Herdr tab, or remove the stale socket")),
        "{error:?}"
    );
}

#[tokio::test]
async fn a_denied_metadata_read_or_a_failed_path_probe_is_a_failed_read() {
    let r = rig();
    r.state_paths();
    r.herdr_directories();
    r.conn
        .sftp
        .attributes
        .lock()
        .unwrap()
        .insert("/run/user/1000/herdr-core".into(), Attributes::Denied);
    assert!(matches!(r.sources().await, Err(ExecError::Spawn(_))));

    // Herdr is absent, but the journal cannot be told apart from absent.
    let r = rig();
    r.state_paths();
    r.herdr_directories();
    r.conn
        .sftp
        .attributes
        .lock()
        .unwrap()
        .insert(JOURNAL.into(), Attributes::Denied);
    assert!(matches!(
        r.sources().await,
        Err(ExecError::Spawn(reason)) if reason.contains("agent journal")
    ));

    let r = rig();
    // A probe that fails after printing well-formed paths is still a failed read.
    r.herdr_directories();
    r.reply("XDG_RUNTIME_DIR", Reply::Out(STATE_PATHS, 1));
    assert!(matches!(r.sources().await, Err(ExecError::Spawn(_))));
}

#[tokio::test]
async fn snapshot_sources_refuse_a_windows_host_before_running_anything() {
    let r = rig();
    *r.conn.sftp.home.lock().unwrap() = "/C:/Users/ops".into();
    assert!(matches!(
        r.sources().await,
        Err(ExecError::Spawn(reason)) if reason.contains("Windows")
    ));
    assert!(r.conn.commands.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_live_only_request_never_logs_in_and_uses_an_open_connection() {
    let r = disconnected();
    r.reply("remote", Reply::Out("git@github.com:o/r.git\n", 0));
    assert_eq!(
        r.hosts.run(&r.web, live_only("remote")).await,
        Err(ExecError::Unreachable("not connected".into()))
    );
    assert_eq!(r.connector.logins.load(Ordering::SeqCst), 0);
    // Once something else opened the connection, the request runs over it.
    r.hosts
        .run(&r.web, ExecRequest::new(vec!["remote".into()]))
        .await
        .unwrap();
    let out = r.hosts.run(&r.web, live_only("remote")).await.unwrap();
    assert_eq!(out.stdout, b"git@github.com:o/r.git\n");
    assert_eq!(r.connector.logins.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn output_is_capped_a_lost_link_reported_and_a_hang_times_out() {
    let r = connected().await;
    r.reply("big", Reply::Out("0123456789", 0));
    let request = ExecRequest::new(vec!["big".into()]).limited(4, Duration::from_secs(5));
    let out = r.hosts.run(&r.web, request).await.unwrap();
    assert!(out.truncated);
    assert_eq!(out.stdout, b"0123");
    assert_eq!(out.code, Some(0));
    assert!(!out.stopped_at_cap);
    assert_eq!(r.conn.kills.load(Ordering::SeqCst), 0);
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
        1,
        "the channel is ended"
    );
}

#[tokio::test]
async fn a_windows_host_runs_no_commands() {
    let r = connected().await;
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
                post_pin_error: None,
                code: Some(0),
                stdout: tag.as_bytes().to_vec(),
                stderr: Vec::new(),
                stopped_at_cap: false,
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
    let r = connected().await;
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
    let r = connected().await;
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
    let r = connected().await;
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
    let r = connected().await;
    assert_eq!(
        r.hosts.home(&r.web).await,
        Ok(path(OsFamily::Posix, "/home/ops"))
    );
    let w = connected().await;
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
    let r = connected().await;
    r.dir("/srv/api");
    r.reply("cd --", Reply::Out("tauminus-folder-check:ok\n", 0));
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
    let r = connected().await;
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
    let r = connected().await;
    r.conn.sftp.stall_canonicalize.store(true, Ordering::SeqCst);
    let request = ExecRequest::new(vec!["true".into()]).limited(10, Duration::from_secs(3));
    let started = Instant::now();
    assert_eq!(r.hosts.run(&r.web, request).await, Err(ExecError::TimedOut));
    assert_eq!(started.elapsed(), Duration::from_secs(3));
    assert_eq!(r.hosts.family(&r.web).await, Err(FolderProblem::TimedOut));
}

#[tokio::test(start_paused = true)]
async fn a_channel_that_never_opens_ends_at_the_deadline() {
    let r = connected().await;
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
    let r = connected().await;
    r.dir("/srv/api");
    // The folder check passes; both git calls then stall at the channel.
    r.reply("cd --", Reply::Out("tauminus-folder-check:ok\n", 0));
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
    let r = connected().await;
    r.reply("late", Reply::Out("x", 0));
    r.conn.set_mode(OpenMode::Late(Duration::from_secs(90)));
    let request = ExecRequest::new(vec!["late".into()]).limited(10, Duration::from_secs(3));
    assert_eq!(r.hosts.run(&r.web, request).await, Err(ExecError::TimedOut));
    let channels = r
        .hosts
        .exec_channels(&HostId::parse("web").unwrap(), &r.dyn_conn());
    let slots = &channels.opens.permits;
    // The caller is gone and the open is outstanding, holding its slot.
    assert_eq!(slots.available_permits(), OPENS_PER_HOST - 1);
    assert_eq!(channels.active.available_permits(), 2);
    // Well past a minute: the open is not dropped and the slot not recycled.
    tokio::time::sleep(Duration::from_secs(70)).await;
    assert_eq!(slots.available_permits(), OPENS_PER_HOST - 1);
    assert_eq!(channels.active.available_permits(), 2);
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
    assert_eq!(channels.active.available_permits(), 3);
}

#[tokio::test(start_paused = true)]
async fn a_channel_that_arrives_while_the_caller_waits_gets_its_command() {
    let r = connected().await;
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
    let r = connected().await;
    r.conn.set_mode(OpenMode::Stall);
    let slots = r.slots();
    for _ in 0..3 {
        let request = ExecRequest::new(vec!["dead".into()]).limited(10, Duration::from_secs(1));
        assert_eq!(r.hosts.run(&r.web, request).await, Err(ExecError::TimedOut));
    }
    assert_eq!(slots.available_permits(), OPENS_PER_HOST - 3);
    assert_eq!(r.conn.sessions.load(Ordering::SeqCst), 3);
    // A fourth fails at once: no waiting, no new open.
    let started = Instant::now();
    let request = ExecRequest::new(vec!["dead".into()]).limited(10, Duration::from_secs(1));
    let out = r.hosts.run(&r.web, request).await;
    assert!(matches!(out, Err(ExecError::Unreachable(m)) if m.contains("too many")));
    assert_eq!(started.elapsed(), Duration::ZERO);
    assert_eq!(r.conn.sessions.load(Ordering::SeqCst), 3);
    // Minutes later the tasks are still the same three: nothing recycles them.
    tokio::time::sleep(Duration::from_secs(600)).await;
    assert_eq!(slots.available_permits(), OPENS_PER_HOST - 3);
    assert_eq!(r.conn.sessions.load(Ordering::SeqCst), 3);
    // Another host has slots of its own.
    assert_eq!(
        r.hosts
            .slots(&HostId::parse("db").unwrap(), &r.dyn_conn())
            .available_permits(),
        OPENS_PER_HOST
    );
}

#[tokio::test(start_paused = true)]
async fn passive_forge_opens_leave_room_for_the_supervisor_scan() {
    let r = rig();
    let id = HostId::parse("web").unwrap();
    let (_, lease) = r.hosts.connection_with(&r.web, false).await.unwrap();
    r.conn.set_mode(OpenMode::Stall);
    for _ in 0..2 {
        let request = live_only("remote").limited(10, Duration::from_secs(1));
        assert_eq!(r.hosts.run(&r.web, request).await, Err(ExecError::TimedOut));
    }

    let out = r.hosts.run(&r.web, live_only("remote")).await;
    assert!(matches!(out, Err(ExecError::Unreachable(message)) if message.contains("too many")));
    assert_eq!(r.conn.sessions.load(Ordering::SeqCst), 2);

    r.conn.normal_opens.store(1, Ordering::SeqCst);
    r.reply("list-sessions", Reply::Out("7 100 $2 101\n", 0));
    let scan = r.hosts.scan_tmux(&id, &lease).await.unwrap();
    assert!(
        matches!(scan, crate::host_links::TmuxSessionScan::Sessions(sessions) if sessions.len() == 1)
    );
    assert_eq!(r.connector.logins.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn a_command_still_being_queued_when_the_caller_leaves_is_not_sent() {
    let r = connected().await;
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
    let r = connected().await;
    r.conn.set_mode(OpenMode::Stall);
    let old = r.slots();
    for _ in 0..3 {
        let request = ExecRequest::new(vec!["dead".into()]).limited(10, Duration::from_secs(1));
        assert_eq!(r.hosts.run(&r.web, request).await, Err(ExecError::TimedOut));
    }
    assert_eq!(old.available_permits(), OPENS_PER_HOST - 3);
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
    // The old set retains its three permits in use by its own pending opens; the new one is whole.
    assert_eq!(old.available_permits(), OPENS_PER_HOST - 3);
    let new = r.hosts.slots(
        &HostId::parse("web").unwrap(),
        &(Arc::clone(&fresh) as Arc<dyn SshConnection>),
    );
    assert!(!Arc::ptr_eq(&old, &new));
    assert_eq!(new.available_permits(), OPENS_PER_HOST);
}

#[tokio::test(start_paused = true)]
async fn the_old_connection_keeps_its_exhausted_set_after_a_new_one_appears() {
    let r = connected().await;
    r.conn.set_mode(OpenMode::Stall);
    let a = r.slots();
    for _ in 0..3 {
        let request = ExecRequest::new(vec!["dead".into()]).limited(10, Duration::from_secs(1));
        assert_eq!(r.hosts.run(&r.web, request).await, Err(ExecError::TimedOut));
    }
    assert_eq!(a.available_permits(), OPENS_PER_HOST - 3);
    // A second connection for the same host id appears and is used.
    let fresh = Arc::new(FakeConn::default());
    let id = HostId::parse("web").unwrap();
    let b = r
        .hosts
        .slots(&id, &(Arc::clone(&fresh) as Arc<dyn SshConnection>));
    assert_eq!(b.available_permits(), OPENS_PER_HOST);
    // A request still on the first one looks its set up again: the same
    // semaphore, with three permits still in use.
    let again = r.slots();
    assert!(Arc::ptr_eq(&a, &again));
    assert_eq!(again.available_permits(), OPENS_PER_HOST - 3);
    assert!(!Arc::ptr_eq(&a, &b));
    // And B's set is still B's.
    let b_again = r
        .hosts
        .slots(&id, &(Arc::clone(&fresh) as Arc<dyn SshConnection>));
    assert!(Arc::ptr_eq(&b, &b_again));
}

#[tokio::test]
async fn sets_of_dead_connections_are_dropped_on_lookup() {
    let r = connected().await;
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
    book: Arc<HostBook>,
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
    let Rig {
        conn, connector, ..
    } = disconnected();
    let connections = Arc::new(Connections::new(
        Arc::clone(&connector) as Arc<dyn SshConnector>
    ));
    let logins = Arc::new(BookLogins {
        book: Arc::clone(&book),
        vault: Arc::clone(&vault),
        local_user: Some(UserName::parse("me").unwrap()),
        gate: None,
    });
    BookRig {
        book,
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
    let id = HostId::parse("web").unwrap();
    let local_user = UserName::parse("me").unwrap();
    let login = Login::resolve_transport(&r.book, &r.vault, &id, &local_user)
        .await
        .unwrap();
    let _lease = r
        .hosts
        .connections
        .acquire_background(&login)
        .await
        .unwrap();
    r.book
        .edit(|inventory| {
            let mut host = inventory.host(&id).unwrap().clone();
            host.settings.forward_agent = Some(true);
            inventory.put_host(host)
        })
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
    let r = connected().await;
    let run = r
        .hosts
        .run(&r.web, ExecRequest::new(vec!["echo".into(), "a\nb".into()]))
        .await;
    assert!(matches!(run, Err(ExecError::Spawn(m)) if m.contains("control")));
    assert!(r.conn.commands.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_path_ending_in_a_backslash_stays_one_word_in_the_enter_check() {
    let r = connected().await;
    r.dir("/srv/a\\");
    r.reply("cd --", Reply::Out("tauminus-folder-check:ok\n", 0));
    r.hosts
        .probe(&r.web, &path(OsFamily::Posix, "/srv/a\\"))
        .await
        .unwrap();
    let commands = r.conn.commands.lock().unwrap().clone();
    assert_eq!(commands[0], format!(r"{CHECK} '/srv/a'\\"));
}

/// Declines every question: a login that needs none still works.
struct NoPrompts;

impl Prompter for NoPrompts {
    fn ask(&self, _prompt: Prompt) -> BoxFuture<'_, Answer> {
        Box::pin(async { Answer::Cancel })
    }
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
async fn opening_the_dialog_on_a_host_that_is_not_connected_never_logs_in_until_reconnect() {
    // Key or agent authentication logs in without a prompt, a password
    // asks: neither is tried by a folder lookup.
    for asks in [false, true] {
        let r = disconnected();
        r.connector.asks.store(asks, Ordering::SeqCst);
        r.entries("/srv", &[("app", EntryKind::Dir)]);
        let srv = path(OsFamily::Posix, "/srv");
        let not_connected = || FolderProblem::Unreachable("not connected".into());
        assert_eq!(r.hosts.family(&r.web).await, Err(not_connected()));
        assert!(matches!(
            r.hosts.home(&r.web).await,
            Err(FolderProblem::Unreachable(why)) if why == "not connected"
        ));
        assert!(matches!(
            r.hosts.list(&r.web, &srv).await,
            Err(FolderProblem::Unreachable(why)) if why == "not connected"
        ));
        assert_eq!(r.hosts.check(&r.web, &srv).await, Err(not_connected()));
        assert_eq!(
            r.connector.logins.load(Ordering::SeqCst),
            0,
            "asks={asks}: no login attempt"
        );

        // Reconnect is the one way in; the lookups then use its connection.
        let answers = Arc::new(Answers::default());
        r.hosts
            .connect(&r.web, Arc::clone(&answers) as Arc<dyn Prompter>)
            .await
            .unwrap();
        assert_eq!(answers.0.load(Ordering::SeqCst), usize::from(asks));
        let scan = r.hosts.list(&r.web, &srv).await.unwrap();
        assert_eq!(scan.folders.len(), 1);
        r.dir("/srv");
        assert_eq!(r.hosts.check(&r.web, &srv).await, Ok(()));
        assert!(r.hosts.home(&r.web).await.is_ok());
        assert_eq!(r.hosts.family(&r.web).await, Ok(OsFamily::Posix));
        assert_eq!(r.connector.logins.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn a_declined_connect_says_so() {
    let r = disconnected();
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
    let r = connected().await;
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
async fn a_remote_listing_hints_at_the_folders_the_account_probably_cannot_open() {
    let r = connected().await;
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
    let mut hinted: Vec<_> = scan
        .folders
        .iter()
        .filter(|f| f.likely_denied.is_some())
        .map(|f| f.name.as_str())
        .collect();
    hinted.sort_unstable();
    assert_eq!(hinted, ["other-team", "root-only", "to-root-only"]);
    // The bits are only a hint: nothing is reported as denied.
    assert!(scan.folders.iter().all(|f| f.denied.is_none()));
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
    let r = disconnected();
    let first = team_conn("1000\n1000\n");
    *r.connector.conn.lock().unwrap() = Arc::clone(&first);
    r.hosts.connect(&r.web, Arc::new(NoPrompts)).await.unwrap();
    let srv = path(OsFamily::Posix, "/srv");
    let scan = r.hosts.list(&r.web, &srv).await.unwrap();
    assert!(
        scan.folders[0].likely_denied.is_some(),
        "uid 1000 probably cannot open it"
    );
    assert_eq!(scan.folders[0].denied, None, "the bits alone deny nothing");
    // The held connection is let go; the next login is uid 2000.
    tokio::time::sleep(HOLD_IDLE + Duration::from_secs(1)).await;
    assert!(r.hosts.held.lock().unwrap().is_empty());
    first.ended.store(true, Ordering::SeqCst);
    let second = team_conn("2000\n2000\n");
    *r.connector.conn.lock().unwrap() = Arc::clone(&second);
    r.hosts.connect(&r.web, Arc::new(NoPrompts)).await.unwrap();
    let scan = r.hosts.list(&r.web, &srv).await.unwrap();
    assert_eq!(r.connector.logins.load(Ordering::SeqCst), 2);
    assert_eq!(scan.folders[0].likely_denied, None, "uid 2000 owns it");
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
    let r = connected().await;
    assert_eq!(r.hosts.family(&r.web).await, Ok(OsFamily::Posix));
    // The host is repointed at a Windows machine and reconnected.
    let fresh = Arc::new(FakeConn::default());
    *fresh.sftp.home.lock().unwrap() = "/C:/Users/me".to_owned();
    r.conn.ended.store(true, Ordering::SeqCst);
    *r.connector.conn.lock().unwrap() = Arc::clone(&fresh);
    r.hosts.connect(&r.web, Arc::new(NoPrompts)).await.unwrap();
    assert_eq!(r.hosts.family(&r.web).await, Ok(OsFamily::Windows));
}

#[tokio::test]
async fn an_account_that_runs_no_commands_sees_no_folder_marked() {
    let r = connected().await;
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
    assert_eq!(scan.folders[0].likely_denied, None);
    // The parent lists, the child refuses: only asking the child says so,
    // which is why the dialog asks before it picks a row.
    r.dir("/srv/root-only");
    r.conn
        .sftp
        .lists
        .lock()
        .unwrap()
        .insert("/srv/root-only".to_owned(), "Permission denied");
    assert!(matches!(
        r.hosts
            .probe(&r.web, &path(OsFamily::Posix, "/srv/root-only"))
            .await,
        Err(FolderProblem::Unreadable(why)) if why.contains("Permission denied")
    ));
}

#[tokio::test]
async fn mode_bits_that_deny_do_not_lock_a_folder_the_live_check_allows() {
    // A named-user ACL grants the account what the mode bits do not: the
    // folder is owned by root, mode 0700, and the account is in no group of it.
    let r = connected().await;
    r.entries("/srv", &[("acl", EntryKind::Dir)]);
    r.conn
        .sftp
        .perms
        .lock()
        .unwrap()
        .insert("/srv/acl".to_owned(), (0o700, 0, 0));
    r.dir("/srv/acl");
    r.reply("id -u", Reply::Out("1000\n1000\n", 0));
    r.reply("cd --", Reply::Out("tauminus-folder-check:ok\n", 0));
    let scan = r
        .hosts
        .list(&r.web, &path(OsFamily::Posix, "/srv"))
        .await
        .unwrap();
    // A hint only: the row is not reported denied.
    assert_eq!(scan.folders[0].denied, None);
    assert!(scan.folders[0].likely_denied.is_some());
    // The live check allows it.
    assert_eq!(probe_posix(&r, "/srv/acl").await, Ok(()));
}

#[tokio::test]
async fn a_live_refusal_decides_even_when_the_mode_bits_allow() {
    let r = connected().await;
    r.entries("/srv", &[("shut", EntryKind::Dir)]);
    r.conn
        .sftp
        .perms
        .lock()
        .unwrap()
        .insert("/srv/shut".to_owned(), (0o755, 0, 0));
    r.dir("/srv/shut");
    r.reply("id -u", Reply::Out("1000\n1000\n", 0));
    r.reply("cd --", Reply::Out("tauminus-folder-check:no-search\n", 0));
    let scan = r
        .hosts
        .list(&r.web, &path(OsFamily::Posix, "/srv"))
        .await
        .unwrap();
    assert_eq!(scan.folders[0].denied, None);
    assert_eq!(scan.folders[0].likely_denied, None);
    assert!(matches!(
        probe_posix(&r, "/srv/shut").await,
        Err(FolderProblem::Unreadable(_))
    ));
}

#[test]
fn mode_bits_decide_for_owner_group_and_others_and_root_sees_all() {
    let account = Account {
        uid: 1000,
        groups: vec![1000, 50],
    };
    let at = |mode, owner, group| RemoteEntry {
        mode: Some(mode),
        uid: Some(owner),
        gid: Some(group),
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

#[tokio::test]
async fn a_live_only_key_is_stale_after_a_host_route_edit() {
    let r = book_rig().await;
    let id = HostId::parse("web").unwrap();
    let local_user = UserName::parse("me").unwrap();
    let connections = &r.hosts.connections;
    let admitted = *connections.gate(&id).mode.borrow();
    let login = Login::resolve_transport(&r.book, &r.vault, &id, &local_user)
        .await
        .unwrap();
    let lease = connections.acquire_background(&login).await.unwrap();
    let key = LiveKey::resolve(&r.book, &id, &local_user).await.unwrap();

    r.book
        .edit(|inventory| {
            let mut host = inventory.host(&id).unwrap().clone();
            host.address = HostName::parse("new.internal").unwrap();
            inventory.put_host(host)
        })
        .await
        .unwrap();

    assert!(matches!(
        connections.authorized_live_by(&key, admitted),
        Err(ConnectError::LoginChanged)
    ));
    assert!(lease.is_open());
    assert_eq!(r.connector.logins.load(Ordering::SeqCst), 1);
    assert!(r.conn.commands.lock().unwrap().is_empty());
}

#[tokio::test]
async fn explicit_preflight_pins_all_commands_to_one_lease_and_does_not_re_resolve_host() {
    let r = rig();
    assert!(r.hosts.family_live(&r.web).await.is_err());
    assert_eq!(r.connector.logins.load(Ordering::SeqCst), 0);
    let lease = r.hosts.preflight_lease(&r.web).await.unwrap();
    assert_eq!(r.connector.logins.load(Ordering::SeqCst), 1);
    r.conn.reply_with("probe", Reply::Out("old host", 0));
    let replacement = Arc::new(FakeConn::default());
    let replacement_dyn = replacement.clone() as Arc<dyn SshConnection>;
    *r.connector.conn.lock().unwrap() = Arc::clone(&replacement);
    let _new_lease = r
        .hosts
        .connections
        .acquire_background(&login("web", "new.internal"))
        .await
        .unwrap();
    drop(replacement_dyn);
    r.logins.stall.store(true, Ordering::SeqCst);
    for _ in 0..8 {
        let output = lease
            .run(&r.web, ExecRequest::new(vec!["probe".into()]))
            .await
            .unwrap();
        assert_eq!(output.stdout, b"old host");
    }
    assert_eq!(r.conn.commands.lock().unwrap().len(), 8);
    assert!(replacement.commands.lock().unwrap().is_empty());
    assert_eq!(r.connector.logins.load(Ordering::SeqCst), 2);
}
#[tokio::test(start_paused = true)]
async fn explicit_preflight_lease_acquisition_has_one_deadline() {
    let r = rig();
    r.logins.stall.store(true, Ordering::SeqCst);
    assert!(
        r.hosts
            .preflight_lease(&r.web)
            .await
            .unwrap_err()
            .reason
            .message()
            .contains("15 s")
    );
    assert_eq!(r.connector.logins.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn cancelling_a_started_exec_ends_its_channel_once() {
    let r = rig();
    r.conn.reply_with("cancel-me", Reply::Hang);
    let conn = Arc::clone(&r.conn);
    let task = tokio::spawn(async move {
        r.hosts
            .run(&r.web, ExecRequest::new(vec!["cancel-me".into()]))
            .await
    });
    while conn.commands.lock().unwrap().is_empty() {
        tokio::task::yield_now().await;
    }
    task.abort();
    let _ = task.await;
    assert_eq!(conn.kills.load(Ordering::SeqCst), 1);
}

/// The saved host is edited while a check runs: the first lookup finds endpoint B, and
/// every later lookup finds the host back at endpoint A.
struct FlippingLogins {
    lookups: AtomicUsize,
}
impl LoginSource for FlippingLogins {
    fn login<'a>(&'a self, host: &'a HostId) -> BoxFuture<'a, Result<Login, String>> {
        let first = self.lookups.fetch_add(1, Ordering::SeqCst) == 0;
        let id = host.to_string();
        Box::pin(async move { Ok(login(&id, if first { "b.internal" } else { "a.internal" })) })
    }
    fn live_key<'a>(&'a self, host: &'a HostId) -> BoxFuture<'a, Result<LiveKey, String>> {
        Box::pin(async move { self.login(host).await.map(|login| LiveKey::of(&login)) })
    }
}

#[tokio::test]
async fn a_failed_lease_carries_the_binding_of_the_one_login_it_resolved() {
    let conn = Arc::new(FakeConn::default());
    let connector = Arc::new(FakeSsh {
        conn: StdMutex::new(conn),
        logins: AtomicUsize::new(0),
        asks: AtomicBool::new(false),
        prompt: StdMutex::default(),
        stall_after_decline: AtomicBool::new(false),
        answers: AtomicUsize::new(0),
        refuse: AtomicBool::new(true),
    });
    let logins = Arc::new(FlippingLogins {
        lookups: AtomicUsize::new(0),
    });
    let hosts = SshHosts::new(
        Arc::clone(&logins) as Arc<dyn LoginSource>,
        Arc::new(Connections::new(connector as Arc<dyn SshConnector>)),
    );
    let web = HostRef::Saved(HostId::parse("web").unwrap());
    let failure = hosts.preflight_lease(&web).await.unwrap_err();
    // One lookup built both the attempt and its identity: endpoint B.
    assert_eq!(logins.lookups.load(Ordering::SeqCst), 1);
    assert_eq!(
        failure.binding,
        Some(crate::preflight::login_binding(&login("web", "b.internal")))
    );
    // The host is back at A by the time the failure is saved, and says so.
    let current = crate::preflight::HostBindings::current(&hosts, &web)
        .await
        .unwrap();
    assert_eq!(
        current,
        Some(crate::preflight::login_binding(&login("web", "a.internal")))
    );
    assert_ne!(current, failure.binding);
}

/// Runs `command` as a login shell would, with a fixed environment, and returns its stdout.
/// Unix only: it needs a POSIX shell at a known place.
#[cfg(unix)]
async fn shell_output(shell: &str, command: &str) -> Vec<u8> {
    match tokio::process::Command::new(shell)
        .args(["-c", command])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .output()
        .await
    {
        Ok(out) => out.stdout,
        Err(_) => Vec::new(),
    }
}

/// Unix only: the wire word decodes back to exactly the script by the host's own `printf`, and
/// the command that was sent gives the same output under `sh` (and `bash` and `tcsh` where they
/// are installed and keep the fixed PATH) as the script run directly.
#[cfg(unix)]
async fn assert_runs_like_the_script(group: &str, argv: &[String], sent: &str) {
    use crate::preflight::wire_argv;
    let wrapper = &wire_argv(argv)[2];
    let decode = wrapper
        .strip_prefix("eval \"$(")
        .unwrap()
        .strip_suffix(")\"")
        .unwrap();
    assert_eq!(
        shell_output("sh", decode).await,
        argv[2].as_bytes(),
        "{group}: the script does not round trip"
    );
    let mut direct = vec![argv[2].clone()];
    direct.extend(argv[3..].iter().cloned());
    let expected = tokio::process::Command::new("/bin/sh")
        .arg("-c")
        .args(&direct)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .output()
        .await
        .unwrap()
        .stdout;
    for shell in ["sh", "bash", "tcsh"] {
        // A shell that a machine wraps to extend its PATH would find the host's own tools.
        if shell_output(shell, "echo \"$PATH\"").await != b"/usr/bin:/bin\n" {
            continue;
        }
        assert_eq!(
            shell_output(shell, sent).await,
            expected,
            "{group} under {shell}: the output differs from the script run directly"
        );
    }
}

/// Every probe group, both families, through every layer between the script generator and the
/// wire: the lease, the command layer and the exec port. A POSIX group must reach the channel
/// as one plain command without a control character (and, on Unix, decode to exactly its
/// script and run to the same output as the script run directly). A Windows group is refused
/// by the lease before anything is sent. The channel and refusal checks run on every platform.
#[tokio::test]
async fn every_probe_group_of_both_families_passes_every_layer_to_the_wire() {
    use crate::preflight::{probe_argv, probe_groups};
    let r = rig();
    // Any reply: the fake only has to see the command.
    r.conn.reply_with("printf", Reply::Out("", 0));
    let lease = r.hosts.preflight_lease(&r.web).await.unwrap();
    for group in probe_groups() {
        let argv = probe_argv(
            OsFamily::Posix,
            group,
            (group == "shells").then_some("/opt/x/zsh"),
        );
        lease
            .run(&r.web, ExecRequest::new(argv.clone()))
            .await
            .unwrap();
        let sent = r.conn.commands.lock().unwrap().last().cloned().unwrap();
        assert!(
            !sent.chars().any(char::is_control),
            "{group}: a control character was sent"
        );
        #[cfg(unix)]
        assert_runs_like_the_script(group, &argv, &sent).await;
    }
    // A host-derived argument with a control character is still refused.
    let hostile = probe_argv(OsFamily::Posix, "shells", Some("/bin/a\nb"));
    let before = r.conn.commands.lock().unwrap().len();
    assert!(lease.run(&r.web, ExecRequest::new(hostile)).await.is_err());
    assert_eq!(
        r.conn.commands.lock().unwrap().len(),
        before,
        "nothing was sent"
    );

    // Windows: the lease refuses every group and sends nothing.
    let w = rig();
    *w.conn.sftp.home.lock().unwrap() = "/C:/Users/ops".to_owned();
    let windows = w.hosts.preflight_lease(&w.web).await.unwrap();
    assert_eq!(windows.family, OsFamily::Windows);
    for group in probe_groups() {
        let argv = probe_argv(OsFamily::Windows, group, None);
        assert!(
            windows.run(&w.web, ExecRequest::new(argv)).await.is_err(),
            "{group}"
        );
    }
    assert!(w.conn.commands.lock().unwrap().is_empty());
}

mod install;

/// The tmux scan script of `tauminus-runtime`, the file the adapter compiles in.
const TMUX_SCAN_SCRIPT: &str = include_str!("../../../tauminus-runtime/src/tmux/scan.sh");

/// Unix only: runs `command` under `shell` with tmux sockets in `tmpdir`, which holds no
/// server, so the account's own tmux is never asked.
#[cfg(unix)]
async fn scan_output(shell: &str, command: &str, tmpdir: &std::path::Path) -> Vec<u8> {
    match tokio::process::Command::new(shell)
        .args(["-c", command])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("TMUX_TMPDIR", tmpdir)
        .output()
        .await
    {
        Ok(out) => out.stdout,
        Err(_) => Vec::new(),
    }
}

/// The scan script, from the generator's file through the lease, the command layer and the
/// exec port, to a fake SSH connection that records the command. It must reach the channel as
/// one plain command without a control character. On Unix the word decodes back to exactly the
/// script, and the command that was sent prints what the script prints when run directly,
/// under `sh` and under `bash` and `tcsh` where they are installed with the fixed PATH.
#[tokio::test]
async fn the_tmux_scan_script_passes_every_layer_to_the_wire() {
    let r = rig();
    r.conn.reply_with("printf", Reply::Out("", 0));
    let lease = r.hosts.preflight_lease(&r.web).await.unwrap();
    let argv = vec![
        "sh".to_owned(),
        "-c".to_owned(),
        TMUX_SCAN_SCRIPT.to_owned(),
    ];
    assert!(
        TMUX_SCAN_SCRIPT.contains('\n') && TMUX_SCAN_SCRIPT.contains('\''),
        "the script holds the characters the wire word has to carry"
    );
    lease
        .run(&r.web, ExecRequest::new(argv.clone()))
        .await
        .unwrap();
    let sent = r.conn.commands.lock().unwrap().last().cloned().unwrap();
    assert!(
        !sent.chars().any(char::is_control),
        "a control character was sent"
    );
    assert!(sent.starts_with("sh -c 'exec \"$@\" 2>/dev/null' sh "));

    #[cfg(unix)]
    {
        use crate::preflight::wire_argv;
        let wrapper = &wire_argv(&argv)[2];
        let decode = wrapper
            .strip_prefix("eval \"$(")
            .unwrap()
            .strip_suffix(")\"")
            .unwrap();
        assert_eq!(
            shell_output("sh", decode).await,
            TMUX_SCAN_SCRIPT.as_bytes(),
            "the script does not round trip"
        );
        let scratch = std::env::temp_dir().join(format!("scan-wire-{}", std::process::id()));
        std::fs::create_dir_all(&scratch).unwrap();
        let expected = scan_output(
            "/bin/sh",
            &format!("exec sh -c '{}'", TMUX_SCAN_SCRIPT.replace('\'', "'\\''")),
            &scratch,
        )
        .await;
        assert!(
            expected.ends_with(b"#end\t1\tnoserver\n") || expected.ends_with(b"#end\t0\tabsent\n"),
            "{}",
            String::from_utf8_lossy(&expected)
        );
        for shell in ["sh", "bash", "tcsh"] {
            if shell_output(shell, "echo \"$PATH\"").await != b"/usr/bin:/bin\n" {
                continue;
            }
            assert_eq!(
                scan_output(shell, &sent, &scratch).await,
                expected,
                "under {shell}: the output differs from the script run directly"
            );
        }
        let _ = std::fs::remove_dir_all(&scratch);
    }

    // The lease refuses a Windows login shell before anything is sent.
    let w = rig();
    *w.conn.sftp.home.lock().unwrap() = "/C:/Users/ops".to_owned();
    let windows = w.hosts.preflight_lease(&w.web).await.unwrap();
    assert!(windows.run(&w.web, ExecRequest::new(argv)).await.is_err());
    assert!(w.conn.commands.lock().unwrap().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn remote_pins_are_checked_before_exec_even_with_shell_special_paths() {
    use std::os::unix::fs::MetadataExt as _;
    let root = std::env::temp_dir().join(format!("tauminus-pin-{}", std::process::id()));
    let first = root.join("first");
    let second = root.join("second");
    let link = root.join("repo ! \" ' \n");
    let attributes = root.join("attributes");
    std::fs::create_dir_all(&first).unwrap();
    std::fs::create_dir_all(&second).unwrap();
    std::os::unix::fs::symlink(&first, &link).unwrap();
    let mut request = ExecRequest::new(vec!["printf".into(), "%s".into(), "started".into()]);
    let meta = std::fs::metadata(&first).unwrap();
    request.pins.extend([
        PathPin::Dir {
            path: link.to_string_lossy().into_owned(),
            id: DirIdentity {
                device: meta.dev(),
                inode: meta.ino(),
            },
        },
        PathPin::Absent {
            path: attributes.to_string_lossy().into_owned(),
        },
    ]);
    let command = remote_command(&request).unwrap();
    assert!(!command.contains(['\n', '\r']));
    let run = || async {
        tokio::process::Command::new("sh")
            .args(["-c", &command])
            .output()
            .await
            .unwrap()
    };
    assert_eq!(run().await.stdout, b"started");
    std::fs::write(&attributes, "# even inert data appeared").unwrap();
    let out = run().await;
    assert_eq!(out.status.code(), Some(124));
    assert_eq!(out.stdout, PIN_FAILURE.as_bytes());
    let inert_bytes = b"# comment only\n   \n";
    std::fs::write(&attributes, inert_bytes).unwrap();
    let mut inert_request = ExecRequest::new(vec!["printf".into(), "%s".into(), "started".into()]);
    let meta = std::fs::metadata(&attributes).unwrap();
    inert_request.pins.push(PathPin::FileSnapshot {
        path: attributes.to_string_lossy().into_owned(),
        id: DirIdentity {
            device: meta.dev(),
            inode: meta.ino(),
        },
        sha256: crate::ports::sha256_hex(&std::fs::read(&attributes).unwrap()),
    });
    let inert_command = remote_command(&inert_request).unwrap();
    assert!(!inert_command.contains(['\n', '\r']));
    let run_inert = || async {
        tokio::process::Command::new("sh")
            .args(["-c", &inert_command])
            .output()
            .await
            .unwrap()
    };
    assert_eq!(run_inert().await.stdout, b"started");
    for shell in ["sh", "bash", "fish", "zsh", "tcsh"] {
        if shell_output(shell, "printf ok").await != b"ok" {
            continue;
        }
        assert_eq!(
            shell_output(shell, &inert_command).await,
            b"started",
            "under {shell}: file snapshot pin command failed"
        );
    }
    let inert_target = root.join("attributes-target");
    std::fs::write(&inert_target, inert_bytes).unwrap();
    std::fs::remove_file(&attributes).unwrap();
    std::os::unix::fs::symlink(&inert_target, &attributes).unwrap();
    let out = run_inert().await;
    assert_eq!(out.status.code(), Some(124));
    assert_eq!(out.stdout, PIN_FAILURE.as_bytes());
    std::fs::remove_file(&attributes).unwrap();
    std::fs::write(&attributes, b"\0*.txt filter=evil\n").unwrap();
    let out = run_inert().await;
    assert_eq!(out.status.code(), Some(124));
    assert_eq!(out.stdout, PIN_FAILURE.as_bytes());
    std::fs::remove_file(attributes).unwrap();
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(&second, link).unwrap();
    let out = run().await;
    assert_eq!(out.status.code(), Some(124));
    assert_eq!(out.stdout, PIN_FAILURE.as_bytes());
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn remote_file_pin_hashes_at_most_one_byte_over_the_limit() {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    let root = std::env::temp_dir().join(format!("tauminus-pin-cap-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let attributes = root.join("attributes");
    let tools = root.join("tools");
    std::fs::create_dir(&tools).unwrap();
    let hash = tools.join("sha256sum");
    std::fs::write(
        &hash,
        "#!/bin/sh\nwc -c > \"$HASH_COUNT\"; printf incorrect\n",
    )
    .unwrap();
    std::fs::set_permissions(&hash, std::fs::Permissions::from_mode(0o700)).unwrap();
    let hash_count = root.join("hash-count");
    std::fs::write(&attributes, vec![b'x'; 200 * 1024]).unwrap();
    let meta = std::fs::metadata(&attributes).unwrap();
    let mut request = ExecRequest::new(vec!["true".into()]);
    request.pins.push(PathPin::FileSnapshot {
        path: attributes.to_string_lossy().into_owned(),
        id: DirIdentity {
            device: meta.dev(),
            inode: meta.ino(),
        },
        sha256: crate::ports::sha256_hex(b"# originally small\n"),
    });
    let command = remote_command(&request).unwrap();
    assert!(!command.contains(['\n', '\r']));
    let out = tokio::process::Command::new("sh")
        .args(["-c", &command])
        .env(
            "PATH",
            std::env::join_paths([tools, "/usr/bin".into(), "/bin".into()]).unwrap(),
        )
        .env("HASH_COUNT", &hash_count)
        .output()
        .await
        .unwrap();
    assert_eq!(out.status.code(), Some(124));
    assert_eq!(out.stdout, PIN_FAILURE.as_bytes());
    assert_eq!(std::fs::read_to_string(hash_count).unwrap().trim(), "65537");

    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
async fn test_git(root: &std::path::Path, args: &[&str]) -> Vec<u8> {
    let out = tokio::process::Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .await
        .unwrap();
    assert!(out.status.success(), "{:?}", out.stderr);
    out.stdout
}

#[cfg(unix)]
fn posix_exec_fixture(
    command: String,
    home: std::path::PathBuf,
    stdin: Option<Vec<u8>>,
    atomic_stdin: bool,
) -> ExecChannelStream {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt as _;

    let (events_tx, events) = mpsc::channel(4);
    let (closed_tx, closed) = watch::channel(ExecCloseState::Open);
    let cancellation = Arc::new(tokio::sync::Notify::new());
    let cancelled = Arc::clone(&cancellation);
    tokio::spawn(async move {
        let work = async {
            let mut child = tokio::process::Command::new("sh")
                .args(["-c", &command])
                .env("HOME", &home)
                .env("XDG_CONFIG_HOME", home.join("xdg"))
                .env("TMPDIR", home.join("tmp"))
                .env(
                    "PATH",
                    std::env::join_paths(
                        std::iter::once(home.join("bin"))
                            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
                    )
                    .unwrap(),
                )
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let mut pipe = child.stdin.take().unwrap();
            let write = async move {
                if let Some(mut bytes) = stdin {
                    if atomic_stdin {
                        bytes.push(b'1');
                    }
                    let _ = pipe.write_all(&bytes).await;
                }
            };
            let (output, ()) = tokio::join!(child.wait_with_output(), write);
            let output = output.unwrap();
            for event in [
                ExecEvent::Stdout(output.stdout),
                ExecEvent::Stderr(output.stderr),
                ExecEvent::Exited {
                    code: output.status.code().and_then(|code| code.try_into().ok()),
                },
            ] {
                let _ = events_tx.send(event).await;
            }
        };
        tokio::select! {
            () = cancelled.notified() => (),
            () = work => (),
        }
        closed_tx.send_replace(ExecCloseState::PeerClosed);
    });
    ExecChannelStream {
        events,
        closed,
        terminator: Box::new(ExecKiller(Killer(Arc::default()), cancellation)),
    }
}

#[cfg(unix)]
struct SavedGitFixture {
    root: std::path::PathBuf,
    home: std::path::PathBuf,
    git: crate::GitChanges,
    scope: crate::ProjectScope,
}

#[cfg(unix)]
impl SavedGitFixture {
    async fn new(tag: &str) -> Self {
        let base =
            std::env::temp_dir().join(format!("tauminus-saved-git-{tag}-{}", std::process::id()));
        let root = base.join("checkout");
        let home = base.join("home");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(home.join("tmp")).unwrap();
        let rig = connected().await;
        *rig.conn.shell_home.lock().unwrap() = Some(home.clone());
        let scope = crate::ProjectScope {
            root: path(OsFamily::Posix, root.to_str().unwrap()),
            host: rig.web,
        };
        let git = crate::GitChanges::new(Arc::new(rig.hosts));
        test_git(&root, &["init", "-q"]).await;
        for (key, value) in [
            ("user.name", "Test"),
            ("user.email", "test@example.test"),
            ("commit.gpgSign", "false"),
        ] {
            test_git(&root, &["config", key, value]).await;
        }
        Self {
            root,
            home,
            git,
            scope,
        }
    }

    async fn git(&self, args: &[&str]) -> Vec<u8> {
        test_git(&self.root, args).await
    }
}

#[cfg(unix)]
impl Drop for SavedGitFixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.root.parent().unwrap());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn saved_git_counts_new_files_in_private_batches() {
    use tauminus_domain::{ProjectId, git_status::RefreshTrigger};
    let repo = SavedGitFixture::new("counts").await;
    std::fs::write(repo.root.join(".gitattributes"), "*.asset -diff\n").unwrap();
    repo.git(&["add", ".gitattributes"]).await;
    repo.git(&["commit", "-qm", "attributes"]).await;
    for i in 0..140 {
        std::fs::write(repo.root.join(format!("-new [ {i}")), "one\ntwo\n").unwrap();
    }
    std::fs::write(repo.root.join("new.asset"), "not lines").unwrap();
    let before = std::fs::read(repo.root.join(".git/index")).unwrap();
    let status = repo
        .git
        .status_with_counts(
            &ProjectId::home(),
            &repo.scope,
            RefreshTrigger::OpenChanges,
            true,
        )
        .await
        .unwrap();
    assert_eq!(status.status.entries.len(), 141);
    for entry in &status.status.entries {
        let counts = entry
            .stats
            .unwrap_or_else(|| panic!("missing stats for {}", entry.path));
        assert_eq!(counts.binary, entry.path == "new.asset");
        if !counts.binary {
            assert_eq!((counts.additions, counts.deletions), (2, 0));
        }
    }
    assert_eq!(std::fs::read(repo.root.join(".git/index")).unwrap(), before);
    assert!(
        !repo
            .root
            .join(".git/objects/e6/9de29bb2d1d6434b8b29ae775ad8c2e48c5391")
            .exists()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn saved_git_honors_configured_and_xdg_default_ignore() {
    use tauminus_domain::{ProjectId, git_status::RefreshTrigger};
    let repo = SavedGitFixture::new("ignore").await;
    let home = &repo.home;
    let id = ProjectId::home();
    std::fs::write(home.join("ignore"), "/ignored\n").unwrap();
    std::fs::write(
        home.join(".gitconfig"),
        "[core]\n excludesFile = ~/ignore\n",
    )
    .unwrap();
    std::fs::write(repo.root.join("ignored"), "ignored\n").unwrap();
    for explicit in [true, false] {
        if !explicit {
            std::fs::remove_file(home.join(".gitconfig")).unwrap();
            std::fs::create_dir_all(home.join("xdg/git")).unwrap();
            std::fs::write(home.join("xdg/git/ignore"), "/ignored\n").unwrap();
        }
        let status = repo
            .git
            .status(&id, &repo.scope, RefreshTrigger::Manual)
            .await
            .unwrap();
        assert!(
            !status
                .status
                .entries
                .iter()
                .any(|entry| entry.path == "ignored")
        );
        assert!(
            repo.git
                .stage(&id, &repo.scope, &["ignored".into()])
                .await
                .is_err()
        );
        assert_eq!(repo.git(&["ls-files", "--", "ignored"]).await, b"");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn saved_git_legacy_ignore_lookup_uses_the_remote_environment() {
    let repo = SavedGitFixture::new("legacy-ignore").await;
    let rig = connected().await;
    *rig.conn.shell_home.lock().unwrap() = Some(repo.home.clone());
    let bound = rig.hosts.bind(&rig.web, true).await.unwrap();
    assert_eq!(
        bound.default_git_ignore().await.unwrap(),
        Some(
            repo.home
                .join("xdg/git/ignore")
                .to_str()
                .unwrap()
                .to_owned()
        )
    );
}

#[cfg(unix)]
#[tokio::test]
async fn saved_git_refuses_reftable_and_preserves_split_index_metadata() {
    use std::os::unix::fs::MetadataExt as _;
    use tauminus_domain::{
        ProjectId,
        git_status::{DiffScope, RefreshTrigger},
    };
    let id = ProjectId::home();
    let repo = SavedGitFixture::new("snapshot").await;
    std::fs::write(repo.root.join("tracked"), "before\n").unwrap();
    repo.git(&["add", "tracked"]).await;
    repo.git(&["commit", "-qm", "base"]).await;
    repo.git(&["update-index", "--split-index"]).await;
    let dir = repo.root.join(".git");
    let shared = std::fs::read_dir(&dir)
        .unwrap()
        .map(Result::unwrap)
        .find(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("sharedindex.")
        })
        .unwrap()
        .path();
    std::fs::File::open(&shared)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(20))
        .unwrap();
    let state = |path: &std::path::Path| {
        let meta = std::fs::metadata(path).unwrap();
        (
            std::fs::read(path).unwrap(),
            meta.modified().unwrap(),
            meta.ctime(),
            meta.ctime_nsec(),
            meta.mode(),
        )
    };
    let index = dir.join("index");
    let before = (state(&index), state(&shared));
    std::fs::write(repo.root.join("tracked"), "after\n").unwrap();
    let status = || repo.git.status(&id, &repo.scope, RefreshTrigger::Manual);
    let diff = || repo.git.diff(&id, &repo.scope, "tracked", DiffScope::Head);
    status().await.unwrap();
    diff().await.unwrap();
    assert_eq!((state(&index), state(&shared)), before);
    repo.git(&["refs", "migrate", "--ref-format=reftable"])
        .await;
    assert!(
        matches!(status().await, Err(crate::GitError::Unavailable(message)) if message.contains("ref storage"))
    );
    assert!(
        matches!(diff().await, Err(crate::GitError::Unavailable(message)) if message.contains("ref storage"))
    );
}

#[cfg(unix)]
#[tokio::test]
async fn saved_git_unstage_publishes_an_index_for_unborn_and_linked_split_checkouts() {
    use tauminus_domain::ProjectId;
    let mut repo = SavedGitFixture::new("index-transaction").await;
    let id = ProjectId::home();
    repo.git(&["symbolic-ref", "HEAD", "refs/heads/nested/unborn"])
        .await;
    std::fs::write(repo.root.join("file"), "base\n").unwrap();
    repo.git
        .unstage(&id, &repo.scope, &["file".into()])
        .await
        .unwrap();
    assert!(!repo.root.join(".git/index").exists());
    assert!(!repo.root.join(".git/HEAD.lock").exists());
    assert!(!repo.root.join(".git/refs/heads/nested").exists());
    repo.git(&["add", "file"]).await;
    repo.git
        .unstage(&id, &repo.scope, &["file".into()])
        .await
        .unwrap();
    assert_eq!(repo.git(&["ls-files"]).await, b"");

    repo.git(&["add", "file"]).await;
    repo.git(&["commit", "-qm", "base"]).await;
    repo.git(&["worktree", "add", "-qb", "linked", "linked"])
        .await;
    let linked = repo.root.join("linked");
    repo.scope.root = path(OsFamily::Posix, linked.to_str().unwrap());
    std::fs::write(linked.join("file"), "staged\n").unwrap();
    test_git(&linked, &["add", "file"]).await;
    test_git(&linked, &["update-index", "--split-index"]).await;
    repo.git
        .unstage(&id, &repo.scope, &["file".into()])
        .await
        .unwrap();
    assert_eq!(test_git(&linked, &["diff", "--cached"]).await, b"");
    assert_ne!(test_git(&linked, &["diff"]).await, b"");
    let git_dir = test_git(&linked, &["rev-parse", "--absolute-git-dir"]).await;
    let git_dir = std::path::Path::new(std::str::from_utf8(&git_dir).unwrap().trim());
    assert!(!git_dir.join("index.lock").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn remote_index_transaction_rechecks_the_ref_after_git_exits() {
    use std::os::unix::fs::MetadataExt as _;
    let repo = SavedGitFixture::new("index-race").await;
    std::fs::write(repo.root.join("file"), "base\n").unwrap();
    repo.git(&["add", "file"]).await;
    repo.git(&["commit", "-qm", "base"]).await;
    repo.git(&["worktree", "add", "-qb", "linked", "linked"])
        .await;
    let linked = repo.root.join("linked");
    let dir = test_git(&linked, &["rev-parse", "--absolute-git-dir"]).await;
    let dir = std::path::Path::new(std::str::from_utf8(&dir).unwrap().trim());
    let lock = dir.join("index.lock");
    let reference = repo.root.join(".git/refs/heads/linked");
    let metadata = std::fs::metadata(&reference).unwrap();
    let baseline = std::fs::read(&reference).unwrap();
    let blob = test_git(&linked, &["rev-parse", "HEAD:file"]).await;
    let input = format!(
        "100644 {}\tfile\0",
        std::str::from_utf8(&blob).unwrap().trim()
    );
    std::fs::write(linked.join("file"), "staged\n").unwrap();
    test_git(&linked, &["add", "file"]).await;
    let cached = test_git(&linked, &["diff", "--cached"]).await;
    let mut request = ExecRequest::new([
        "sh", "-c",
        concat!(
            r#"wt=$1; lock=$2; ref=$3; shift 3; test -f "$lock" || exit 90; "#,
            r#"cd "$wt" || exit 91; if env -u GIT_INDEX_FILE git commit -qm concurrent; then exit 92; fi; "#,
            r#""$@" || exit $?; "#,
            r#"new=$(git rev-parse HEAD^{tree} | xargs -I % git commit-tree % -m independent) || exit 93; "#,
            r#"printf '%s\n' "$new" >"$ref""#,
        ),
        "sh", linked.to_str().unwrap(), lock.to_str().unwrap(), reference.to_str().unwrap(),
        "git", "-C", linked.to_str().unwrap(), "update-index", "-z", "--index-info",
    ].map(str::to_owned).to_vec())
        .with_stdin(input.into_bytes())
        .with_stderr(4096);
    request.atomic_stdin = true;
    request.git_index_transaction = Some(crate::ports::GitIndexTransaction {
        git_dir: dir.to_str().unwrap().to_owned(),
        common_dir: repo.root.join(".git").to_str().unwrap().to_owned(),
        symbolic_ref: Some("refs/heads/linked".into()),
    });
    request.env_remove.push("GIT_INDEX_FILE".into());
    request.dispatch_pins.push(PathPin::FileSnapshot {
        path: reference.to_str().unwrap().to_owned(),
        id: DirIdentity {
            device: metadata.dev(),
            inode: metadata.ino(),
        },
        sha256: crate::ports::sha256_hex(&baseline),
    });
    let mut stream = posix_exec_fixture(
        remote_command(&request).unwrap(),
        repo.home.clone(),
        request.stdin.clone(),
        true,
    );
    let output = read_exec(&mut stream.events, &stream.closed, &request)
        .await
        .unwrap();
    assert_eq!(output.code, Some(124), "{:?}", output.stderr);
    assert_eq!(output.stdout, PIN_FAILURE.as_bytes());
    assert_eq!(test_git(&linked, &["diff", "--cached"]).await, cached);
    assert!(!lock.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn round12_passive_reads_refuse_global_clean_filter() {
    use crate::GitError;
    use tauminus_domain::{
        ProjectId,
        git_status::{DiffScope, RefreshTrigger},
    };

    let repo = SavedGitFixture::new("global-clean-filter").await;
    let root = &repo.root;
    let home = &repo.home;
    std::fs::write(root.join(".gitattributes"), "norm.txt filter=norm\n").unwrap();
    std::fs::write(root.join("norm.txt"), "HELLO\n").unwrap();
    repo.git(&["add", ".gitattributes", "norm.txt"]).await;
    repo.git(&["commit", "-qm", "base"]).await;
    std::fs::write(
        home.join(".gitconfig"),
        "[filter \"norm\"]\n clean = touch helper-ran; exit 1\n required = true\n",
    )
    .unwrap();
    std::fs::write(root.join("norm.txt"), "hello\n").unwrap();
    let git = &repo.git;
    let scope = &repo.scope;
    let id = ProjectId::home();
    let status = git.status(&id, scope, RefreshTrigger::Manual).await;
    assert!(!root.join("helper-ran").exists());
    assert!(
        matches!(status, Err(GitError::Unavailable(message)) if message.contains("clean filters"))
    );
    for diff_scope in [DiffScope::Unstaged, DiffScope::Head] {
        let diff = git.diff(&id, scope, "norm.txt", diff_scope).await;
        assert!(!root.join("helper-ran").exists());
        assert!(
            matches!(diff, Err(GitError::Unavailable(message)) if message.contains("clean filters"))
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn round16_global_attributes_preserve_builtin_conversion() {
    use tauminus_domain::{
        ProjectId,
        git_status::{DiffContent, DiffScope, DiffStats, GitFileState, RefreshTrigger},
    };

    let repo = SavedGitFixture::new("external-conversion").await;
    let root = &repo.root;
    let home = &repo.home;
    repo.git(&["config", "core.autocrlf", "false"]).await;
    std::fs::write(root.join("norm.txt"), b"before\r\n").unwrap();
    std::fs::write(root.join("plain.txt"), "before\n").unwrap();
    repo.git(&["add", "norm.txt", "plain.txt"]).await;
    repo.git(&["commit", "-qm", "base"]).await;
    for (key, value) in [
        ("diff.opaque.command", "touch helper-ran"),
        ("diff.opaque.textconv", "touch helper-ran"),
        ("filter.opaque.clean", "touch helper-ran"),
        ("diff.external", "touch helper-ran"),
    ] {
        repo.git(&["config", key, value]).await;
    }
    std::fs::write(root.join("norm.txt"), b"before\r\n").unwrap();
    std::fs::File::open(root.join("norm.txt"))
        .unwrap()
        .set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1))
        .unwrap();
    let git = &repo.git;
    let scope = &repo.scope;
    let id = ProjectId::home();
    let status = git
        .status(&id, scope, RefreshTrigger::Manual)
        .await
        .unwrap();
    assert!(
        status
            .status
            .entries
            .iter()
            .all(|entry| entry.path != "norm.txt")
    );

    std::fs::write(
        home.join(".gitconfig"),
        "[core]\n attributesFile = ~/attributes\n excludesFile = ~/ignore\n",
    )
    .unwrap();
    std::fs::write(home.join("ignore"), "/ignored\n").unwrap();
    std::fs::write(root.join("ignored"), "ignored\n").unwrap();
    std::fs::write(
        home.join("attributes"),
        "norm.txt text\n*.txt diff=opaque\n",
    )
    .unwrap();
    let status = git
        .status(&id, scope, RefreshTrigger::Manual)
        .await
        .unwrap();
    assert!(status.status.entries.iter().any(|entry| {
        entry.path == "norm.txt" && !entry.staged && entry.state == GitFileState::Modified
    }));
    assert!(
        status
            .status
            .entries
            .iter()
            .all(|entry| entry.path != "ignored")
    );
    for diff_scope in [DiffScope::Head, DiffScope::Unstaged] {
        let diff = git.diff(&id, scope, "norm.txt", diff_scope).await.unwrap();
        assert!(
            matches!(
                diff.content,
                DiffContent::Patch { ref hunks, stats: DiffStats { additions: 1, deletions: 1, binary: false } }
                    if !hunks.is_empty()
            ),
            "{diff_scope:?}: {diff:?}"
        );
    }
    repo.git(&["rm", "--cached", "-f", "plain.txt"]).await;
    std::fs::write(root.join("plain.txt"), "after\n").unwrap();
    let diff = git
        .diff(&id, scope, "plain.txt", DiffScope::Head)
        .await
        .unwrap();
    assert!(
        matches!(
            diff.content,
            DiffContent::Patch {
                stats: DiffStats {
                    additions: 1,
                    deletions: 1,
                    binary: false
                },
                ..
            }
        ),
        "{diff:?}"
    );
    assert!(!root.join("helper-ran").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn round18_required_filter_without_clean_or_process_helper() {
    use crate::GitError;
    use tauminus_domain::{
        ProjectId,
        git_status::{DiffContent, DiffScope, RefreshTrigger},
    };

    let repo = SavedGitFixture::new("r18-required").await;
    let root = &repo.root;
    let home = &repo.home;
    let global = home.join(".gitconfig");
    let file = root.join("norm.txt");
    std::fs::write(root.join(".gitattributes"), "norm.txt filter=missing\n").unwrap();
    std::fs::write(&file, "before\n").unwrap();
    repo.git(&["add", ".gitattributes", "norm.txt"]).await;
    repo.git(&["commit", "-qm", "base"]).await;
    repo.git(&["config", "filter.missing.smudge", "touch helper-ran"])
        .await;
    let git = &repo.git;
    let scope = &repo.scope;
    let id = ProjectId::home();

    for (required, available) in [("true", false), ("maybe", false), ("true", true)] {
        if available {
            repo.git(&["config", "--local", "filter.missing.required", "false"])
                .await;
        }
        std::fs::write(
            &global,
            format!("[filter \"missing\"]\n required = {required}\n"),
        )
        .unwrap();
        std::fs::File::open(&file)
            .unwrap()
            .set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1))
            .unwrap();
        let native_status = tokio::process::Command::new("git")
            .env("GIT_CONFIG_GLOBAL", &global)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .current_dir(root)
            .args(["--no-optional-locks", "status", "--porcelain"])
            .output()
            .await
            .unwrap();
        assert_eq!(
            native_status.status.code(),
            Some(if available { 0 } else { 128 })
        );
        assert!(native_status.stdout.is_empty(), "{native_status:?}");

        let status = git.status(&id, scope, RefreshTrigger::Manual).await;
        if available {
            assert_eq!(status.unwrap().status.entries.as_slice(), []);
        } else {
            assert!(
                matches!(status, Err(GitError::Unavailable(_))),
                "{status:?}"
            );
        }
        for diff_scope in [DiffScope::Unstaged, DiffScope::Head] {
            let diff = git.diff(&id, scope, "norm.txt", diff_scope).await;
            if available {
                assert!(matches!(diff.unwrap().content, DiffContent::Empty));
            } else {
                assert!(matches!(diff, Err(GitError::Unavailable(_))), "{diff:?}");
            }
        }
        assert!(!root.join("helper-ran").exists());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn round18_conversion_config_matches_native_git() {
    use crate::GitError;
    use tauminus_domain::{
        ProjectId,
        git_status::{DiffContent, DiffScope, RefreshTrigger},
    };

    let repo = SavedGitFixture::new("r18-conversion").await;
    let root = &repo.root;
    repo.git(&["config", "core.autocrlf", "true"]).await;
    let config_path = root.join(".git/config");
    let original_config = std::fs::read_to_string(&config_path).unwrap();
    let file = root.join("norm.txt");
    std::fs::write(&file, b"before\r\n").unwrap();
    repo.git(&["add", "norm.txt"]).await;
    repo.git(&["commit", "-qm", "base"]).await;
    assert_eq!(repo.git(&["show", "HEAD:norm.txt"]).await, b"before\n");
    std::fs::File::open(&file)
        .unwrap()
        .set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1))
        .unwrap();

    let git = &repo.git;
    let scope = &repo.scope;
    let id = ProjectId::home();
    for (autocrlf, encodings, clean) in [
        ("", " = \"\"", Some(false)),
        ("2", r#" = "UTF-8\tSHIFT-JIS""#, Some(true)),
        ("maybe", " = \"\"", None),
        ("false", "", None),
    ] {
        std::fs::write(
            &config_path,
            format!("{original_config}\n[core]\n autocrlf = {autocrlf}\n checkRoundtripEncoding{encodings}\n"),
        )
        .unwrap();
        let native_status = tokio::process::Command::new("git")
            .current_dir(root)
            .args(["--no-optional-locks", "status", "--porcelain"])
            .output()
            .await
            .unwrap();
        assert_eq!(
            native_status.status.code(),
            Some(if clean.is_some() { 0 } else { 128 })
        );

        let status = git.status(&id, scope, RefreshTrigger::Manual).await;
        if let Some(clean) = clean {
            assert_eq!(native_status.stdout.is_empty(), clean, "{native_status:?}");
            assert_eq!(status.unwrap().status.entries.is_empty(), clean);
        } else {
            assert!(
                matches!(status, Err(GitError::Unavailable(_))),
                "{status:?}"
            );
        }
        for diff_scope in [DiffScope::Unstaged, DiffScope::Head] {
            let diff = git.diff(&id, scope, "norm.txt", diff_scope).await;
            if let Some(clean) = clean {
                assert_eq!(matches!(diff.unwrap().content, DiffContent::Empty), clean);
            } else {
                assert!(matches!(diff, Err(GitError::Unavailable(_))), "{diff:?}");
            }
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn round17_global_autocrlf_and_repo_override_preserve_clean_reads() {
    use tauminus_domain::{
        ProjectId,
        git_status::{DiffContent, DiffScope, RefreshTrigger},
    };

    let repo = SavedGitFixture::new("r17-autocrlf").await;
    let root = &repo.root;
    let home = &repo.home;
    let global = home.join(".gitconfig");
    std::fs::write(&global, "[core]\n autocrlf = true\n").unwrap();
    let file = root.join("norm.txt");
    std::fs::write(&file, b"before\r\n").unwrap();
    for args in [&["add", "norm.txt"][..], &["commit", "-qm", "normalized"]] {
        let out = tokio::process::Command::new("git")
            .env("GIT_CONFIG_GLOBAL", &global)
            .current_dir(root)
            .args(args)
            .output()
            .await
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    }
    assert_eq!(repo.git(&["show", "HEAD:norm.txt"]).await, b"before\n");
    let git = &repo.git;
    let scope = &repo.scope;
    let id = ProjectId::home();

    for override_global in [false, true] {
        if override_global {
            repo.git(&["config", "--local", "core.autocrlf", "false"])
                .await;
        }
        std::fs::File::open(&file)
            .unwrap()
            .set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1))
            .unwrap();
        let status = git
            .status(&id, scope, RefreshTrigger::Manual)
            .await
            .unwrap();
        if override_global {
            let [entry] = status.status.entries.as_slice() else {
                panic!("expected one modified path: {status:?}");
            };
            assert_eq!(entry.path, "norm.txt");
            assert!(!entry.staged);
            assert_eq!(
                entry.state,
                tauminus_domain::git_status::GitFileState::Modified
            );
        } else {
            assert!(status.status.entries.is_empty(), "{status:?}");
        }
        for diff_scope in [DiffScope::Head, DiffScope::Unstaged] {
            let diff = git.diff(&id, scope, "norm.txt", diff_scope).await.unwrap();
            assert_eq!(
                matches!(diff.content, DiffContent::Empty),
                !override_global,
                "{diff:?}"
            );
        }

        // Staged removal with the file still present exercises the private comparison index.
        repo.git(&["rm", "--cached", "-f", "norm.txt"]).await;
        let diff = git
            .diff(&id, scope, "norm.txt", DiffScope::Head)
            .await
            .unwrap();
        assert_eq!(
            matches!(diff.content, DiffContent::Empty),
            !override_global,
            "{diff:?}"
        );
        repo.git(&["reset", "-q", "HEAD", "--", "norm.txt"]).await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn round17_status_refuses_a_clean_filter_on_byte_identical_tracked_content() {
    use crate::GitError;
    use tauminus_domain::{ProjectId, git_status::RefreshTrigger};

    let repo = SavedGitFixture::new("r17-clean-filter").await;
    let root = &repo.root;
    let home = &repo.home;
    repo.git(&["config", "core.autocrlf", "false"]).await;
    let file = root.join("norm.txt");
    std::fs::write(&file, b"lowercase\n").unwrap();
    repo.git(&["add", "norm.txt"]).await;
    repo.git(&["commit", "-qm", "base"]).await;
    std::fs::write(
        root.join(".git/external-attributes"),
        "norm.txt filter=upper\n",
    )
    .unwrap();
    let config = home.join(".gitconfig");
    std::fs::write(
        &config,
        "[core]\n attributesFile = .git/external-attributes\n[filter \"upper\"]\n clean = touch helper-ran && tr '[:lower:]' '[:upper:]'\n",
    )
    .unwrap();
    std::fs::File::open(&file)
        .unwrap()
        .set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1))
        .unwrap();
    for (clean, expected) in [
        (
            "filter.upper.clean=tr '[:lower:]' '[:upper:]'",
            b" M norm.txt\n".as_slice(),
        ),
        ("filter.upper.clean=", b"".as_slice()),
    ] {
        let out = tokio::process::Command::new("git")
            .env("GIT_CONFIG_GLOBAL", &config)
            .current_dir(root)
            .args([
                "-c",
                clean,
                "--no-optional-locks",
                "status",
                "--porcelain",
                "--",
                "norm.txt",
            ])
            .output()
            .await
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(out.stdout, expected);
    }
    let git = &repo.git;
    let scope = &repo.scope;
    let result = git
        .status(&ProjectId::home(), scope, RefreshTrigger::Manual)
        .await;
    assert!(!root.join("helper-ran").exists());
    assert!(
        matches!(result, Err(GitError::Unavailable(message)) if message.contains("clean filters"))
    );
}

#[cfg(unix)]
fn git_241_wrapper(home: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt as _;

    let wrapper = home.join("bin/git");
    std::fs::create_dir(home.join("bin")).unwrap();
    std::fs::write(
        &wrapper,
        r#"#!/bin/sh
PATH=${PATH#*:}; export PATH
attributes="$HOME/system-gitattributes"
if test -d "$HOME/prefix"; then
    attributes="$HOME/prefix/etc/gitattributes"
fi
case "$*" in
    *" --exec-path")
        printf "%s/libexec/git-core\n" "$HOME/prefix"
        exit 0 ;;
    *" var GIT_ATTR_SYSTEM"|*" var GIT_CONFIG_GLOBAL")
        printf 'usage: git var (-l | <variable>)\n' >&2
        exit 129 ;;
    *" --version")
        printf 'git version 2.41.0\n'
        exit 0 ;;
esac
if test "$GIT_ATTR_NOSYSTEM" != 1 && test -f "$attributes"; then
    export GIT_ATTR_SYSTEM="$attributes"
    # Git var reports the path but Git does not use it as an override.
    # The fixture has no user attributes, so use their slot for system rules.
    for arg do
        shift
        case "$arg" in
            core.attributesFile=*) arg="core.attributesFile=$GIT_ATTR_SYSTEM" ;;
        esac
        set -- "$@" "$arg"
    done
fi
case "$*" in
    *" check-attr -z diff text crlf ident eol working-tree-encoding -- x.dat")
        if test -f "$HOME/comparison-gitattributes"; then
            phase=before
            if test -f "$HOME/comparison-index"; then phase=after; fi
            git "$@" > "$HOME/attributes-$phase" || exit $?
            exec cat "$HOME/attributes-$phase"
        fi
        git "$@" || exit $?
        printf "x.dat diff=opaque\n" > "$attributes"
        exit $? ;;
    *" diff "*" --numstat"*" -- x.dat")
        if test -f "$HOME/comparison-gitattributes"; then
            printf '%s\n' "${GIT_INDEX_FILE##*/}" > "$HOME/comparison-index" || exit $?
            cp "$attributes" "$attributes.original" || exit $?
            cp "$HOME/comparison-gitattributes" "$attributes" || exit $?
            git "$@"
            status=$?
            mv "$attributes.original" "$attributes" || exit $?
            exit "$status"
        fi ;;
esac
exec git "$@"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn round20_git_241_rejects_a_mid_diff_system_attributes_change() {
    use crate::GitError;
    use tauminus_domain::{ProjectId, git_status::DiffScope};

    for (pinned, compare_blob) in [(false, false), (true, false), (false, true)] {
        let repo = SavedGitFixture::new(&format!("r20-git241-{pinned}-{compare_blob}")).await;
        let root = &repo.root;
        let home = &repo.home;
        let attributes = if pinned {
            std::fs::create_dir_all(home.join("prefix/etc")).unwrap();
            home.join("prefix/etc/gitattributes")
        } else {
            home.join("system-gitattributes")
        };
        let file = root.join("x.dat");
        std::fs::write(&file, "before\n").unwrap();
        repo.git(&["add", "x.dat"]).await;
        repo.git(&["commit", "-qm", "base"]).await;
        if compare_blob {
            repo.git(&["rm", "--cached", "x.dat"]).await;
        }
        std::fs::write(&file, "after\n").unwrap();
        repo.git(&["config", "diff.original.binary", "true"]).await;
        repo.git(&["config", "diff.opaque.binary", "true"]).await;
        std::fs::write(&attributes, "x.dat diff=original\n").unwrap();
        git_241_wrapper(home);
        let git = &repo.git;
        let scope = &repo.scope;
        let result = git
            .diff(&ProjectId::home(), scope, "x.dat", DiffScope::Head)
            .await;
        assert_eq!(
            std::fs::read_to_string(&attributes).unwrap(),
            "x.dat diff=opaque\n"
        );
        let expected = if pinned {
            "remote repository directory or attribute policy changed during operation"
        } else {
            "Git system attributes changed during comparison"
        };
        assert!(
            matches!(&result, Err(GitError::Unavailable(message)) if message == expected),
            "pinned={pinned}, compare_blob={compare_blob}: {result:?}"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn git_241_rejects_a_transient_set_rule() {
    assert_git_241_sentinel_comparison("diff=set", "diff", "diff.set.binary", "true").await;
}

#[cfg(unix)]
#[tokio::test]
async fn git_241_rejects_a_transient_unset_rule() {
    assert_git_241_sentinel_comparison("-diff", "diff=unset", "diff.unset.binary", "false").await;
}

#[cfg(unix)]
async fn assert_git_241_sentinel_comparison(
    original: &str,
    temporary: &str,
    config: &str,
    binary: &str,
) {
    use crate::GitError;
    use tauminus_domain::{ProjectId, git_status::DiffScope};

    for compare_blob in [false, true] {
        let repo = SavedGitFixture::new(&format!("r21-git241-{original}-{compare_blob}")).await;
        let root = &repo.root;
        let home = &repo.home;
        let attributes = home.join("system-gitattributes");
        let alternate = home.join("comparison-gitattributes");
        let file = root.join("x.dat");
        std::fs::write(&file, "before\n").unwrap();
        repo.git(&["add", "x.dat"]).await;
        repo.git(&["commit", "-qm", "base"]).await;
        if compare_blob {
            repo.git(&["rm", "--cached", "x.dat"]).await;
        }
        std::fs::write(&file, "after\n").unwrap();
        repo.git(&["config", config, binary]).await;

        let original_rule = format!("x.dat {original}\n");
        std::fs::write(&attributes, &original_rule).unwrap();
        std::fs::write(&alternate, format!("x.dat {temporary}\n")).unwrap();
        let repo_ref = &repo;
        let check_attrs = |file: &std::path::Path| {
            let config = format!("core.attributesFile={}", file.display());
            async move {
                repo_ref
                    .git(&[
                        "-c",
                        &config,
                        "check-attr",
                        "-z",
                        "diff",
                        "text",
                        "crlf",
                        "ident",
                        "eol",
                        "working-tree-encoding",
                        "--",
                        "x.dat",
                    ])
                    .await
            }
        };
        let expected = check_attrs(&attributes).await;
        assert_eq!(expected, check_attrs(&alternate).await);

        git_241_wrapper(home);
        let git = &repo.git;
        let scope = &repo.scope;
        let result = git
            .diff(&ProjectId::home(), scope, "x.dat", DiffScope::Head)
            .await;
        assert_eq!(std::fs::read_to_string(&attributes).unwrap(), original_rule);
        assert_eq!(
            std::fs::read(home.join("attributes-before")).unwrap(),
            expected
        );
        assert!(
            matches!(result, Err(GitError::Unavailable(_))),
            "compare_blob={compare_blob}: {result:?}"
        );
        assert!(!home.join("comparison-index").exists());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn round17_git_241_supports_git_changes_with_system_attributes() {
    use crate::GitError;
    use tauminus_domain::{
        ProjectId,
        git_status::{DiffContent, DiffScope, DiffStats, GitFileState, RefreshTrigger},
    };

    let repo = SavedGitFixture::new("r17-git241").await;
    let root = &repo.root;
    let home = &repo.home;
    repo.git(&["config", "core.autocrlf", "false"]).await;
    let norm = root.join("norm.txt");
    std::fs::write(&norm, b"before\r\n").unwrap();
    std::fs::write(root.join("clean.txt"), b"lowercase\n").unwrap();
    repo.git(&["add", "norm.txt", "clean.txt"]).await;
    repo.git(&["commit", "-qm", "base"]).await;
    std::fs::write(&norm, b"after\r\n").unwrap();

    git_241_wrapper(home);

    let git = &repo.git;
    let scope = &repo.scope;
    let id = ProjectId::home();
    let paths = ["norm.txt".into()];
    let status = git
        .status(&id, scope, RefreshTrigger::Manual)
        .await
        .unwrap();
    assert!(status.status.entries.iter().any(|entry| {
        entry.path == "norm.txt" && !entry.staged && entry.state == GitFileState::Modified
    }));
    let diff = git
        .diff(&id, scope, "norm.txt", DiffScope::Head)
        .await
        .unwrap();
    assert!(
        matches!(diff.content, DiffContent::Patch { .. }),
        "{diff:?}"
    );

    git.stage(&id, scope, &paths).await.unwrap();
    assert_eq!(repo.git(&["show", ":norm.txt"]).await, b"after\r\n");
    git.unstage(&id, scope, &paths).await.unwrap();
    assert_eq!(repo.git(&["show", ":norm.txt"]).await, b"before\r\n");
    git.stage(&id, scope, &paths).await.unwrap();
    let commit = git.commit(&id, scope, "ordinary change").await.unwrap();
    assert_eq!(commit.summary, "ordinary change");
    assert_eq!(repo.git(&["show", "HEAD:norm.txt"]).await, b"after\r\n");

    // Changing only the system policy makes the existing CRLF blob differ.
    let attributes = home.join("system-gitattributes");
    std::fs::write(&attributes, "norm.txt text\n").unwrap();
    std::fs::File::open(&norm)
        .unwrap()
        .set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1))
        .unwrap();
    let status = git
        .status(&id, scope, RefreshTrigger::Manual)
        .await
        .unwrap();
    assert!(status.status.entries.iter().any(|entry| {
        entry.path == "norm.txt" && !entry.staged && entry.state == GitFileState::Modified
    }));
    for comparison in [DiffScope::Head, DiffScope::Unstaged] {
        let diff = git.diff(&id, scope, "norm.txt", comparison).await.unwrap();
        assert!(
            matches!(
                diff.content,
                DiffContent::Patch {
                    stats: DiffStats {
                        additions: 1,
                        deletions: 1,
                        binary: false,
                    },
                    ..
                }
            ),
            "{comparison:?}: {diff:?}"
        );
    }

    std::fs::write(&attributes, "clean.txt filter=normalize\n").unwrap();
    std::fs::write(
        home.join(".gitconfig"),
        "[filter \"normalize\"]\n clean = touch helper-ran && tr '[:lower:]' '[:upper:]'\n",
    )
    .unwrap();
    let status = git.status(&id, scope, RefreshTrigger::Manual).await;
    assert!(
        matches!(status, Err(GitError::Unavailable(ref message)) if message.contains("clean filters")),
        "{status:?}"
    );
    for comparison in [DiffScope::Head, DiffScope::Unstaged] {
        let diff = git.diff(&id, scope, "clean.txt", comparison).await;
        assert!(
            matches!(diff, Err(GitError::Unavailable(ref message)) if message.contains("clean filters")),
            "{comparison:?}: {diff:?}"
        );
    }
    assert!(!root.join("helper-ran").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn round15_external_attributes_require_active_clean_filters() {
    use crate::GitError;
    use tauminus_domain::{
        ProjectId,
        git_status::{DiffScope, RefreshTrigger},
    };

    let repo = SavedGitFixture::new("external-clean-filter").await;
    let root = &repo.root;
    let home = &repo.home;
    let attributes = root.join(".git/external-attributes");
    std::fs::write(root.join("norm.txt"), "HELLO\n").unwrap();
    repo.git(&["add", "norm.txt"]).await;
    repo.git(&["commit", "-qm", "base"]).await;
    std::fs::write(&attributes, "norm.txt filter=normalize\n").unwrap();
    std::fs::write(
        home.join(".gitconfig"),
        "[core]\n attributesFile = .git/external-attributes\n[filter \"normalize\"]\n clean = touch helper-ran && tr '[:lower:]' '[:upper:]'\n",
    )
    .unwrap();
    std::fs::write(root.join("norm.txt"), "hello\n").unwrap();
    let git = &repo.git;
    let scope = &repo.scope;
    let id = ProjectId::home();
    let native = tokio::process::Command::new("git")
        .env("GIT_CONFIG_GLOBAL", home.join(".gitconfig"))
        .arg("-C")
        .arg(root)
        .args(["-c", "filter.normalize.clean=tr '[:lower:]' '[:upper:]'"])
        .args([
            "--no-optional-locks",
            "status",
            "--porcelain",
            "--",
            "norm.txt",
        ])
        .output()
        .await
        .unwrap();
    assert!(native.status.success(), "{native:?}");
    assert!(native.stdout.is_empty(), "{native:?}");
    for symlink in [false, true] {
        if symlink {
            let target = attributes.with_extension("real");
            std::fs::rename(&attributes, &target).unwrap();
            std::os::unix::fs::symlink(target, &attributes).unwrap();
        }
        let status = git.status(&id, scope, RefreshTrigger::Manual).await;
        let unstaged = git.diff(&id, scope, "norm.txt", DiffScope::Unstaged).await;
        let head = git.diff(&id, scope, "norm.txt", DiffScope::Head).await;
        assert!(!root.join("helper-ran").exists());
        assert!(
            matches!(status, Err(GitError::Unavailable(_))),
            "{status:?}"
        );
        assert!(
            matches!(unstaged, Err(GitError::Unavailable(_))),
            "{unstaged:?}"
        );
        assert!(matches!(head, Err(GitError::Unavailable(_))), "{head:?}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn round15_explicit_null_attributes_keeps_text_diffs() {
    use tauminus_domain::{
        ProjectId,
        git_status::{DiffContent, DiffScope},
    };

    let repo = SavedGitFixture::new("null-attributes").await;
    let root = &repo.root;
    let null = "/dev/null";
    repo.git(&["config", "core.attributesFile", null]).await;
    std::fs::write(root.join("file.txt"), "before\n").unwrap();
    repo.git(&["add", "file.txt"]).await;
    repo.git(&["commit", "-qm", "base"]).await;
    std::fs::write(root.join("file.txt"), "after\n").unwrap();
    let git = &repo.git;
    let scope = &repo.scope;
    let diff = git
        .diff(&ProjectId::home(), scope, "file.txt", DiffScope::Head)
        .await
        .unwrap();
    assert!(matches!(diff.content, DiffContent::Patch { ref hunks, .. } if !hunks.is_empty()));
}

#[cfg(unix)]
#[tokio::test]
async fn git_241_refuses_ambiguous_system_unset_but_accepts_a_binary_driver() {
    use crate::GitError;
    use tauminus_domain::{
        ProjectId,
        git_status::{DiffContent, DiffScope},
    };

    let repo = SavedGitFixture::new("git241-system-unset").await;
    let paths = ["literal.dat", "negative.dat"];
    for path in paths {
        std::fs::write(repo.root.join(path), "before\n").unwrap();
    }
    repo.git(&["add", "."]).await;
    repo.git(&["commit", "-qm", "base"]).await;
    for path in paths {
        std::fs::write(repo.root.join(path), "after\n").unwrap();
    }
    let system = repo.home.join("system-gitattributes");
    std::fs::write(&system, "literal.dat diff=unset\nnegative.dat -diff\n").unwrap();
    let attributes = format!("core.attributesFile={}", system.display());
    assert_eq!(
        repo.git(&[
            "-c",
            &attributes,
            "check-attr",
            "diff",
            "--",
            paths[0],
            paths[1]
        ])
        .await,
        b"literal.dat: diff: unset\nnegative.dat: diff: unset\n"
    );
    repo.git(&["config", "diff.unset.binary", "false"]).await;
    assert_eq!(
        repo.git(&["-c", &attributes, "diff", "--numstat", "HEAD"])
            .await,
        b"1\t1\tliteral.dat\n-\t-\tnegative.dat\n"
    );
    git_241_wrapper(&repo.home);
    for recreated in [false, true] {
        if recreated {
            repo.git(&["rm", "--cached", "--", paths[0], paths[1]])
                .await;
        }
        for policy in ["false", "auto", "true"] {
            repo.git(&["config", "diff.unset.binary", policy]).await;
            for path in paths {
                let result = repo
                    .git
                    .diff(&ProjectId::home(), &repo.scope, path, DiffScope::Head)
                    .await;
                if policy == "true" {
                    assert!(
                        matches!(&result, Ok(diff) if matches!(diff.content, DiffContent::Binary { .. })),
                        "{path}, recreated={recreated}, policy={policy}: {result:?}"
                    );
                } else {
                    assert!(
                        matches!(result, Err(GitError::Unavailable(_))),
                        "{path}, recreated={recreated}, policy={policy}: {result:?}"
                    );
                }
            }
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn git_241_preserves_committed_named_unset_and_negative_diff() {
    use tauminus_domain::{
        ProjectId,
        git_status::{DiffContent, DiffScope, DiffStats},
    };

    let repo = SavedGitFixture::new("git241-committed-unset").await;
    std::fs::write(
        repo.root.join(".gitattributes"),
        "literal.dat diff=unset\nnegative.dat -diff\n",
    )
    .unwrap();
    for path in ["literal.dat", "negative.dat"] {
        std::fs::write(repo.root.join(path), "before\n").unwrap();
    }
    repo.git(&["add", "."]).await;
    repo.git(&["commit", "-qm", "base"]).await;
    repo.git(&["config", "diff.unset.binary", "false"]).await;
    for path in ["literal.dat", "negative.dat"] {
        std::fs::write(repo.root.join(path), "after\n").unwrap();
    }
    assert_eq!(
        repo.git(&["diff", "--numstat", "HEAD"]).await,
        b"1\t1\tliteral.dat\n-\t-\tnegative.dat\n"
    );
    // Even an opposite lower-precedence rule must leave Git's repository
    // interpretation intact when both effective attributes print "unset".
    std::fs::write(
        repo.home.join("system-gitattributes"),
        "literal.dat -diff\nnegative.dat diff=unset\n",
    )
    .unwrap();
    git_241_wrapper(&repo.home);
    for recreated in [false, true] {
        if recreated {
            repo.git(&["rm", "--cached", "--", "literal.dat", "negative.dat"])
                .await;
        }
        for (path, binary) in [("literal.dat", false), ("negative.dat", true)] {
            let diff = repo
                .git
                .diff(&ProjectId::home(), &repo.scope, path, DiffScope::Head)
                .await
                .unwrap();
            match &diff.content {
                DiffContent::Binary { .. } if binary => (),
                DiffContent::Patch {
                    hunks,
                    stats:
                        DiffStats {
                            additions: 1,
                            deletions: 1,
                            binary: false,
                        },
                } if !binary && !hunks.is_empty() => (),
                other => panic!("{path}, recreated={recreated}: {other:?}"),
            }
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn git_241_handles_auto_drivers_and_config_precedence() {
    use tauminus_domain::{
        ProjectId,
        git_status::{DiffContent, DiffScope},
    };

    let repo = SavedGitFixture::new("git241-auto").await;
    std::fs::write(repo.root.join(".gitattributes"), "*.dat diff=chosen\n").unwrap();
    for path in ["ordinary.txt", "text.dat", "data.dat"] {
        std::fs::write(repo.root.join(path), b"before\n").unwrap();
    }
    repo.git(&["add", "."]).await;
    repo.git(&["commit", "-qm", "base"]).await;
    for path in ["ordinary.txt", "text.dat"] {
        std::fs::write(repo.root.join(path), b"after\n").unwrap();
    }
    std::fs::write(repo.root.join("data.dat"), b"after\0\n").unwrap();
    repo.git(&["config", "diff.unused.binary", "auto"]).await;
    repo.git(&["config", "diff.chosen.binary", "true"]).await;
    repo.git(&["config", "--add", "diff.chosen.binary", "AUTO"])
        .await;
    git_241_wrapper(&repo.home);
    for (path, binary) in [
        ("ordinary.txt", false),
        ("text.dat", false),
        ("data.dat", true),
    ] {
        let stats = repo.git(&["diff", "--numstat", "HEAD", "--", path]).await;
        assert_eq!(stats.starts_with(b"-\t-\t"), binary);
        let diff = repo
            .git
            .diff(&ProjectId::home(), &repo.scope, path, DiffScope::Head)
            .await
            .unwrap();
        if binary {
            assert!(
                matches!(diff.content, DiffContent::Binary { .. }),
                "{diff:?}"
            );
        } else {
            assert!(
                matches!(diff.content, DiffContent::Patch { ref hunks, .. } if !hunks.is_empty()),
                "{diff:?}"
            );
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn round15_unset_driver_and_negative_diff_keep_distinct_meanings() {
    use tauminus_domain::{
        ProjectId,
        git_status::{DiffContent, DiffScope, DiffStats},
    };

    let repo = SavedGitFixture::new("unset-driver").await;
    let root = &repo.root;
    std::fs::write(
        root.join(".git/external-attributes"),
        "literal.dat diff=unset\nnegative.dat -diff\n",
    )
    .unwrap();
    let paths = ["literal.dat", "negative.dat"];
    for path in paths {
        std::fs::write(root.join(path), "before\n").unwrap();
    }
    repo.git(&["add", "."]).await;
    repo.git(&["commit", "-qm", "base"]).await;
    repo.git(&["config", "diff.unset.binary", "false"]).await;
    repo.git(&["config", "core.attributesFile", ".git/external-attributes"])
        .await;
    for path in paths {
        std::fs::write(root.join(path), "after\n").unwrap();
    }
    let git = &repo.git;
    let scope = &repo.scope;
    let id = ProjectId::home();
    for recreated in [false, true] {
        if recreated {
            repo.git(&["rm", "--cached", "-f", "--", "literal.dat", "negative.dat"])
                .await;
        }
        let literal = git
            .diff(&id, scope, "literal.dat", DiffScope::Head)
            .await
            .unwrap();
        assert!(
            matches!(literal.content, DiffContent::Patch { ref hunks, stats: DiffStats { additions: 1, deletions: 1, binary: false } } if !hunks.is_empty()),
            "recreated={recreated}: {literal:?}"
        );
        let negative = git
            .diff(&id, scope, "negative.dat", DiffScope::Head)
            .await
            .unwrap();
        assert!(
            matches!(negative.content, DiffContent::Binary { .. }),
            "recreated={recreated}: {negative:?}"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn round14_external_attributes_keep_binary_diffs_and_disable_helpers() {
    use crate::GitError;
    use tauminus_domain::{
        ProjectId,
        git_status::{DiffContent, DiffScope, DiffStats},
    };

    let repo = SavedGitFixture::new("external-binary").await;
    let root = &repo.root;
    let attributes = root.join(".git/external-attributes");
    std::fs::write(root.join("data.dat"), "plain text before\n").unwrap();
    repo.git(&["add", "data.dat"]).await;
    repo.git(&["commit", "-qm", "base"]).await;
    std::fs::write(root.join("data.dat"), "plain text staged\n").unwrap();
    repo.git(&["add", "data.dat"]).await;
    std::fs::write(root.join("data.dat"), "plain text after\n").unwrap();
    let git_dir = repo.git(&["rev-parse", "--absolute-git-dir"]).await;
    let git_dir = std::str::from_utf8(&git_dir).unwrap().trim();
    std::fs::write(
        repo.home.join(".gitconfig"),
        format!("[includeIf \"gitdir:{git_dir}\"]\n path = external.gitconfig\n"),
    )
    .unwrap();
    std::fs::write(
        repo.home.join("external.gitconfig"),
        "[core]\n attributesFile = .git/external-attributes\n",
    )
    .unwrap();
    for (key, value) in [
        ("diff.opaque.binary", "true"),
        ("diff.opaque.command", "touch helper-ran"),
        ("diff.opaque.textconv", "touch helper-ran"),
        ("filter.opaque.clean", "touch helper-ran"),
        ("diff.external", "touch helper-ran"),
    ] {
        repo.git(&["config", key, value]).await;
    }
    let git = &repo.git;
    let scope = &repo.scope;
    let id = ProjectId::home();
    for rule in ["*.dat -diff\n", "*.dat diff=opaque\n"] {
        std::fs::write(&attributes, rule).unwrap();
        for diff_scope in [DiffScope::Head, DiffScope::Staged, DiffScope::Unstaged] {
            let diff = git.diff(&id, scope, "data.dat", diff_scope).await.unwrap();
            assert_eq!(
                diff.content,
                DiffContent::Binary {
                    stats: DiffStats {
                        additions: 0,
                        deletions: 0,
                        binary: true
                    }
                },
                "{rule} {diff_scope:?}"
            );
            assert!(!root.join("helper-ran").exists());
        }
    }
    std::fs::remove_file(&attributes).unwrap();
    {
        std::os::unix::fs::symlink(root.join("data.dat"), &attributes).unwrap();
        assert!(matches!(
            git.diff(&id, scope, "data.dat", DiffScope::Unstaged).await,
            Err(GitError::Unavailable(_))
        ));
        std::fs::remove_file(&attributes).unwrap();
    }
    std::fs::create_dir(&attributes).unwrap();
    assert!(matches!(
        git.diff(&id, scope, "data.dat", DiffScope::Unstaged).await,
        Err(GitError::Unavailable(_))
    ));
    std::fs::remove_dir(&attributes).unwrap();
    std::fs::remove_file(repo.home.join(".gitconfig")).unwrap();
    let xdg = repo.home.join("xdg/git");
    std::fs::create_dir_all(&xdg).unwrap();
    std::fs::write(xdg.join("attributes"), "*.dat -diff\n").unwrap();
    repo.git(&["rm", "--cached", "-f", "data.dat"]).await;
    let diff = git
        .diff(&id, scope, "data.dat", DiffScope::Head)
        .await
        .unwrap();
    assert_eq!(
        diff.content,
        DiffContent::Binary {
            stats: DiffStats {
                additions: 0,
                deletions: 0,
                binary: true
            }
        }
    );
    assert!(!root.join("helper-ran").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn round14_literal_driver_names_preserve_ordinary_patches() {
    use tauminus_domain::{
        ProjectId,
        git_status::{DiffContent, DiffScope, DiffStats},
    };

    let repo = SavedGitFixture::new("literal-driver").await;
    let root = &repo.root;
    let attributes = root.join(".git/external-attributes");
    std::fs::write(
        root.join(".gitattributes"),
        "*.one diff=unspecified\n*.two diff=set\nforced.txt diff\n",
    )
    .unwrap();
    let paths = ["file.one", "file.two", "plain.txt", "forced.txt"];
    for path in paths {
        std::fs::write(root.join(path), "plain text before\n").unwrap();
    }
    repo.git(&["add", "."]).await;
    repo.git(&["commit", "-qm", "base"]).await;
    repo.git(&["config", "core.attributesFile", ".git/external-attributes"])
        .await;
    for path in paths {
        std::fs::write(root.join(path), "plain text staged\n").unwrap();
    }
    repo.git(&["add", "file.one", "file.two", "plain.txt", "forced.txt"])
        .await;
    for path in paths {
        std::fs::write(root.join(path), "plain text after\n").unwrap();
    }
    let untracked = ["new.one", "new.two", "new.txt"];
    for path in untracked {
        std::fs::write(root.join(path), "plain untracked text\n").unwrap();
    }
    std::fs::write(
        repo.home.join(".gitconfig"),
        "[diff \"unspecified\"]\n binary = true\n[diff \"set\"]\n binary = true\n",
    )
    .unwrap();
    let git = &repo.git;
    let scope = &repo.scope;
    let id = ProjectId::home();
    for diff_scope in [DiffScope::Staged, DiffScope::Unstaged, DiffScope::Head] {
        let extra: &[&str] = if diff_scope == DiffScope::Staged {
            &[]
        } else {
            &untracked
        };
        for path in paths.into_iter().chain(extra.iter().copied()) {
            let diff = git.diff(&id, scope, path, diff_scope).await.unwrap();
            if matches!(path, "plain.txt" | "forced.txt" | "new.txt") {
                assert!(
                    matches!(diff.content, DiffContent::Patch { ref hunks, .. } if !hunks.is_empty()),
                    "{path}: {diff:?}"
                );
            } else {
                assert_eq!(
                    diff.content,
                    DiffContent::Binary {
                        stats: DiffStats {
                            additions: 0,
                            deletions: 0,
                            binary: true
                        }
                    },
                    "{path} {diff_scope:?}"
                );
            }
        }
        if diff_scope == DiffScope::Unstaged {
            let mut remove = vec!["rm", "--cached", "-f", "--"];
            remove.extend(paths);
            repo.git(&remove).await;
        }
    }
    for driver in ["unspecified", "set"] {
        std::fs::write(&attributes, format!("plain.txt diff={driver}\n")).unwrap();
        let diff = git
            .diff(&id, scope, "plain.txt", DiffScope::Head)
            .await
            .unwrap();
        assert!(
            matches!(diff.content, DiffContent::Binary { .. }),
            "{diff:?}"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn round12_recreated_text_uses_named_binary_diff_driver() {
    use tauminus_domain::{
        ProjectId,
        git_status::{DiffContent, DiffScope, DiffStats},
    };

    let repo = SavedGitFixture::new("binary-driver").await;
    let root = &repo.root;
    let home = &repo.home;
    std::fs::write(root.join(".gitattributes"), "*.dat diff=opaque\n").unwrap();
    std::fs::write(root.join("data.dat"), "plain text before\n").unwrap();
    repo.git(&["add", ".gitattributes", "data.dat"]).await;
    repo.git(&["commit", "-qm", "base"]).await;
    repo.git(&["rm", "--cached", "data.dat"]).await;
    std::fs::write(root.join("data.dat"), "plain text after\n").unwrap();
    std::fs::write(
        home.join(".gitconfig"),
        "[diff \"opaque\"]\n binary = true\n",
    )
    .unwrap();
    let git = &repo.git;
    let scope = &repo.scope;
    let diff = git
        .diff(&ProjectId::home(), scope, "data.dat", DiffScope::Head)
        .await
        .unwrap();
    assert!(
        matches!(
            diff.content,
            DiffContent::Binary {
                stats: DiffStats {
                    additions: 0,
                    deletions: 0,
                    binary: true
                }
            }
        ),
        "{diff:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn round13_binary_driver_applies_to_all_diff_scopes() {
    use std::os::unix::fs::PermissionsExt as _;
    use tauminus_domain::{
        ProjectId,
        git_status::{DiffContent, DiffScope, DiffStats},
    };

    let repo = SavedGitFixture::new("binary-all-scopes").await;
    let root = &repo.root;
    let home = &repo.home;
    std::fs::write(
        root.join(".gitattributes"),
        "*.dat diff=opaque\n*.raw -diff\n",
    )
    .unwrap();
    std::fs::write(root.join("data.dat"), "plain text before\n").unwrap();
    repo.git(&["add", ".gitattributes", "data.dat"]).await;
    repo.git(&["commit", "-qm", "base"]).await;
    std::fs::write(root.join("data.dat"), "plain text staged\n").unwrap();
    repo.git(&["add", "data.dat"]).await;
    std::fs::write(root.join("data.dat"), "plain text unstaged\n").unwrap();
    std::fs::write(root.join("new.dat"), "untracked text\n").unwrap();
    std::fs::write(root.join("new.raw"), "untracked text\n").unwrap();

    let helper = root.join(".git/diff-helper");
    let marker = root.join("helper-ran");
    std::fs::write(&helper, "#!/bin/sh\ntouch helper-ran\n").unwrap();
    std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(
        home.join(".gitconfig"),
        "[diff \"opaque\"]\n binary = true\n command = ./.git/diff-helper\n textconv = ./.git/diff-helper\n",
    )
    .unwrap();
    let git = &repo.git;
    let scope = &repo.scope;
    let id = ProjectId::home();
    let mut failures = Vec::new();
    for (path, diff_scope) in [
        ("data.dat", DiffScope::Head),
        ("data.dat", DiffScope::Staged),
        ("data.dat", DiffScope::Unstaged),
        ("new.dat", DiffScope::Head),
        ("new.dat", DiffScope::Unstaged),
        ("new.raw", DiffScope::Head),
        ("new.raw", DiffScope::Unstaged),
    ] {
        let diff = git.diff(&id, scope, path, diff_scope).await.unwrap();
        if diff.content
            != (DiffContent::Binary {
                stats: DiffStats {
                    binary: true,
                    ..DiffStats::default()
                },
            })
        {
            failures.push((diff_scope, diff));
        }
    }
    assert!(!marker.exists());
    assert!(failures.is_empty(), "{failures:#?}");
    assert_eq!(
        git.diff(&id, scope, "new.dat", DiffScope::Staged)
            .await
            .unwrap()
            .content,
        DiffContent::Empty
    );
}

#[cfg(unix)]
#[tokio::test]
async fn round7_saved_git_large_recreated_file_uses_the_private_comparison() {
    use tauminus_domain::{
        ProjectId,
        git_status::{DiffContent, DiffScope, DiffStats},
    };
    let repo = SavedGitFixture::new("blob").await;
    let id = ProjectId::home();
    let path = "nested/file with spaces";
    std::fs::create_dir(repo.root.join("nested")).unwrap();
    let old = "a".repeat(1023) + "\n";
    let new = "b".repeat(1023) + "\n";
    let body = old.repeat(130 * 1024);
    let file = repo.root.join(path);
    std::fs::write(&file, body).unwrap();
    repo.git(&["add", path]).await;
    repo.git(&["commit", "-qm", "base"]).await;
    repo.git(&["rm", "--cached", path]).await;
    let index = repo.root.join(".git/index");
    let index_before = std::fs::read(&index).unwrap();
    let diff = || repo.git.diff(&id, &repo.scope, path, DiffScope::Head);
    assert!(matches!(diff().await.unwrap().content, DiffContent::Empty));
    let mut edited = std::fs::OpenOptions::new().write(true).open(&file).unwrap();
    std::io::Write::write_all(&mut edited, new.as_bytes()).unwrap();
    assert!(matches!(
        diff().await.unwrap().content,
        DiffContent::Patch {
            stats: DiffStats {
                additions: 1,
                deletions: 1,
                binary: false
            },
            ..
        }
    ));
    edited.set_len(127 * 1024 * 1024).unwrap();
    assert!(matches!(
        diff().await.unwrap().content,
        DiffContent::TooLarge {
            stats: Some(DiffStats {
                additions: 1,
                deletions: 3073,
                binary: false
            }),
            ..
        }
    ));
    assert_eq!(std::fs::read(index).unwrap(), index_before);
    assert!(!repo.root.join(".git/index.lock").exists());
    assert_eq!(std::fs::read_dir(repo.home.join("tmp")).unwrap().count(), 0);
}

#[cfg(unix)]
#[tokio::test]
async fn round8_saved_git_head_comparison_matches_git_file_mode() {
    use std::os::unix::fs::PermissionsExt as _;
    use tauminus_domain::{
        ProjectId,
        git_status::{DiffContent, DiffScope, DiffStats},
    };

    for (before, after, file_mode, changed) in [
        (0o644, 0o454, true, false),
        (0o644, 0o445, true, false),
        (0o755, 0o644, true, true),
        (0o644, 0o755, true, true),
        (0o755, 0o644, false, false),
        (0o644, 0o755, false, false),
    ] {
        let repo =
            SavedGitFixture::new(&format!("round8-executable-{before}-{after}-{file_mode}")).await;
        let file = repo.root.join("file");
        std::fs::write(&file, b"same bytes\n").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(before)).unwrap();
        repo.git(&["add", "file"]).await;
        repo.git(&["commit", "-qm", "base"]).await;
        repo.git(&[
            "config",
            "core.fileMode",
            if file_mode { "true" } else { "false" },
        ])
        .await;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(after)).unwrap();
        assert_eq!(!repo.git(&["diff", "--", "file"]).await.is_empty(), changed);
        repo.git(&["rm", "--cached", "file"]).await;
        let diff = repo
            .git
            .diff(&ProjectId::home(), &repo.scope, "file", DiffScope::Head)
            .await
            .unwrap();
        if !changed {
            assert!(
                matches!(diff.content, DiffContent::Empty),
                "{before:o} -> {after:o}, fileMode={file_mode}: {diff:?}"
            );
            continue;
        }
        assert!(
            matches!(
                diff.content,
                DiffContent::Patch {
                    stats: DiffStats {
                        additions: 0,
                        deletions: 0,
                        binary: false
                    },
                    ..
                }
            ),
            "{diff:?}"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn round9_saved_git_head_comparison_matches_git_file_mode() {
    use std::os::unix::fs::PermissionsExt as _;
    use tauminus_domain::{
        ProjectId,
        git_status::{DiffContent, DiffScope, DiffStats},
    };

    for changed in [false, true] {
        let repo = SavedGitFixture::new(&format!("round9-global-filemode-{changed}")).await;
        let file = repo.root.join("file");
        std::fs::write(&file, b"same bytes\n").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        repo.git(&["add", "file"]).await;
        repo.git(&["commit", "-qm", "base"]).await;
        let home = &repo.home;
        std::fs::write(home.join(".gitconfig"), "[core]\n fileMode = false\n").unwrap();
        repo.git(&["config", "--local", "--unset", "core.fileMode"])
            .await;
        if changed {
            repo.git(&["config", "--local", "core.fileMode", "true"])
                .await;
        }
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        let native = tokio::process::Command::new("git")
            .arg("-C")
            .arg(&repo.root)
            .env("HOME", home)
            .env("XDG_CONFIG_HOME", home.join("xdg"))
            .args(["diff", "--", "file"])
            .output()
            .await
            .unwrap();
        assert!(native.status.success(), "{native:?}");
        assert_eq!(!native.stdout.is_empty(), changed);
        repo.git(&["rm", "--cached", "file"]).await;
        let diff = repo
            .git
            .diff(&ProjectId::home(), &repo.scope, "file", DiffScope::Head)
            .await
            .unwrap();
        if !changed {
            assert!(matches!(diff.content, DiffContent::Empty), "{diff:?}");
            continue;
        }
        assert!(
            matches!(
                diff.content,
                DiffContent::Patch {
                    stats: DiffStats {
                        additions: 0,
                        deletions: 0,
                        binary: false
                    },
                    ..
                }
            ),
            "{diff:?}"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn saved_unstage_rename_with_a_separate_deletion_at_its_destination() {
    for (destination, deleted) in [("target", "target/child"), ("target/child", "target")] {
        let tag = format!("rename-destination-{}", destination.replace('/', "-"));
        let repo = SavedGitFixture::new(&tag).await;
        let root = &repo.root;
        let git = &repo.git;
        let scope = &repo.scope;
        if deleted == "target/child" {
            std::fs::create_dir(root.join("target")).unwrap();
            std::fs::write(root.join("target/sibling"), b"independent sibling").unwrap();
        }
        std::fs::write(root.join("old.txt"), b"rename source").unwrap();
        std::fs::write(root.join(deleted), b"separate deletion").unwrap();
        repo.git(&["add", "."]).await;
        repo.git(&["commit", "-qm", "base"]).await;
        std::fs::write(root.join("keep"), b"unrelated staging").unwrap();
        repo.git(&["add", "keep"]).await;
        if deleted == "target/child" {
            repo.git(&["rm", "--", "target/sibling"]).await;
        }
        let with_deletion_restored = repo.git(&["ls-files", "-s", "-z"]).await;
        repo.git(&["rm", "--", deleted]).await;
        let with_deletion_staged = repo.git(&["ls-files", "-s", "-z"]).await;
        if destination == "target/child" {
            std::fs::create_dir(root.join("target")).unwrap();
        }
        std::fs::rename(root.join("old.txt"), root.join(destination)).unwrap();
        let id = tauminus_domain::ProjectId::home();
        for (endpoint, together) in [(destination, false), ("old.txt", true)] {
            std::fs::write(root.join(destination), b"rename source").unwrap();
            repo.git(&["add", "-A"]).await;
            let staged = repo.git(&["diff", "--cached", "--name-status", "-M"]).await;
            assert!(
                std::str::from_utf8(&staged)
                    .unwrap()
                    .lines()
                    .any(|line| line == format!("R100\told.txt\t{destination}"))
            );
            std::fs::write(root.join(destination), b"newer worktree bytes").unwrap();
            let mut selection = vec![endpoint.to_owned()];
            if together {
                selection.push(deleted.to_owned());
            }
            git.unstage(&id, scope, &selection).await.unwrap();
            let expected = if together {
                &with_deletion_restored
            } else {
                &with_deletion_staged
            };
            assert_eq!(&repo.git(&["ls-files", "-s", "-z"]).await, expected);
            assert_eq!(
                std::fs::read(root.join(destination)).unwrap(),
                b"newer worktree bytes"
            );
            assert!(!root.join("old.txt").exists());
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn saved_stage_exact_file_directory_replacements() {
    use tauminus_domain::git_status::{DiffContent, DiffScope};

    for (removed, added) in [
        ("target[ab]", "target[ab]/child"),
        ("target[ab]/child", "target[ab]"),
    ] {
        let tag = format!("stage-df-{}", removed.replace('/', "-"));
        let repo = SavedGitFixture::new(&tag).await;
        let root = &repo.root;
        let git = &repo.git;
        let scope = &repo.scope;
        if removed == "target[ab]/child" {
            std::fs::create_dir(root.join("target[ab]")).unwrap();
        }
        std::fs::write(root.join(removed), b"removed blob\n").unwrap();
        repo.git(&["add", "."]).await;
        repo.git(&["commit", "-qm", "base"]).await;
        std::fs::remove_file(root.join(removed)).unwrap();
        if removed == "target[ab]" {
            std::fs::create_dir(root.join("target[ab]")).unwrap();
        } else {
            std::fs::remove_dir(root.join("target[ab]")).unwrap();
        }
        std::fs::write(root.join(added), b"replacement blob\n").unwrap();
        std::fs::create_dir(root.join("plain")).unwrap();
        std::fs::write(root.join("plain/nested"), b"unselected").unwrap();
        std::fs::write(root.join("extra"), b"another selected file").unwrap();
        std::fs::write(root.join("keep"), b"preexisting staged blob").unwrap();
        repo.git(&["add", "keep"]).await;
        let initial = repo.git(&["write-tree"]).await;
        let initial = std::str::from_utf8(&initial).unwrap().trim();
        std::fs::write(root.join("keep"), b"newer worktree bytes").unwrap();
        let id = tauminus_domain::ProjectId::home();
        assert!(git.stage(&id, scope, &["plain".into()]).await.is_err());
        for scope_kind in [DiffScope::Unstaged, DiffScope::Head, DiffScope::Staged] {
            if scope_kind == DiffScope::Staged {
                repo.git(&["--literal-pathspecs", "add", "-A", "--", "target[ab]"])
                    .await;
            }
            for (name, text, additions, deletions) in [
                (removed, "removed blob", 0, 1),
                (added, "replacement blob", 1, 0),
            ] {
                let diff = git.diff(&id, scope, name, scope_kind).await.unwrap();
                let DiffContent::Patch { hunks, stats } = diff.content else {
                    panic!("expected patch for {name} in {scope_kind:?}");
                };
                assert_eq!((stats.additions, stats.deletions), (additions, deletions));
                let lines: Vec<_> = hunks
                    .iter()
                    .flat_map(|h| h.lines.iter().map(|l| l.text.as_str()))
                    .collect();
                assert_eq!(lines, [text], "{name} in {scope_kind:?}");
            }
            assert!(git.diff(&id, scope, "plain", scope_kind).await.is_err());
        }
        for selected in [
            vec![removed],
            vec![added],
            vec![removed, added],
            vec![added, removed],
            vec!["extra", added, removed],
        ] {
            repo.git(&["read-tree", initial]).await;
            let request = selected.iter().map(|p| (*p).to_owned()).collect::<Vec<_>>();
            let result = git.stage(&id, scope, &request).await;
            let actual = repo.git(&["write-tree"]).await;
            repo.git(&["read-tree", initial]).await;
            if selected.contains(&removed) {
                result.unwrap();
                repo.git(&["update-index", "--force-remove", "--", removed])
                    .await;
                for path in selected.iter().filter(|p| **p != removed) {
                    repo.git(&["update-index", "--add", "--", path]).await;
                }
            } else {
                assert!(result.is_err(), "{selected:?}");
            }
            assert_eq!(actual, repo.git(&["write-tree"]).await, "{selected:?}");
            assert_eq!(
                std::fs::read(root.join(added)).unwrap(),
                b"replacement blob\n"
            );
            assert_eq!(
                std::fs::read(root.join("keep")).unwrap(),
                b"newer worktree bytes"
            );
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn saved_unstage_rename_with_a_separate_child_at_its_source() {
    assert_unstage_rename_with_replaced_source("target", "target/child").await;
}

#[cfg(unix)]
#[tokio::test]
async fn saved_unstage_rename_with_a_separate_parent_at_its_source() {
    assert_unstage_rename_with_replaced_source("target/child", "target").await;
}

#[cfg(unix)]
async fn assert_unstage_rename_with_replaced_source(source: &str, replacement: &str) {
    let tag = format!("rename-source-{}", source.replace('/', "-"));
    let repo = SavedGitFixture::new(&tag).await;
    let root = &repo.root;
    if source == "target/child" {
        std::fs::create_dir(root.join("target")).unwrap();
        std::fs::write(root.join("target/sibling"), b"sibling bytes").unwrap();
    }
    std::fs::write(root.join(source), b"original blob").unwrap();
    repo.git(&["add", "target"]).await;
    repo.git(&["commit", "-qm", "base"]).await;
    std::fs::write(root.join("keep"), b"independent staged change").unwrap();
    repo.git(&["add", "keep"]).await;
    if source == "target/child" {
        repo.git(&["rm", "--", "target/sibling"]).await;
    }
    let expected_tree = repo.git(&["write-tree"]).await;
    std::fs::rename(root.join(source), root.join("moved")).unwrap();
    if source == "target" {
        std::fs::create_dir(root.join("target")).unwrap();
    } else {
        std::fs::remove_dir(root.join("target")).unwrap();
    }
    let id = tauminus_domain::ProjectId::home();
    let scope = &repo.scope;
    for together in [true, false] {
        std::fs::write(root.join("moved"), b"original blob").unwrap();
        std::fs::write(root.join(replacement), b"independently staged bytes").unwrap();
        repo.git(&["add", "-A", "--", "target", "moved"]).await;
        let staged = repo.git(&["diff", "--cached", "--name-status", "-M"]).await;
        assert!(
            String::from_utf8(staged)
                .unwrap()
                .lines()
                .any(|line| line == format!("R100\t{source}\tmoved"))
        );
        let before = repo.git(&["write-tree"]).await;
        std::fs::write(root.join("moved"), b"newer destination").unwrap();
        std::fs::write(root.join(replacement), b"newer replacement").unwrap();
        assert!(
            repo.git
                .unstage(&id, scope, &["moved".into()])
                .await
                .is_err()
        );
        assert_eq!(repo.git(&["write-tree"]).await, before);
        assert_eq!(
            repo.git(&["show", &format!(":{replacement}")]).await,
            b"independently staged bytes"
        );
        if together {
            repo.git
                .unstage(&id, scope, &["moved".into(), replacement.into()])
                .await
                .unwrap();
        } else {
            repo.git
                .unstage(&id, scope, &[replacement.into()])
                .await
                .unwrap();
            repo.git
                .unstage(&id, scope, &[source.into()])
                .await
                .unwrap();
        }
        assert_eq!(repo.git(&["write-tree"]).await, expected_tree);
        assert_eq!(
            std::fs::read(root.join("moved")).unwrap(),
            b"newer destination"
        );
        assert_eq!(
            std::fs::read(root.join(replacement)).unwrap(),
            b"newer replacement"
        );
        assert!(!root.join(".git/index.lock").exists());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn saved_unstage_nested_rename_from_parent_to_child() {
    assert_nested_rename_unstages("target", "target/child").await;
}

#[cfg(unix)]
#[tokio::test]
async fn saved_unstage_nested_rename_from_child_to_parent() {
    assert_nested_rename_unstages("target/child", "target").await;
}

#[cfg(unix)]
async fn assert_nested_rename_unstages(source: &str, dest: &str) {
    let repo = SavedGitFixture::new(&format!("unstage-rename-{}", source.replace('/', "-"))).await;
    let root = &repo.root;
    if source.contains('/') {
        std::fs::create_dir(root.join("target")).unwrap();
    }
    std::fs::write(root.join(source), b"committed bytes").unwrap();
    repo.git(&["add", "--", source]).await;
    repo.git(&["commit", "-qm", "base"]).await;
    std::fs::create_dir(root.join("other")).unwrap();
    std::fs::write(root.join("other/keep"), b"independent staged bytes").unwrap();
    repo.git(&["add", "--", "other/keep"]).await;
    let expected_tree = repo.git(&["write-tree"]).await;
    std::fs::remove_file(root.join(source)).unwrap();
    if dest.contains('/') {
        std::fs::create_dir(root.join("target")).unwrap();
    } else {
        std::fs::remove_dir(root.join("target")).unwrap();
    }

    for selected in [dest, source] {
        std::fs::write(root.join(dest), b"committed bytes").unwrap();
        repo.git(&["add", "-A", "--", "target"]).await;
        let staged = repo.git(&["diff", "--cached", "--name-status", "-M"]).await;
        assert!(
            String::from_utf8(staged)
                .unwrap()
                .lines()
                .any(|line| line == format!("R100\t{source}\t{dest}"))
        );
        std::fs::write(root.join(dest), b"newer working copy").unwrap();
        let before = repo.git(&["write-tree"]).await;
        let id = tauminus_domain::ProjectId::home();
        assert!(
            repo.git
                .unstage(&id, &repo.scope, &["other".into()])
                .await
                .is_err()
        );
        assert_eq!(repo.git(&["write-tree"]).await, before);
        if dest.contains('/') {
            let sibling = "target/sibling";
            std::fs::write(root.join(sibling), b"separately staged sibling").unwrap();
            repo.git(&["add", "--", sibling]).await;
            let with_sibling = repo.git(&["write-tree"]).await;
            std::fs::write(root.join(sibling), b"newer sibling edit").unwrap();
            assert!(
                repo.git
                    .unstage(&id, &repo.scope, &[selected.into()])
                    .await
                    .is_err()
            );
            assert_eq!(repo.git(&["write-tree"]).await, with_sibling);
            assert_eq!(
                std::fs::read(root.join(sibling)).unwrap(),
                b"newer sibling edit"
            );
            repo.git(&["restore", "--staged", "--", sibling]).await;
            std::fs::remove_file(root.join(sibling)).unwrap();
        }
        repo.git
            .unstage(&id, &repo.scope, &[selected.into()])
            .await
            .unwrap();
        assert_eq!(repo.git(&["write-tree"]).await, expected_tree, "{selected}");
        assert_eq!(
            std::fs::read(root.join(dest)).unwrap(),
            b"newer working copy"
        );
        assert!(!root.join(".git/index.lock").exists());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn saved_unstage_preserves_unselected_index_entries_on_file_directory_conflicts() {
    use std::os::unix::fs::PermissionsExt as _;
    use tauminus_domain::ProjectId;

    for restore_child in [false, true] {
        let repo = SavedGitFixture::new(&format!("unstage-conflict-{restore_child}")).await;
        let (selected, concurrent) = if restore_child {
            std::fs::create_dir(repo.root.join("target")).unwrap();
            ("target/child", "target")
        } else {
            ("target", "target/child")
        };
        std::fs::write(repo.root.join(selected), "base\n").unwrap();
        std::fs::write(repo.root.join("also"), "base\n").unwrap();
        repo.git(&["add", "--", "also", selected]).await;
        repo.git(&["commit", "-qm", "base"]).await;
        std::fs::write(repo.root.join(selected), "first staged change\n").unwrap();
        std::fs::write(repo.root.join("also"), "keep this staged\n").unwrap();
        repo.git(&["add", "--", "also", selected]).await;

        // ls-tree reads the entry to restore after selection validation. Let a
        // second Git client stage the conflicting entry before the transaction.
        let bin = repo.home.join("bin");
        std::fs::create_dir(&bin).unwrap();
        let wrapper = bin.join("git");
        std::fs::write(
            &wrapper,
            r#"#!/bin/sh
set -eu
PATH=${PATH#*:}; export PATH
case " $* " in
    *" ls-tree -z "*" -- also target "|*" ls-tree -z "*" -- also target/child ")
        git "$@"
        test ! -e "$HOME/writer-done" || exit 0
        cd "$HOME/../checkout"
        unset GIT_INDEX_FILE GIT_DIR GIT_WORK_TREE
        if test -d target; then
            rm target/child && rmdir target
            file=target
        else
            rm target && mkdir target
            file=target/child
        fi
        printf 'independently staged\n' > "$file"
        git add -A
        printf 'newer worktree edit\n' > "$file"
        touch "$HOME/writer-done"
        ;;
    *) exec git "$@" ;;
esac
"#,
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
        let result = repo
            .git
            .unstage(
                &ProjectId::home(),
                &repo.scope,
                &["also".into(), selected.into()],
            )
            .await;
        assert!(
            repo.home.join("writer-done").exists(),
            "{selected}: {result:?}"
        );
        assert_eq!(
            std::fs::read(repo.root.join(concurrent)).unwrap(),
            b"newer worktree edit\n"
        );
        assert_eq!(
            repo.git(&["ls-files", "-z"]).await,
            format!("also\0{concurrent}\0").as_bytes(),
            "{selected}: {result:?}"
        );
        assert_eq!(
            repo.git(&["show", &format!(":{concurrent}")]).await,
            b"independently staged\n"
        );
        assert!(result.is_err(), "{selected}: {result:?}");
        assert_eq!(repo.git(&["show", ":also"]).await, b"keep this staged\n");
        assert!(!repo.root.join(".git/index.lock").exists());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn round7_saved_git_unstage_holds_ref_locks_after_update_index() {
    use std::os::unix::fs::PermissionsExt as _;
    use tauminus_domain::ProjectId;

    for (linked, packed) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut repo = SavedGitFixture::new(&format!("ref-lock-{linked}-{packed}")).await;
        std::fs::write(repo.root.join("file"), "base\n").unwrap();
        repo.git(&["add", "file"]).await;
        repo.git(&["commit", "-qm", "base"]).await;
        let root = if linked {
            repo.git(&["worktree", "add", "-qb", "nested/linked", "linked"])
                .await;
            repo.root.join("linked")
        } else {
            repo.root.clone()
        };
        repo.scope.root = path(OsFamily::Posix, root.to_str().unwrap());
        if packed {
            repo.git(&["pack-refs", "--all"]).await;
        }
        let head = test_git(&root, &["rev-parse", "HEAD"]).await;
        std::fs::write(root.join("file"), "staged\n").unwrap();
        test_git(&root, &["add", "file"]).await;
        let tree = test_git(&root, &["write-tree"]).await;
        let candidate = test_git(
            &root,
            &[
                "commit-tree",
                std::str::from_utf8(&tree).unwrap().trim(),
                "-p",
                std::str::from_utf8(&head).unwrap().trim(),
                "-m",
                "concurrent",
            ],
        )
        .await;
        std::fs::write(root.join("writer-candidate"), candidate).unwrap();
        std::fs::create_dir(repo.home.join("bin")).unwrap();
        let wrapper = repo.home.join("bin/git");
        std::fs::write(
            &wrapper,
            concat!(
                "#!/bin/sh\n",
                r#"PATH=${PATH#*:}; export PATH; for arg do case "$arg" in --index-info) "#,
                r#"git "$@" || exit $?; unset GIT_INDEX_FILE; cd "$HOME/../checkout"#,
                r#"" || exit 90; if test -d linked; then cd linked || exit 90; fi; "#,
                r#"old=$(git rev-parse HEAD) && new=$(cat writer-candidate) || exit 91; "#,
                r#"if git update-ref HEAD "$new" "$old"; then exit 92; fi; "#,
                r#"if git update-ref --no-deref HEAD "$new" "$old"; then exit 93; fi; "#,
                r#"if git pack-refs --all; then exit 94; fi; "#,
                r#"if git commit -qm concurrent; then exit 95; fi; "#,
                r#"touch writer-checked; exit $?;; esac; done; exec git "$@""#,
            ),
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
        let result = repo
            .git
            .unstage(&ProjectId::home(), &repo.scope, &["file".into()])
            .await;
        assert_eq!(test_git(&root, &["rev-parse", "HEAD"]).await, head);
        result.unwrap();
        assert!(root.join("writer-checked").is_file());
        assert_eq!(test_git(&root, &["diff", "--cached"]).await, b"");
        assert_ne!(test_git(&root, &["diff", "--", "file"]).await, b"");
        if linked && packed {
            assert!(!repo.root.join(".git/refs/heads/nested").exists());
        }
    }
}

#[cfg(unix)]
fn frozen_git_snapshot_request(
    root: &std::path::Path,
    git_dir: &std::path::Path,
    config: &std::path::Path,
    baseline: &[u8],
    subcommand: &[&str],
) -> ExecRequest {
    use std::os::unix::fs::MetadataExt as _;
    let attrs = git_dir.join("info/attributes");
    let mut argv = vec![
        "sh",
        "-c",
        r#"p=$1; shift; printf '\n[core]\n abbrev = 8\n[filter "late"]\n process = touch helper-started; exit 1\n required = true\n' >> "$p/config" && printf '*.dat filter=late -diff\n' > "$p/info/attributes" && exec "$@""#,
        "sh",
        git_dir.to_str().unwrap(),
        "git",
        "--no-optional-locks",
        "--git-dir",
        git_dir.to_str().unwrap(),
        "--work-tree",
        root.to_str().unwrap(),
    ];
    argv.extend(subcommand);
    let mut request =
        ExecRequest::new(argv.into_iter().map(str::to_owned).collect()).with_stderr(2048);
    let metadata = std::fs::metadata(config).unwrap();
    request.git_snapshot = Some(crate::ports::GitReadSnapshot {
        git_dir: git_dir.to_str().unwrap().into(),
        common_dir: git_dir.to_str().unwrap().into(),
        config: PathPin::FileSnapshot {
            path: config.to_str().unwrap().into(),
            id: DirIdentity {
                device: metadata.dev(),
                inode: metadata.ino(),
            },
            sha256: crate::ports::sha256_hex(baseline),
        },
        worktree_config: PathPin::Absent {
            path: git_dir.join("config.worktree").to_str().unwrap().into(),
        },
        info_attributes: PathPin::Absent {
            path: attrs.to_str().unwrap().into(),
        },
        excludes_file: None,
        attributes_file: None,
        untracked_comparison: false,
        blob_comparison: None,
    });
    request
}

#[cfg(unix)]
#[tokio::test]
async fn round16_remote_blob_comparison_handles_both_snapshot_policies() {
    use std::os::unix::fs::MetadataExt as _;

    let repo = SavedGitFixture::new("blob-policies").await;
    let root = &repo.root;
    let git = root.join(".git");
    std::fs::write(root.join("file"), "before\n").unwrap();
    repo.git(&["add", "file"]).await;
    repo.git(&["commit", "-qm", "base"]).await;
    let oid = repo.git(&["rev-parse", "HEAD:file"]).await;
    std::fs::write(root.join("file"), "after\n").unwrap();
    std::fs::write(repo.home.join("ignore"), "/ignored\n").unwrap();
    std::fs::write(repo.home.join("attributes"), "file -diff\n").unwrap();
    let pin = |file: &std::path::Path| {
        let metadata = std::fs::metadata(file).unwrap();
        PathPin::FileSnapshot {
            path: file.to_str().unwrap().into(),
            id: DirIdentity {
                device: metadata.dev(),
                inode: metadata.ino(),
            },
            sha256: crate::ports::sha256_hex(&std::fs::read(file).unwrap()),
        }
    };
    let absent = |name| PathPin::Absent {
        path: git.join(name).to_str().unwrap().into(),
    };
    let git_dir = git.to_str().unwrap();
    let worktree = root.to_str().unwrap();
    for (ignore, attributes) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut request = ExecRequest::new(
            [
                "git",
                "-c",
                "core.excludesFile=",
                "-c",
                if attributes {
                    "core.attributesFile="
                } else {
                    "core.attributesFile=/dev/null"
                },
                "--git-dir",
                git_dir,
                "--work-tree",
                worktree,
                "-C",
                worktree,
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--numstat",
                "--",
                "file",
            ]
            .map(str::to_owned)
            .to_vec(),
        )
        .with_stderr(2048);
        request.env.push(("GIT_ATTR_NOSYSTEM".into(), "1".into()));
        request.git_snapshot = Some(crate::ports::GitReadSnapshot {
            git_dir: git_dir.into(),
            common_dir: git_dir.into(),
            config: pin(&git.join("config")),
            worktree_config: absent("config.worktree"),
            info_attributes: absent("info/attributes"),
            excludes_file: ignore.then(|| pin(&repo.home.join("ignore"))),
            attributes_file: attributes.then(|| pin(&repo.home.join("attributes"))),
            untracked_comparison: false,
            blob_comparison: Some(crate::ports::GitBlobComparison {
                head_object: std::str::from_utf8(&oid).unwrap().trim().into(),
                head_executable: false,
                worktree_file: root.join("file").to_str().unwrap().into(),
            }),
        });
        let command = remote_command(&request).unwrap();
        let output = tokio::process::Command::new("sh")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(["-c", &command])
            .output()
            .await
            .unwrap();
        assert!(output.status.success(), "{ignore} {attributes}: {output:?}");
        let expected = if attributes {
            b"-\t-\tfile\n"
        } else {
            b"1\t1\tfile\n"
        };
        assert_eq!(output.stdout, expected);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn remote_git_reads_use_frozen_policy_across_login_shells() {
    let root = std::env::temp_dir().join(format!("tauminus-git-policy-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    test_git(&root, &["init", "-q"]).await;
    test_git(&root, &["config", "core.abbrev", "12"]).await;
    std::fs::write(root.join("tracked.dat"), "before\n").unwrap();
    test_git(&root, &["add", "tracked.dat"]).await;
    test_git(
        &root,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgSign=false",
            "commit",
            "-qm",
            "base",
        ],
    )
    .await;
    std::fs::write(root.join("tracked.dat"), "after\n").unwrap();
    let git_dir = root.join(".git");
    let config = git_dir.join("config");
    let attrs = git_dir.join("info/attributes");
    let baseline = std::fs::read(&config).unwrap();
    for shell in ["sh", "bash", "fish", "zsh", "tcsh"] {
        if shell_output(shell, "printf ok").await != b"ok" {
            continue;
        }
        for (args, expected) in [
            (&["config", "--local", "--get", "core.abbrev"][..], "12\n"),
            (
                &["status", "--porcelain=v2", "--branch"][..],
                "# branch.oid ",
            ),
            (
                &[
                    "diff",
                    "--no-ext-diff",
                    "--no-textconv",
                    "HEAD",
                    "--",
                    "tracked.dat",
                ][..],
                "+after\n",
            ),
        ] {
            std::fs::write(&config, &baseline).unwrap();
            if attrs.exists() {
                std::fs::remove_file(&attrs).unwrap();
            }
            let request = frozen_git_snapshot_request(&root, &git_dir, &config, &baseline, args);
            let command = remote_command(&request).unwrap();
            assert!(!command.contains(['\n', '\r']));
            let out = tokio::process::Command::new(shell)
                .current_dir(&root)
                .env("TMPDIR", &root)
                .args(["-c", &command])
                .output()
                .await
                .unwrap();
            assert!(out.status.success(), "{shell} {args:?}: {:?}", out.stderr);
            assert!(
                String::from_utf8(out.stdout).unwrap().contains(expected),
                "{shell} {args:?}"
            );
            assert!(!root.join("helper-started").exists());
            assert!(std::fs::read_dir(&root).unwrap().all(|entry| {
                !entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("tm-git.")
            }));
        }
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn remote_index_batches_reject_a_truncated_complete_first_record() {
    use tokio::io::AsyncWriteExt as _;
    let root = std::env::temp_dir().join(format!("tauminus-atomic-input-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    test_git(&root, &["init", "-q"]).await;
    std::fs::write(root.join("old"), "base\n").unwrap();
    test_git(&root, &["add", "old"]).await;
    test_git(
        &root,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgSign=false",
            "commit",
            "-qm",
            "base",
        ],
    )
    .await;
    std::fs::rename(root.join("old"), root.join("new")).unwrap();
    for (unstage, complete) in [(false, false), (true, false), (false, true)] {
        let (args, first, rest) = if unstage {
            test_git(&root, &["add", "-A"]).await;
            let oid = test_git(&root, &["rev-parse", "HEAD:old"]).await;
            let oid = std::str::from_utf8(&oid).unwrap().trim();
            (
                vec!["update-index", "-z", "--index-info"],
                format!("0 {}\tnew\0", "0".repeat(oid.len())),
                format!("100644 {oid}\told\0"),
            )
        } else {
            (
                vec!["update-index", "--add", "--remove", "-z", "--stdin"],
                "old\0".into(),
                "new\0".into(),
            )
        };
        let cached = test_git(&root, &["diff", "--cached"]).await;
        let index = test_git(&root, &["ls-files", "--stage", "-z"]).await;
        let mut request = ExecRequest::new(
            std::iter::once("git")
                .chain(args)
                .map(str::to_owned)
                .collect(),
        )
        .with_stdin(format!("{first}{rest}").into_bytes());
        request.atomic_stdin = true;
        let command = remote_command(&request).unwrap();
        assert!(!command.contains(['\n', '\r']));
        let mut child = tokio::process::Command::new("sh")
            .current_dir(&root)
            .env("TMPDIR", &root)
            .args(["-c", &command])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut pipe = child.stdin.take().unwrap();
        pipe.write_all(first.as_bytes()).await.unwrap();
        if complete {
            // An interrupted sender may already have queued every payload byte.
            pipe.write_all(rest.as_bytes()).await.unwrap();
        }
        drop(pipe);
        let status = child.wait().await.unwrap();
        assert_eq!(test_git(&root, &["ls-files", "--stage", "-z"]).await, index);
        assert_eq!(test_git(&root, &["diff", "--cached"]).await, cached);
        assert!(!status.success());
        assert!(std::fs::read_dir(&root).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("tm-in.")
        }));
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn remote_extended_exec_preserves_newlines_and_keeps_stderr_separate() {
    let argument = "literal '\" $(printf changed)\n\n";
    let request = ExecRequest::new(vec![
        "sh".into(),
        "-c".into(),
        "printf %s \"$1\"; printf 'error' >&2".into(),
        "sh".into(),
        argument.into(),
    ])
    .with_stderr(4096);
    let output = tokio::process::Command::new("sh")
        .arg("-c")
        .arg(remote_command(&request).unwrap())
        .output()
        .await
        .unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, argument.as_bytes());
    assert_eq!(output.stderr, b"error");
}

#[tokio::test(start_paused = true)]
async fn remote_exec_keeps_permits_until_a_delayed_peer_close() {
    let r = connected().await;
    r.reply("hold-write", Reply::WithholdClose(Duration::from_secs(5)));
    let connection: Arc<dyn SshConnection> = r.conn.clone();
    let channels = ExecChannels::new(watch::channel(0).1);
    let pending = Mutex::default();
    let request = ExecRequest::new(vec!["hold-write".into()])
        .with_stderr(128)
        .drain_stdout()
        .limited(128, Duration::from_millis(50));
    let result = run_exec_command(
        &channels,
        OpenClass::Regular,
        &connection,
        "hold-write",
        &request,
        None,
        Some(&pending),
    )
    .await;
    assert!(matches!(result, Err(ExecError::Unresolved(_))));
    let mut resolution = pending.into_inner().unwrap().unwrap();
    assert!(!*resolution.borrow());
    assert_eq!(channels.active.available_permits(), 2);
    resolution.wait_for(|resolved| *resolved).await.unwrap();
    assert_eq!(channels.active.available_permits(), 3);
}

#[tokio::test(start_paused = true)]
async fn stalled_open_releases_permits_only_when_the_connection_ends() {
    let r = connected().await;
    r.conn.set_mode(OpenMode::Stall);
    let connection: Arc<dyn SshConnection> = r.conn.clone();
    let channels = ExecChannels::new(watch::channel(0).1);
    let request =
        ExecRequest::new(vec!["hold-open".into()]).limited(128, Duration::from_millis(50));
    assert_eq!(
        run_exec_command(
            &channels,
            OpenClass::Regular,
            &connection,
            "hold-open",
            &request,
            None,
            None
        )
        .await,
        Err(ExecError::TimedOut)
    );
    assert_eq!(
        channels.opens.permits.available_permits(),
        OPENS_PER_HOST - 1
    );
    assert_eq!(channels.active.available_permits(), 2);
    r.conn.ended.store(true, Ordering::SeqCst);
    r.conn.transport_closed.notify_waiters();
    tokio::task::yield_now().await;
    assert_eq!(channels.opens.permits.available_permits(), OPENS_PER_HOST);
    assert_eq!(channels.active.available_permits(), 3);
}

#[tokio::test(start_paused = true)]
async fn bound_passive_execs_reserve_one_regular_channel_and_close_before_releasing_slots() {
    let r = connected().await;
    r.reply("hold", Reply::Hang);
    r.reply("regular", Reply::Out("ok", 0));
    let lease = r.hosts.bind(&r.web, true).await.unwrap();
    let (cancel, receiver) = watch::channel(false);
    let start = |receiver| {
        let lease = Arc::clone(&lease);
        tokio::spawn(async move {
            lease
                .run_cancellable(live_only("hold"), Some(receiver))
                .await
        })
    };
    let first = start(receiver.clone());
    let second = start(receiver);
    while r.conn.commands.lock().unwrap().len() < 2 {
        tokio::task::yield_now().await;
    }
    for _ in 0..4 {
        assert!(matches!(
            lease.run(live_only("hold")).await,
            Err(ExecError::Unreachable(_))
        ));
    }
    assert_eq!(
        lease
            .run(ExecRequest::new(vec!["regular".into()]))
            .await
            .unwrap()
            .stdout,
        b"ok"
    );
    cancel.send_replace(true);
    assert_eq!(first.await.unwrap(), Err(ExecError::Cancelled));
    assert_eq!(second.await.unwrap(), Err(ExecError::Cancelled));
    assert_eq!(r.conn.kills.load(Ordering::SeqCst), 2);
    r.reply("next", Reply::Out("free", 0));
    assert_eq!(lease.run(live_only("next")).await.unwrap().stdout, b"free");
}

#[tokio::test]
async fn bound_saved_host_keeps_its_connection_after_the_route_changes() {
    let r = book_rig().await;
    let id = HostId::parse("web").unwrap();
    let user = UserName::parse("me").unwrap();
    let login = Login::resolve_transport(&r.book, &r.vault, &id, &user)
        .await
        .unwrap();
    let _connection = r
        .hosts
        .connections
        .acquire_background(&login)
        .await
        .unwrap();
    let bound = r.hosts.bind(&r.web, true).await.unwrap();
    r.conn.reply_with("probe", Reply::Out("original", 0));
    r.book
        .edit(|inventory| {
            let mut host = inventory.host(&id).unwrap().clone();
            host.address = HostName::parse("new.internal").unwrap();
            inventory.put_host(host)
        })
        .await
        .unwrap();
    assert!(!r.hosts.is_live(&r.web).await.unwrap());
    assert_eq!(
        bound.run(live_only("probe")).await.unwrap().stdout,
        b"original"
    );
    assert_eq!(r.connector.logins.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn remote_write_dispatch_timeout_retains_its_slot_until_transport_ends() {
    let r = connected().await;
    r.conn.dispatch_pending.store(true, Ordering::SeqCst);
    let connection: Arc<dyn SshConnection> = r.conn.clone();
    let channels = ExecChannels::new(watch::channel(0).1);
    let pending = Mutex::default();
    let request = ExecRequest::new(vec!["write".into()])
        .drain_stdout()
        .limited(128, Duration::from_millis(50));
    let result = run_exec_command(
        &channels,
        OpenClass::Regular,
        &connection,
        "write",
        &request,
        None,
        Some(&pending),
    )
    .await;
    assert!(matches!(result, Err(ExecError::Unresolved(_))));
    let mut resolution = pending.into_inner().unwrap().unwrap();
    assert!(!*resolution.borrow());
    assert_eq!(channels.active.available_permits(), 2);
    r.conn.ended.store(true, Ordering::SeqCst);
    r.conn.transport_closed.notify_waiters();
    resolution.wait_for(|resolved| *resolved).await.unwrap();
    assert_eq!(channels.active.available_permits(), 3);
}

/// Only the install path (the facts read, the steps and the stop check) gets the absolute
/// launchers. Every other remote command, a git command, a preflight read and a tmux scan, keeps
/// the wrapper it always had (`sh` and `env` as the login shell finds them), so a host that finds
/// them through `PATH` and has no `/usr/bin/env` is served as before. The install path asks for
/// the absolute ones, and on such a host its read fails closed (see the install tests).
#[test]
fn only_the_install_path_gets_the_absolute_launchers() {
    let main_wrapper = "sh -c 'exec \"$@\" 2>/dev/null' sh 'env' ";
    // A git command.
    let mut git = ExecRequest::new(
        ["git", "-C", "/srv/it's", "rev-parse"]
            .map(str::to_owned)
            .to_vec(),
    );
    git.env_remove = vec!["GIT_DIR".to_owned()];
    git.env = vec![("GIT_TERMINAL_PROMPT".to_owned(), "0".to_owned())];
    // A preflight read, as the lease sends it (the script as one plain word).
    let mut argv = crate::preflight::probe_argv(OsFamily::Posix, "os", None);
    argv = crate::preflight::wire_argv(&argv);
    let preflight = ExecRequest::new(argv);
    // A tmux scan.
    let tmux = tmux_scan::tmux_command(tmux_scan::Wire::Listing, ["list-sessions"]).unwrap();
    for (name, command) in [
        ("git", remote_command(&git).unwrap()),
        ("preflight", remote_command(&preflight).unwrap()),
        ("tmux scan", tmux),
    ] {
        assert!(command.starts_with(main_wrapper), "{name}: {command}");
        for absolute in ["/usr/bin/env", "/bin/sh"] {
            assert!(
                !command.contains(absolute),
                "{name} names {absolute}: {command}"
            );
        }
    }
    // The install path asks for the absolute launchers, and gets only them.
    let mut install = ExecRequest::new(["/usr/bin/true".to_owned()].to_vec());
    install.trusted_launch = true;
    let command = remote_command(&install).unwrap();
    assert!(
        command.starts_with("/bin/sh -c 'exec \"$@\" 2>/dev/null' sh '/usr/bin/env' "),
        "{command}"
    );
    assert!(
        !command.contains(" 'env' ") && !command.contains(" sh 'sh'"),
        "{command}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn extended_install_command_forwards_the_account_path_as_literal_data() {
    let mut request = ExecRequest::new(vec![
        "/usr/bin/printf".into(),
        "%s".into(),
        crate::ports::FORWARD_PATH_WORD.into(),
    ]);
    request.trusted_launch = true;
    request.forward_path = true;
    request.max_stderr = 128;
    let command = remote_command(&request).unwrap();
    assert!(command.starts_with("/bin/sh -c "));
    let path = "/bogus/dir with space:\\012:$(false):*:\n";
    let result = tokio::process::Command::new("/bin/sh")
        .args(["-c", &command])
        .env("PATH", path)
        .output()
        .await
        .unwrap();
    assert!(result.status.success(), "{:?}", result.stderr);
    assert_eq!(result.stdout, format!("TAUMINUS_OLDPATH={path}").as_bytes());
}

/// Admits every agent, under a decision that never changes.
struct AdmitAll(watch::Sender<u64>, Arc<Mutex<()>>);

impl crate::ports::AgentAdmission for AdmitAll {
    fn admit<'a>(
        &'a self,
        _host: &'a HostId,
    ) -> BoxFuture<'a, Result<crate::ports::AdmissionFence, crate::ports::AgentRuntimeError>> {
        let fence = crate::ports::AdmissionFence::new(self.0.subscribe(), Arc::clone(&self.1));
        Box::pin(async move { Ok(fence) })
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_plain_agent_gets_its_staged_data_before_its_pty_and_leaves_none_when_it_fails() {
    let home = std::env::temp_dir().join(format!("tauminus-plain-stage-{}", std::process::id()));
    std::fs::create_dir_all(home.join("tmp")).unwrap();
    let r = connected().await;
    *r.conn.shell_home.lock().unwrap() = Some(home.clone());
    r.hosts
        .set_agent_admission(Arc::new(AdmitAll(watch::Sender::new(0), Arc::default())));
    let size = tauminus_domain::TerminalSize::new(80, 24).unwrap();
    let file = home.join("launch.json");
    // Larger than any command line, with what a shell would expand.
    let data = format!(
        "{{\"line\":\"{}$(touch run) %PATH%\"}}",
        "\\\"".repeat(20_000)
    )
    .into_bytes();
    let staging = PlainStaging {
        write: "cat > \"$HOME/launch.json\"".into(),
        data: data.clone(),
        remove: "rm -f \"$HOME/launch.json\"".into(),
    };

    r.hosts
        .open_plain_agent(&r.web, None, size, "agent", Some(&staging))
        .await
        .unwrap();
    // The transport ends the data with its completion byte, `1`.
    let mut sent = data.clone();
    sent.push(b'1');
    assert_eq!(std::fs::read(&file).unwrap(), sent);
    assert_eq!(*r.conn.agent_ptys.lock().unwrap(), ["agent"]);
    assert!(!home.join("run").exists());

    // The PTY is refused: the file goes, in the background.
    r.conn.refuse_agent_pty.store(true, Ordering::SeqCst);
    let error = r
        .hosts
        .open_plain_agent(&r.web, None, size, "agent", Some(&staging))
        .await
        .unwrap_err();
    assert!(!error.to_string().contains("touch"));
    for _ in 0..200 {
        if !file.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!file.exists());

    // A write that fails opens no PTY, and names its status only.
    let failing = PlainStaging {
        write: "cat > /dev/null; exit 3".into(),
        ..staging
    };
    let error = r
        .hosts
        .open_plain_agent(&r.web, None, size, "agent", Some(&failing))
        .await
        .unwrap_err();
    let _ = std::fs::remove_dir_all(&home);
    assert_eq!(
        error,
        crate::ports::AgentRuntimeError::Failed(
            "the host could not save the agent's launch data (exit status 3)".into()
        )
    );
    assert_eq!(r.conn.agent_ptys.lock().unwrap().len(), 2);
}

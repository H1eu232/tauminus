// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::future::poll_fn;
use std::sync::Weak;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::Poll;

use tauminus_domain::{
    Forward, Host, HostName, IdentityId, Label, SessionOptions, SshTarget, TerminalSize, UserName,
};
use tokio::time::advance;

use crate::HostBook;
use crate::fakes::{FakeConnection, FakeHostStore, login, prompter};
use crate::ports::{
    Answer, Credentials, ForwardHandle, Prompt, ScriptOutcome, Secret, SftpPort, SshConnector,
    SshLink, TerminalStream, TunnelError,
};
use crate::vault::{IdentityInput, Vault, tests::vault};

use super::*;

const ADDRESS: &str = "db.example";
const UNAVAILABLE: &str = "Remote inventory is unavailable";
const STEP_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Snapshot {
    Pending,
    Fresh,
    Unavailable,
    TmuxObserved,
}

#[derive(Clone)]
struct SavedFixture {
    book: Arc<HostBook>,
    vault: Arc<Vault>,
    user: UserName,
}

struct Source {
    saved: Option<SavedFixture>,
    address: Mutex<&'static str>,
    password: Mutex<Option<&'static str>>,
    revision: watch::Sender<u64>,
    authorization: watch::Sender<u64>,
    logins: AtomicUsize,
    rotate_after_read: AtomicUsize,
    snapshot: watch::Sender<Snapshot>,
}

impl LinkSource for Source {
    fn revisions(&self, host: &HostId) -> watch::Receiver<u64> {
        self.saved.as_ref().map_or_else(
            || self.revision.subscribe(),
            |saved| saved.book.transport_changes(host, &saved.user),
        )
    }

    fn login<'a>(&'a self, host: &'a HostId) -> BoxFuture<'a, Result<Login, LinkFailure>> {
        if let Some(saved) = &self.saved {
            return Box::pin(async move {
                Login::resolve_transport(&saved.book, &saved.vault, host, &saved.user)
                    .await
                    .map_err(|error| LinkFailure {
                        kind: Failure::SignInRequired,
                        reason: error.to_string(),
                    })
            });
        }
        let mut login = login(host.as_str(), *self.address.lock().unwrap())
            .with_sign_in_sources([self.authorization.subscribe()]);
        if let Some(password) = *self.password.lock().unwrap() {
            login.identity = Some(IdentityId::parse("ops").unwrap());
            login.credentials = Arc::new(Credentials {
                password: Some(Secret::new(password.into())),
                ..Credentials::default()
            });
        }
        let attempt = self.logins.fetch_add(1, Ordering::Relaxed) + 1;
        if attempt == self.rotate_after_read.load(Ordering::Relaxed) {
            let _change = AuthorizationEdit::begin(&self.authorization);
            *self.password.lock().unwrap() = Some("fixture-new");
        }
        Box::pin(async move { Ok(login) })
    }

    fn refresh<'a>(
        &'a self,
        _host: &'a HostId,
        _connection: &'a Arc<dyn SshConnection>,
    ) -> BoxFuture<'a, Result<(), IncompleteState>> {
        let mut snapshot = self.snapshot.subscribe();
        Box::pin(async move {
            match *snapshot
                .wait_for(|state| *state != Snapshot::Pending)
                .await
                .unwrap()
            {
                Snapshot::Fresh => Ok(()),
                Snapshot::Unavailable => Err(UNAVAILABLE.to_owned().into()),
                Snapshot::TmuxObserved => Err(IncompleteState {
                    reason: UNAVAILABLE.into(),
                    tmux: Some(Arc::new(TmuxSessionScan::NotRunning)),
                }),
                Snapshot::Pending => unreachable!(),
            }
        })
    }
}

#[derive(Clone, Copy)]
enum DialReply {
    Up,
    Stall,
    Wait,
    Password,
}

struct Connector {
    reply: Mutex<DialReply>,
    release: Notify,
    targets: watch::Sender<Vec<String>>,
    newest: Mutex<Weak<Transport>>,
    in_flight: AtomicUsize,
    peak_in_flight: AtomicUsize,
}

struct InFlight<'a>(&'a AtomicUsize);

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

impl SshConnector for Connector {
    fn connection<'a>(
        &'a self,
        target: &'a SshTarget,
        prompter: Arc<dyn Prompter>,
        _credentials: Arc<Credentials>,
        _forward_agent: bool,
    ) -> BoxFuture<'a, Result<Arc<dyn SshConnection>, ConnectError>> {
        Box::pin(async move {
            let active = self.in_flight.fetch_add(1, Ordering::Relaxed) + 1;
            self.peak_in_flight.fetch_max(active, Ordering::Relaxed);
            let _attempt = InFlight(&self.in_flight);
            let reply = *self.reply.lock().unwrap();
            self.targets.send_modify(|targets| {
                targets.push(target.destination.host.as_str().into());
            });
            match reply {
                DialReply::Up => {}
                DialReply::Stall => pending::<()>().await,
                DialReply::Wait => self.release.notified().await,
                DialReply::Password => {
                    let answer = prompter
                        .ask(Prompt::Password {
                            endpoint: target.destination.to_string(),
                        })
                        .await;
                    if !matches!(answer, Answer::Secret(_)) {
                        return Err(ConnectError::Cancelled);
                    }
                }
            }
            let connection = Arc::new(Transport::new());
            *self.newest.lock().unwrap() = Arc::downgrade(&connection);
            Ok(connection as Arc<dyn SshConnection>)
        })
    }

    fn run_script<'a>(
        &'a self,
        _target: &'a SshTarget,
        _prompter: Arc<dyn Prompter>,
        _credentials: Arc<Credentials>,
        _script: &'a str,
    ) -> BoxFuture<'a, Result<ScriptOutcome, ConnectError>> {
        panic!("supervision must not run a script");
    }
}

#[derive(Clone, Copy)]
enum ProbeReply {
    Alive,
    Failed,
    Silent,
}

struct Transport {
    inner: FakeConnection,
    last_received: Mutex<Instant>,
    reply: Mutex<ProbeReply>,
    probes: watch::Sender<usize>,
    disconnected: watch::Sender<bool>,
    commands: AtomicUsize,
}

impl Transport {
    fn new() -> Self {
        Self {
            inner: FakeConnection::default(),
            last_received: Mutex::new(Instant::now()),
            reply: Mutex::new(ProbeReply::Alive),
            probes: watch::Sender::new(0),
            disconnected: watch::Sender::new(false),
            commands: AtomicUsize::new(0),
        }
    }

    async fn wait_for_probe(&self) {
        let mut probes = self.probes.subscribe();
        timeout(STEP_TIMEOUT, probes.wait_for(|count| *count > 0))
            .await
            .unwrap()
            .unwrap();
    }
}

impl SshLink for Transport {
    fn idle_for(&self) -> Duration {
        self.last_received.lock().unwrap().elapsed()
    }

    fn ping(&self) -> BoxFuture<'_, bool> {
        Box::pin(async {
            let reply = *self.reply.lock().unwrap();
            self.probes.send_modify(|count| *count += 1);
            match reply {
                ProbeReply::Alive => {
                    *self.last_received.lock().unwrap() = Instant::now();
                    true
                }
                ProbeReply::Failed => false,
                ProbeReply::Silent => pending().await,
            }
        })
    }

    fn disconnect(&self) {
        self.disconnected.send_replace(true);
    }
}

impl SshConnection for Transport {
    fn link(&self) -> Option<&dyn SshLink> {
        Some(self)
    }

    fn open_shell<'a>(
        &'a self,
        size: TerminalSize,
        options: &'a SessionOptions,
    ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>> {
        self.inner.open_shell(size, options)
    }

    fn start_forward<'a>(
        &'a self,
        forward: &'a Forward,
    ) -> BoxFuture<'a, Result<ForwardHandle, TunnelError>> {
        self.inner.start_forward(forward)
    }

    fn open_control<'a>(
        &'a self,
        _command: &'a str,
    ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>> {
        self.commands.fetch_add(1, Ordering::Relaxed);
        Box::pin(async { Err(ConnectError::Cancelled) })
    }

    fn open_sftp(&self) -> BoxFuture<'_, Result<Arc<dyn SftpPort>, ConnectError>> {
        self.inner.open_sftp()
    }

    fn is_open(&self) -> bool {
        !*self.disconnected.borrow()
    }

    fn closed(&self) -> BoxFuture<'_, ()> {
        let mut disconnected = self.disconnected.subscribe();
        Box::pin(async move {
            let _ = disconnected.wait_for(|closed| *closed).await;
        })
    }
}

struct Rig {
    links: HostLinks,
    connections: Arc<Connections>,
    connector: Arc<Connector>,
    source: Arc<Source>,
    host: HostId,
    status: watch::Receiver<LinkStatus>,
}

impl Rig {
    fn new(snapshot: Snapshot) -> Self {
        Self::new_with_saved(snapshot, None)
    }

    fn new_with_saved(snapshot: Snapshot, saved: Option<SavedFixture>) -> Self {
        let connector = Arc::new(Connector {
            reply: Mutex::new(DialReply::Up),
            release: Notify::new(),
            targets: watch::Sender::new(Vec::new()),
            newest: Mutex::default(),
            in_flight: AtomicUsize::new(0),
            peak_in_flight: AtomicUsize::new(0),
        });
        let source = Arc::new(Source {
            saved,
            address: Mutex::new(ADDRESS),
            password: Mutex::new(None),
            revision: watch::Sender::new(0),
            authorization: watch::Sender::new(0),
            logins: AtomicUsize::new(0),
            rotate_after_read: AtomicUsize::new(0),
            snapshot: watch::Sender::new(snapshot),
        });
        let connections = Arc::new(Connections::new(
            Arc::clone(&connector) as Arc<dyn SshConnector>
        ));
        let links = HostLinks::new(
            Arc::clone(&connections),
            Arc::clone(&source) as Arc<dyn LinkSource>,
        );
        let host = HostId::parse("db").unwrap();
        let status = links.status(&host);
        Self {
            links,
            connections,
            connector,
            source,
            host,
            status,
        }
    }

    async fn reconnect(&self) {
        self.links.reconnect(&self.host, prompter()).await;
    }

    fn targets(&self) -> Vec<String> {
        self.connector.targets.borrow().clone()
    }

    async fn wait_for_dials(&self, expected: usize) {
        let mut targets = self.connector.targets.subscribe();
        timeout(
            STEP_TIMEOUT,
            targets.wait_for(|targets| targets.len() >= expected),
        )
        .await
        .unwrap()
        .unwrap();
    }

    fn newest(&self) -> Arc<Transport> {
        self.connector.newest.lock().unwrap().upgrade().unwrap()
    }

    async fn wait_for(&mut self, expected: impl FnMut(&LinkStatus) -> bool) -> LinkStatus {
        timeout(STEP_TIMEOUT, self.status.wait_for(expected))
            .await
            .expect("expected link status within one second")
            .unwrap()
            .clone()
    }

    async fn online(&mut self) -> Arc<Transport> {
        self.reconnect().await;
        self.wait_for(|status| *status == LinkStatus::Connected)
            .await;
        self.newest()
    }
}

async fn tick(duration: Duration) {
    advance(duration).await;
    tokio::task::yield_now().await;
}

#[tokio::test(start_paused = true)]
async fn observing_saved_hosts_does_not_start_workers() {
    let mut rig = Rig::new(Snapshot::Fresh);
    let other = HostId::parse("other").unwrap();
    let status = rig.links.status(&other);
    assert_eq!(*status.borrow(), LinkStatus::Idle);
    let running = || {
        rig.links
            .links
            .lock()
            .unwrap()
            .values()
            .filter(|link| link.runner.is_some())
            .count()
    };
    assert_eq!(running(), 0);
    assert!(rig.links.start(&rig.host).await);
    assert_eq!(running(), 1);
    rig.wait_for(|status| *status == LinkStatus::Connected)
        .await;
    assert_eq!(rig.targets(), [ADDRESS]);
    assert_eq!(*status.borrow(), LinkStatus::Idle);
}

#[tokio::test(start_paused = true)]
async fn implicit_start_only_monitors_an_idle_host_without_a_prompt() {
    let mut rig = Rig::new(Snapshot::Fresh);
    *rig.connector.reply.lock().unwrap() = DialReply::Password;
    assert!(rig.links.start(&rig.host).await);
    rig.wait_for(|status| matches!(status, LinkStatus::NeedsAttention { .. }))
        .await;
    assert!(rig.links.start(&rig.host).await);
    assert_eq!(rig.targets(), [ADDRESS]);
    rig.links.disable(&rig.host, true).await;
    assert!(rig.links.start(&rig.host).await);
    assert_eq!(*rig.status.borrow(), LinkStatus::Disabled);
    assert_eq!(rig.targets(), [ADDRESS]);
}

#[tokio::test(start_paused = true)]
async fn only_a_successful_refresh_publishes_connected() {
    let mut rig = Rig::new(Snapshot::Pending);
    let mut second = rig.links.status(&rig.host);
    assert_eq!(*rig.status.borrow(), LinkStatus::Idle);
    rig.reconnect().await;
    rig.wait_for(|status| *status == LinkStatus::Syncing).await;
    assert_eq!(*second.borrow(), LinkStatus::Syncing);
    rig.source.snapshot.send_replace(Snapshot::Unavailable);
    assert_eq!(
        rig.wait_for(|status| matches!(status, LinkStatus::StateUnavailable(_)))
            .await,
        LinkStatus::StateUnavailable(UNAVAILABLE.to_owned().into())
    );
    let held = rig.newest();
    assert!(held.is_open());
    assert_eq!(rig.targets(), [ADDRESS]);
    rig.source.snapshot.send_replace(Snapshot::Fresh);
    rig.reconnect().await;
    rig.wait_for(|status| *status == LinkStatus::Connected)
        .await;
    assert_eq!(*second.borrow_and_update(), LinkStatus::Connected);
    assert_eq!(rig.targets(), [ADDRESS]);
    assert!(held.is_open());
}

#[tokio::test(start_paused = true)]
async fn confirmed_tmux_state_stays_partial_and_is_retired_when_the_lease_dies() {
    let mut rig = Rig::new(Snapshot::TmuxObserved);
    rig.reconnect().await;
    let status = rig
        .wait_for(|status| matches!(status, LinkStatus::StateUnavailable(_)))
        .await;
    let LinkStatus::StateUnavailable(state) = status else {
        panic!("expected partial state");
    };
    assert_eq!(state.tmux.as_deref(), Some(&TmuxSessionScan::NotRunning));
    rig.source.snapshot.send_replace(Snapshot::Pending);
    rig.newest().disconnect();
    rig.wait_for(|status| matches!(status, LinkStatus::Reconnecting { .. }))
        .await;
    assert!(matches!(
        *rig.status.borrow(),
        LinkStatus::Reconnecting { .. }
    ));
}

#[tokio::test(start_paused = true)]
async fn waking_probes_the_live_transport_before_replacing_it() {
    let mut rig = Rig::new(Snapshot::Fresh);
    let first = rig.online().await;
    rig.links.wake();
    first.wait_for_probe().await;
    assert_eq!(*rig.status.borrow(), LinkStatus::Connected);
    assert!(first.is_open());
    assert_eq!(rig.targets(), [ADDRESS]);

    *first.reply.lock().unwrap() = ProbeReply::Failed;
    rig.links.wake();
    rig.wait_for(|status| matches!(status, LinkStatus::Reconnecting { attempt: 1, .. }))
        .await;
    assert!(!first.is_open());
    rig.wait_for(|status| *status == LinkStatus::Connected)
        .await;
    assert_eq!(rig.targets(), [ADDRESS, ADDRESS]);
    assert!(rig.newest().is_open());
}

#[tokio::test(start_paused = true)]
async fn heartbeat_probes_after_five_seconds_and_loses_a_silent_link_ten_seconds_later() {
    let mut rig = Rig::new(Snapshot::Fresh);
    let first = rig.online().await;
    *first.reply.lock().unwrap() = ProbeReply::Silent;
    let started = Instant::now();
    tick(Duration::from_millis(4_999)).await;
    assert_eq!(*first.probes.borrow(), 0);
    tick(Duration::from_millis(1)).await;
    first.wait_for_probe().await;
    assert_eq!(started.elapsed(), Duration::from_secs(5));
    tick(Duration::from_millis(9_999)).await;
    assert!(first.is_open());
    assert_eq!(*rig.status.borrow(), LinkStatus::Connected);
    tick(Duration::from_millis(1)).await;
    rig.wait_for(|status| matches!(status, LinkStatus::Reconnecting { .. }))
        .await;
    assert_eq!(started.elapsed(), Duration::from_secs(15));
    assert!(!first.is_open());
}

#[tokio::test(start_paused = true)]
async fn manual_reconnect_skips_backoff_and_cancel_leaves_the_failure_visible() {
    let mut rig = Rig::new(Snapshot::Fresh);
    rig.online().await.disconnect();
    rig.wait_for(|status| matches!(status, LinkStatus::Reconnecting { .. }))
        .await;
    let before = Instant::now();
    rig.online().await.disconnect();
    assert_eq!(before, Instant::now());
    assert_eq!(rig.targets(), [ADDRESS, ADDRESS]);

    rig.wait_for(|status| matches!(status, LinkStatus::Reconnecting { .. }))
        .await;
    rig.links.cancel(&rig.host).await;
    let stopped = rig
        .wait_for(|status| matches!(status, LinkStatus::Unreachable { .. }))
        .await;
    assert!(
        matches!(stopped, LinkStatus::Unreachable { reason, .. } if reason.contains("stopped answering"))
    );
    rig.links.wake();
    tick(Duration::from_secs(180)).await;
    assert_eq!(rig.targets(), [ADDRESS, ADDRESS]);
    assert!(rig.links.start(&rig.host).await);
    rig.wait_for(|status| *status == LinkStatus::Connected)
        .await;
    assert_eq!(rig.targets(), [ADDRESS, ADDRESS, ADDRESS]);
}

#[tokio::test(start_paused = true)]
async fn disabling_closes_the_shared_lease_and_leaves_a_private_transport_open() {
    let mut rig = Rig::new(Snapshot::Fresh);
    let shared = rig.online().await;
    let login = login(rig.host.as_str(), ADDRESS);
    let private = rig
        .connector
        .connection(
            &login.target,
            prompter(),
            Arc::clone(&login.credentials),
            false,
        )
        .await
        .unwrap();
    assert!(rig.connections.live(&login).is_some());
    rig.links.disable(&rig.host, true).await;
    rig.wait_for(|status| *status == LinkStatus::Disabled).await;
    assert!(!shared.is_open());
    assert!(private.is_open());
    assert!(rig.connections.live(&login).is_none());

    rig.reconnect().await;
    rig.links.wake();
    tick(Duration::from_secs(180)).await;
    assert_eq!(rig.targets(), [ADDRESS, ADDRESS]);
    rig.links.disable(&rig.host, false).await;
    rig.wait_for(|status| *status == LinkStatus::Idle).await;
    assert_eq!(rig.targets(), [ADDRESS, ADDRESS]);
}

#[tokio::test(start_paused = true)]
async fn disabling_an_idle_host_revokes_the_transport_held_by_another_consumer() {
    let mut rig = Rig::new(Snapshot::Fresh);
    let login = login(rig.host.as_str(), ADDRESS);
    let keeper = rig.connections.acquire(&login, prompter()).await.unwrap();
    assert_eq!(*rig.status.borrow(), LinkStatus::Idle);

    rig.links.disable(&rig.host, true).await;
    rig.wait_for(|status| *status == LinkStatus::Disabled).await;
    assert!(!keeper.is_open());
    assert!(rig.connections.live(&login).is_none());
    assert_eq!(rig.targets(), [ADDRESS]);
}

#[tokio::test(start_paused = true)]
async fn disabling_after_a_queued_reconnect_revokes_the_original_shared_transport() {
    let mut rig = Rig::new(Snapshot::Fresh);
    rig.online().await;
    let login = login(rig.host.as_str(), ADDRESS);
    let keeper = rig.connections.acquire(&login, prompter()).await.unwrap();

    rig.reconnect().await;
    rig.links.disable(&rig.host, true).await;
    rig.wait_for(|status| *status == LinkStatus::Disabled).await;
    assert!(!keeper.is_open());
    assert!(rig.connections.live(&login).is_none());
    assert_eq!(rig.targets(), [ADDRESS]);
}

async fn saved_rig(with_identity: bool) -> (Rig, SavedFixture) {
    let book = Arc::new(
        HostBook::open(Arc::new(FakeHostStore::default()))
            .await
            .unwrap(),
    );
    let (_, vault) = vault();
    let user = UserName::parse("ops").unwrap();
    let mut db = Host::new(
        HostId::parse("db").unwrap(),
        Label::parse("Database").unwrap(),
        HostName::parse(ADDRESS).unwrap(),
    );
    if with_identity {
        vault
            .create(Secret::new("a vault password".into()))
            .await
            .unwrap();
        let id = vault
            .save_identity(IdentityInput {
                name: "ops".into(),
                ..IdentityInput::default()
            })
            .await
            .unwrap();
        db.settings.identity = Some(IdentityId::parse(&id).unwrap());
    }
    book.edit(|inventory| inventory.put_host(db)).await.unwrap();
    let saved = SavedFixture { book, vault, user };
    (
        Rig::new_with_saved(Snapshot::Fresh, Some(saved.clone())),
        saved,
    )
}

async fn save_other_host(book: &HostBook) {
    let host = Host::new(
        HostId::parse("other").unwrap(),
        Label::parse("Other").unwrap(),
        HostName::parse("other.example").unwrap(),
    );
    book.edit(|inventory| inventory.put_host(host))
        .await
        .unwrap();
}

struct WaitingPassword {
    answered: Mutex<Option<oneshot::Receiver<Answer>>>,
    shown: Arc<Notify>,
}

impl Prompter for WaitingPassword {
    fn ask(&self, prompt: Prompt) -> BoxFuture<'_, Answer> {
        assert!(matches!(prompt, Prompt::Password { .. }));
        let reply = self.answered.lock().unwrap().take().expect("one prompt");
        self.shown.notify_one();
        Box::pin(async move { reply.await.unwrap_or(Answer::Cancel) })
    }
}

fn password_prompt() -> (Arc<dyn Prompter>, Arc<Notify>, oneshot::Sender<Answer>) {
    let (answer, receiver) = oneshot::channel();
    let shown = Arc::new(Notify::new());
    let prompt = WaitingPassword {
        answered: Mutex::new(Some(receiver)),
        shown: Arc::clone(&shown),
    };
    (Arc::new(prompt), shown, answer)
}

#[tokio::test(start_paused = true)]
async fn a_vault_lock_and_unrelated_save_keep_an_authenticated_link() {
    let (mut rig, saved) = saved_rig(true).await;
    let transport = rig.online().await;
    let original = Arc::downgrade(&transport);
    let mut probes = transport.probes.subscribe();
    drop(transport);
    saved.vault.lock().await;
    assert!(rig.source.login(&rig.host).await.is_err());
    save_other_host(&saved.book).await;
    rig.links.wake();
    timeout(STEP_TIMEOUT, probes.wait_for(|count| *count == 1))
        .await
        .unwrap()
        .unwrap();
    assert!(original.upgrade().is_some_and(|lease| lease.is_open()));
    assert_eq!(*rig.status.borrow(), LinkStatus::Connected);
    assert_eq!(rig.targets(), [ADDRESS]);
}

async fn set_tmux_tabs(book: &HostBook, host: &HostId, enabled: bool) {
    book.edit(|inventory| {
        let mut saved = inventory.host(host).unwrap().clone();
        saved.settings.tmux_tabs = Some(enabled);
        inventory.put_host(saved)
    })
    .await
    .unwrap();
}

async fn assert_tmux_tabs_keep_link(rig: &Rig, saved: &SavedFixture, transport: Arc<Transport>) {
    let original = Arc::downgrade(&transport);
    let mut probes = transport.probes.subscribe();
    drop(transport);
    set_tmux_tabs(&saved.book, &rig.host, true).await;
    rig.links.wake();
    timeout(STEP_TIMEOUT, probes.wait_for(|count| *count == 1))
        .await
        .unwrap()
        .unwrap();
    assert!(original.upgrade().is_some_and(|lease| lease.is_open()));
    assert_eq!(*rig.status.borrow(), LinkStatus::Connected);
    assert_eq!(rig.targets(), [ADDRESS]);
}

#[tokio::test(start_paused = true)]
async fn enabling_tmux_tabs_keeps_a_password_authenticated_link() {
    let (mut rig, saved) = saved_rig(false).await;
    *rig.connector.reply.lock().unwrap() = DialReply::Password;
    let (prompter, shown, answer) = password_prompt();
    rig.links.reconnect(&rig.host, prompter).await;
    timeout(STEP_TIMEOUT, shown.notified()).await.unwrap();
    answer
        .send(Answer::Secret(Secret::new("test password".into())))
        .unwrap();
    rig.wait_for(|status| *status == LinkStatus::Connected)
        .await;
    let transport = rig.newest();
    assert_tmux_tabs_keep_link(&rig, &saved, transport).await;
}

#[tokio::test(start_paused = true)]
async fn enabling_tmux_tabs_keeps_a_live_link_with_the_vault_locked() {
    let (mut rig, saved) = saved_rig(true).await;
    let transport = rig.online().await;
    saved.vault.lock().await;
    assert!(rig.source.login(&rig.host).await.is_err());
    assert_tmux_tabs_keep_link(&rig, &saved, transport).await;
}

#[tokio::test(start_paused = true)]
async fn disabling_tmux_tabs_still_cancels_the_pending_private_sign_in() {
    let (rig, saved) = saved_rig(false).await;
    set_tmux_tabs(&saved.book, &rig.host, true).await;
    let login = Login::resolve(&saved.book, &saved.vault, &rig.host, &saved.user)
        .await
        .unwrap();
    *rig.connector.reply.lock().unwrap() = DialReply::Password;
    let (prompter, shown, _answer) = password_prompt();
    let attempt = tokio::spawn({
        let host = rig.host.clone();
        let connections = Arc::clone(&rig.connections);
        async move {
            connections
                .reserve_dial(&host)
                .await
                .unwrap()
                .connect(&login, prompter, Arc::clone(&login.credentials), false)
                .await
        }
    });
    timeout(STEP_TIMEOUT, shown.notified()).await.unwrap();
    set_tmux_tabs(&saved.book, &rig.host, false).await;
    assert!(matches!(
        timeout(STEP_TIMEOUT, attempt).await.unwrap().unwrap(),
        Err(ConnectError::LoginChanged)
    ));
}

#[tokio::test(start_paused = true)]
async fn changing_the_saved_route_replaces_the_transport() {
    let (mut rig, saved) = saved_rig(false).await;
    let transport = rig.online().await;
    let original = Arc::downgrade(&transport);
    drop(transport);
    saved
        .book
        .edit(|inventory| {
            let mut host = inventory.host(&rig.host).unwrap().clone();
            host.address = HostName::parse("new-db.example").unwrap();
            inventory.put_host(host)
        })
        .await
        .unwrap();
    rig.wait_for_dials(2).await;
    rig.wait_for(|status| *status == LinkStatus::Connected)
        .await;
    assert_eq!(rig.targets(), [ADDRESS, "new-db.example"]);
    assert!(original.upgrade().is_none());
}

#[tokio::test(start_paused = true)]
async fn an_unrelated_save_keeps_the_pending_manual_reconnect_prompt() {
    let (mut rig, saved) = saved_rig(false).await;
    *rig.connector.reply.lock().unwrap() = DialReply::Password;
    let (prompter, shown, answer) = password_prompt();
    rig.links.reconnect(&rig.host, prompter).await;
    timeout(STEP_TIMEOUT, shown.notified()).await.unwrap();
    save_other_host(&saved.book).await;
    tokio::task::yield_now().await;
    assert!(
        answer
            .send(Answer::Secret(Secret::new("test password".into())))
            .is_ok()
    );
    rig.wait_for(|status| *status == LinkStatus::Connected)
        .await;
    assert_eq!(rig.targets(), [ADDRESS]);
}

#[tokio::test(start_paused = true)]
async fn an_unrelated_save_keeps_pending_private_authentication() {
    let (rig, saved) = saved_rig(false).await;
    *rig.connector.reply.lock().unwrap() = DialReply::Password;
    let (prompter, shown, answer) = password_prompt();
    let attempt = tokio::spawn({
        let connections = Arc::clone(&rig.connections);
        let host = rig.host.clone();
        let login = Login::resolve(&saved.book, &saved.vault, &host, &saved.user)
            .await
            .unwrap();
        async move {
            connections
                .reserve_dial(&host)
                .await
                .unwrap()
                .connect(&login, prompter, Arc::clone(&login.credentials), true)
                .await
        }
    });
    timeout(STEP_TIMEOUT, shown.notified()).await.unwrap();
    save_other_host(&saved.book).await;
    tokio::task::yield_now().await;
    assert!(
        answer
            .send(Answer::Secret(Secret::new("test password".into())))
            .is_ok()
    );
    assert!(attempt.await.unwrap().unwrap().is_open());
    assert_eq!(rig.targets(), [ADDRESS]);
}

struct ManualOnly;

impl Prompter for ManualOnly {
    fn ask(&self, _prompt: Prompt) -> BoxFuture<'_, Answer> {
        panic!("automatic sign-in reused the manual prompter");
    }
}

#[tokio::test(start_paused = true)]
async fn an_automatic_password_prompt_needs_attention_without_an_answer_or_retry() {
    let mut rig = Rig::new(Snapshot::Fresh);
    rig.links.reconnect(&rig.host, Arc::new(ManualOnly)).await;
    rig.wait_for(|status| *status == LinkStatus::Connected)
        .await;
    *rig.connector.reply.lock().unwrap() = DialReply::Password;
    rig.newest().disconnect();
    rig.wait_for(|status| matches!(status, LinkStatus::Reconnecting { .. }))
        .await;
    assert_eq!(
        rig.wait_for(|status| matches!(status, LinkStatus::NeedsAttention { .. }))
            .await,
        LinkStatus::NeedsAttention {
            reason: "Sign-in needs you".into(),
            retry_at_ms: None
        }
    );
    rig.links.wake();
    tick(Duration::from_secs(600)).await;
    assert_eq!(rig.targets(), [ADDRESS, ADDRESS]);
}

#[tokio::test(start_paused = true)]
async fn revising_the_host_cancels_an_in_flight_dial_before_its_replacement() {
    let mut rig = Rig::new(Snapshot::Fresh);
    *rig.connector.reply.lock().unwrap() = DialReply::Stall;
    rig.reconnect().await;
    rig.wait_for_dials(1).await;
    assert_eq!(rig.connector.in_flight.load(Ordering::Relaxed), 1);

    let moved = "new-db.example";
    *rig.connector.reply.lock().unwrap() = DialReply::Up;
    *rig.source.address.lock().unwrap() = moved;
    rig.source.revision.send_replace(1);
    rig.wait_for(|status| *status == LinkStatus::Connected)
        .await;
    assert_eq!(rig.targets(), [ADDRESS, moved]);
    assert_eq!(rig.connector.in_flight.load(Ordering::Relaxed), 0);
    assert_eq!(rig.connector.peak_in_flight.load(Ordering::Relaxed), 1);
    assert!(
        rig.connections
            .live(&login(rig.host.as_str(), ADDRESS))
            .is_none()
    );
    assert!(
        rig.connections
            .live(&login(rig.host.as_str(), moved))
            .is_some()
    );
}

#[tokio::test(start_paused = true)]
async fn editing_credentials_under_the_same_identity_rejects_the_in_flight_dial() {
    let mut rig = Rig::new(Snapshot::Fresh);
    *rig.source.password.lock().unwrap() = Some("fixture-old");
    *rig.connector.reply.lock().unwrap() = DialReply::Wait;
    rig.reconnect().await;
    rig.wait_for_dials(1).await;
    assert_eq!(rig.connector.in_flight.load(Ordering::Relaxed), 1);

    // A vault-only change is invisible to the HostBook revision stream.
    *rig.source.password.lock().unwrap() = Some("fixture-new");
    *rig.connector.reply.lock().unwrap() = DialReply::Up;
    rig.connector.release.notify_one();
    rig.wait_for(|status| matches!(status, LinkStatus::Reconnecting { .. }))
        .await;
    let current = rig.source.login(&rig.host).await.unwrap();
    assert!(rig.connections.live(&current).is_none());
    assert_eq!(rig.targets(), [ADDRESS]);

    rig.wait_for(|status| *status == LinkStatus::Connected)
        .await;
    assert_eq!(rig.targets(), [ADDRESS, ADDRESS]);
    assert!(rig.connections.live(&current).is_some());
}

#[tokio::test(start_paused = true)]
async fn a_credential_edit_during_the_final_login_read_fences_publication() {
    let mut rig = Rig::new(Snapshot::Fresh);
    *rig.source.password.lock().unwrap() = Some("fixture-old");
    rig.source.rotate_after_read.store(2, Ordering::Relaxed);
    rig.reconnect().await;
    rig.wait_for(|status| matches!(status, LinkStatus::Reconnecting { .. }))
        .await;
    assert_eq!(rig.targets(), [ADDRESS]);
    let current = rig.source.login(&rig.host).await.unwrap();
    assert!(rig.connections.live(&current).is_none());
    rig.wait_for(|status| *status == LinkStatus::Connected)
        .await;
    assert!(rig.connections.live(&current).is_some());
}

#[tokio::test(start_paused = true)]
async fn reconnect_never_resends_an_already_dispatched_command() {
    let mut rig = Rig::new(Snapshot::Fresh);
    let old = rig.online().await;
    let _ = old.open_control("echo user command").await;
    assert_eq!(old.commands.load(Ordering::Relaxed), 1);
    *old.reply.lock().unwrap() = ProbeReply::Failed;
    rig.links.wake();
    rig.wait_for(|status| matches!(status, LinkStatus::Reconnecting { .. }))
        .await;
    rig.wait_for(|status| *status == LinkStatus::Connected)
        .await;
    assert_eq!(rig.newest().commands.load(Ordering::Relaxed), 0);
    assert_eq!(old.commands.load(Ordering::Relaxed), 1);
}

#[tokio::test(start_paused = true)]
async fn disabling_cancels_an_independent_shared_dial() {
    let mut rig = Rig::new(Snapshot::Fresh);
    *rig.connector.reply.lock().unwrap() = DialReply::Stall;
    let opening = tokio::spawn({
        let connections = Arc::clone(&rig.connections);
        async move { connections.acquire(&login("db", ADDRESS), prompter()).await }
    });
    rig.wait_for_dials(1).await;
    rig.links.disable(&rig.host, true).await;
    assert_eq!(*rig.status.borrow(), LinkStatus::Disabled);
    assert!(matches!(
        opening.await.unwrap(),
        Err(ConnectError::HostDisabled)
    ));
    assert_eq!(rig.connector.in_flight.load(Ordering::Relaxed), 0);
    let current = login("db", ADDRESS);
    assert!(matches!(
        rig.connections.acquire(&current, prompter()).await,
        Err(ConnectError::HostDisabled)
    ));
    assert!(rig.connections.live(&current).is_none());
    assert_eq!(rig.targets(), [ADDRESS]);

    *rig.connector.reply.lock().unwrap() = DialReply::Up;
    rig.links.disable(&rig.host, false).await;
    rig.wait_for(|status| *status == LinkStatus::Idle).await;
    assert!(rig.connections.acquire(&current, prompter()).await.is_ok());
}

#[tokio::test(start_paused = true)]
async fn an_authorization_revision_cancels_a_pending_handshake() {
    let mut rig = Rig::new(Snapshot::Fresh);
    *rig.connector.reply.lock().unwrap() = DialReply::Stall;
    rig.reconnect().await;
    rig.wait_for_dials(1).await;
    assert_eq!(rig.connector.in_flight.load(Ordering::Relaxed), 1);
    {
        let _edit = AuthorizationEdit::begin(&rig.source.authorization);
        *rig.source.password.lock().unwrap() = Some("fixture-new");
    }
    rig.wait_for(|status| matches!(status, LinkStatus::Reconnecting { .. }))
        .await;
    assert_eq!(rig.connector.in_flight.load(Ordering::Relaxed), 0);
    assert_eq!(rig.targets(), [ADDRESS]);
    assert!(rig.connections.live(&login("db", ADDRESS)).is_none());
    *rig.connector.reply.lock().unwrap() = DialReply::Up;
    rig.wait_for(|status| *status == LinkStatus::Connected)
        .await;
}

#[tokio::test(start_paused = true)]
async fn a_control_prepared_before_removal_cannot_disable_the_recreated_host() {
    let rig = Rig::new(Snapshot::Fresh);
    let delayed = rig.links.disable(&rig.host, true);
    rig.links.remove(&rig.host);
    let current = rig.links.status(&rig.host);
    assert!(!delayed.await);
    assert_eq!(*current.borrow(), LinkStatus::Idle);
}

#[tokio::test(start_paused = true)]
async fn retiring_a_host_cancels_a_pending_dial_and_a_queued_control() {
    let mut rig = Rig::new(Snapshot::Fresh);
    *rig.connector.reply.lock().unwrap() = DialReply::Stall;
    rig.reconnect().await;
    rig.wait_for_dials(1).await;

    let mut queued = std::pin::pin!(rig.links.disable(&rig.host, true));
    poll_fn(|cx| {
        assert!(queued.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    rig.links.remove(&rig.host);
    assert!(!queued.await);
    let closed = timeout(STEP_TIMEOUT, rig.status.wait_for(|_| false)).await;
    assert!(closed.unwrap().is_err());
    assert_eq!(rig.connector.in_flight.load(Ordering::Relaxed), 0);
    assert_eq!(rig.targets(), [ADDRESS]);
}

#[tokio::test(start_paused = true)]
async fn retiring_the_supervisor_preserves_an_independently_held_shared_lease() {
    let mut rig = Rig::new(Snapshot::Fresh);
    let transport = rig.online().await;
    let current = login(rig.host.as_str(), ADDRESS);
    let shared = rig.connections.acquire(&current, prompter()).await.unwrap();
    assert!(Arc::ptr_eq(
        &(Arc::clone(&transport) as Arc<dyn SshConnection>),
        &shared
    ));
    *transport.reply.lock().unwrap() = ProbeReply::Silent;
    rig.links.wake();
    transport.wait_for_probe().await;

    rig.links.remove(&rig.host);
    let closed = timeout(STEP_TIMEOUT, rig.status.wait_for(|_| false)).await;
    assert!(closed.unwrap().is_err());
    advance(ANSWER).await;
    assert!(shared.is_open());
    assert!(rig.connections.live(&current).is_none());

    rig.status = rig.links.status(&rig.host);
    rig.online().await;
    assert_eq!(rig.targets(), [ADDRESS, ADDRESS]);
    assert!(shared.is_open());
}

#[tokio::test(start_paused = true)]
async fn a_recreated_host_does_not_inherit_the_old_disabled_mode() {
    let mut rig = Rig::new(Snapshot::Fresh);
    assert!(rig.links.disable(&rig.host, true).await);
    rig.links.remove(&rig.host);
    rig.status = rig.links.status(&rig.host);
    rig.online().await;
    assert_eq!(rig.targets(), [ADDRESS]);
}

#[tokio::test(start_paused = true)]
async fn a_removed_host_is_forgotten_even_without_a_supervisor() {
    let rig = Rig::new(Snapshot::Fresh);
    let current = login("other", ADDRESS);
    let shared = rig.connections.acquire(&current, prompter()).await.unwrap();
    rig.links.remove(&current.host);
    assert!(rig.connections.live(&current).is_none());
    assert!(shared.is_open());
    let replacement = rig.connections.acquire(&current, prompter()).await.unwrap();
    assert!(!Arc::ptr_eq(&shared, &replacement));
    assert!(shared.is_open());
    assert_eq!(rig.targets(), [ADDRESS, ADDRESS]);
}

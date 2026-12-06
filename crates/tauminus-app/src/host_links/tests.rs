// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::future::poll_fn;
use std::sync::Weak;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::Poll;

use tauminus_domain::{
    Forward, Host, HostName, HostRef, IdentityId, Label, LinkTuning, SessionOptions, SshTarget,
    TerminalSize, UserName,
};
use tokio::time::advance;

use crate::HostBook;
use crate::fakes::{FakeConnection, FakeHostStore, login, prompter};
use crate::ports::{
    Answer, Credentials, ForwardHandle, Prompt, ScriptOutcome, Secret, SftpPort, SshConnector,
    SshLink, TerminalStream, TunnelError,
};
use crate::settings::{MemorySettingsStore, SettingsBook};
use crate::state::MemoryStateStore;
use crate::vault::{IdentityInput, Vault, tests::vault};
use tauminus_domain::settings::{Registry, Scope, Value};

use super::*;

const ADDRESS: &str = "db.example";
const UNAVAILABLE: &str = "Remote inventory is unavailable";
const STEP_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Snapshot {
    Pending,
    Fresh,
    Unavailable,
    TmuxObserved(&'static str),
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
    /// The connect limit the next login carries, as the settings would give it.
    tuning: Mutex<LinkTuning>,
    /// How many jump hosts the next login has.
    jumps: Mutex<usize>,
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
                        class: ConnectionErrorClass::Authentication,
                        reason: error.to_string(),
                    })
            });
        }
        let mut login = login(host.as_str(), *self.address.lock().unwrap())
            .with_sign_in_sources([self.authorization.subscribe()]);
        login.target.tuning = *self.tuning.lock().unwrap();
        login.target.jumps = (0..*self.jumps.lock().unwrap())
            .map(|n| {
                let user = UserName::parse("me").unwrap();
                let host = HostName::parse(&format!("hop{n}.example")).unwrap();
                tauminus_domain::Endpoint::new(user, host, 22).unwrap()
            })
            .collect();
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

    fn auto_reconnect(&self, host: &HostId) -> bool {
        self.saved
            .as_ref()
            .is_none_or(|saved| saved.book.link_settings(host).auto_reconnect)
    }

    fn refresh<'a>(
        &'a self,
        _host: &'a HostId,
        _connection: &'a Arc<dyn SshConnection>,
    ) -> BoxFuture<'a, Result<CheckedSnapshot, String>> {
        let authorization = self.authorization.subscribe();
        let mut snapshot = self.snapshot.subscribe();
        Box::pin(async move {
            match *snapshot
                .wait_for(|state| *state != Snapshot::Pending)
                .await
                .unwrap()
            {
                Snapshot::Fresh => Ok(CheckedSnapshot::new(
                    Ok(HostSnapshot {
                        tmux: TmuxSessionScan::NotRunning,
                        tmux_version: TmuxVersionRead::NotAsked,
                        herdr: HerdrScan::Absent,
                        journal: Some(JournalCursor {
                            generation: 1,
                            created_ms: 100,
                            offset: 42,
                        }),
                    }),
                    [authorization],
                )),
                Snapshot::Unavailable => Err(UNAVAILABLE.into()),
                Snapshot::TmuxObserved(reason) => Ok(CheckedSnapshot::new(
                    Err(IncompleteState {
                        reason: reason.into(),
                        tmux: Some(Arc::new(TmuxSessionScan::NotRunning)),
                    }),
                    [authorization],
                )),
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
    /// The first address never answers: the dial takes this long, then connects.
    Delay(Duration),
}

struct Connector {
    reply: Mutex<DialReply>,
    release: Notify,
    targets: watch::Sender<Vec<String>>,
    /// What each dial was told: the limit, the keepalive and the jump hosts.
    dialed: Mutex<Vec<(LinkTuning, Vec<String>)>>,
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
            self.dialed.lock().unwrap().push((
                target.tuning,
                target.jumps.iter().map(ToString::to_string).collect(),
            ));
            self.targets.send_modify(|targets| {
                targets.push(target.destination.host.as_str().into());
            });
            match reply {
                DialReply::Up => {}
                DialReply::Stall => pending::<()>().await,
                DialReply::Wait => self.release.notified().await,
                DialReply::Delay(wait) => sleep(wait).await,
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
            dialed: Mutex::default(),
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
            tuning: Mutex::new(LinkTuning::default()),
            jumps: Mutex::new(0),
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
        self.wait_for(|status| matches!(status, LinkStatus::Connected(_)))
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
    rig.wait_for(|status| matches!(status, LinkStatus::Connected(_)))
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
    rig.wait_for(|status| matches!(status, LinkStatus::Connected(_)))
        .await;
    let state = second.borrow_and_update();
    let LinkStatus::Connected(snapshot) = &*state else {
        panic!("complete state must be published")
    };
    assert_eq!(snapshot.tmux, TmuxSessionScan::NotRunning);
    assert_eq!(snapshot.herdr, HerdrScan::Absent);
    assert_eq!(
        snapshot.journal,
        Some(JournalCursor {
            generation: 1,
            created_ms: 100,
            offset: 42
        })
    );
    assert_eq!(rig.targets(), [ADDRESS]);
    assert!(held.is_open());
}

#[tokio::test(start_paused = true)]
async fn a_failed_snapshot_source_leaves_heartbeat_and_retry_active() {
    for reason in ["Herdr read failed", "Journal read failed"] {
        let mut rig = Rig::new(Snapshot::TmuxObserved(reason));
        rig.reconnect().await;
        let status = rig
            .wait_for(|status| matches!(status, LinkStatus::StateUnavailable(_)))
            .await;
        let LinkStatus::StateUnavailable(state) = status else {
            panic!("expected partial state");
        };
        assert_eq!(state.reason, reason);
        assert_eq!(state.tmux.as_deref(), Some(&TmuxSessionScan::NotRunning));

        let held = rig.newest();
        rig.links.wake();
        held.wait_for_probe().await;
        assert!(matches!(
            *rig.status.borrow(),
            LinkStatus::StateUnavailable(_)
        ));
        *held.reply.lock().unwrap() = ProbeReply::Failed;
        rig.links.wake();
        rig.wait_for(|status| matches!(status, LinkStatus::Reconnecting { attempt: 1, .. }))
            .await;
        assert!(!held.is_open());
    }
}

#[tokio::test(start_paused = true)]
async fn a_revoked_refresh_cannot_publish_complete_or_partial_snapshot_data() {
    for outcome in [Snapshot::Fresh, Snapshot::TmuxObserved("Herdr read failed")] {
        let mut rig = Rig::new(Snapshot::Pending);
        rig.reconnect().await;
        rig.wait_for(|state| matches!(state, LinkStatus::Syncing))
            .await;
        timeout(STEP_TIMEOUT, async {
            while rig.source.snapshot.receiver_count() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        drop(AuthorizationEdit::begin(&rig.source.authorization));
        rig.source.snapshot.send_replace(outcome);
        let status = rig
            .wait_for(|state| matches!(state, LinkStatus::StateUnavailable(_)))
            .await;
        let LinkStatus::StateUnavailable(state) = status else {
            panic!("expected unavailable state");
        };
        assert!(state.tmux.is_none());
        assert!(state.reason.contains("authorization changed"));

        let held = rig.newest();
        assert!(held.is_open());
        rig.links.wake();
        held.wait_for_probe().await;
        assert!(matches!(
            *rig.status.borrow(),
            LinkStatus::StateUnavailable(_)
        ));
        assert_eq!(rig.targets(), [ADDRESS]);
    }
}

#[tokio::test(start_paused = true)]
async fn waking_probes_the_live_transport_before_replacing_it() {
    let mut rig = Rig::new(Snapshot::Fresh);
    let first = rig.online().await;
    rig.links.wake();
    first.wait_for_probe().await;
    assert!(matches!(*rig.status.borrow(), LinkStatus::Connected(_)));
    assert!(first.is_open());
    assert_eq!(rig.targets(), [ADDRESS]);

    *first.reply.lock().unwrap() = ProbeReply::Failed;
    rig.links.wake();
    rig.wait_for(|status| matches!(status, LinkStatus::Reconnecting { attempt: 1, .. }))
        .await;
    assert!(!first.is_open());
    rig.wait_for(|status| matches!(status, LinkStatus::Connected(_)))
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
    assert!(matches!(*rig.status.borrow(), LinkStatus::Connected(_)));
    tick(Duration::from_millis(1)).await;
    rig.wait_for(|status| matches!(status, LinkStatus::Reconnecting { .. }))
        .await;
    assert_eq!(started.elapsed(), Duration::from_secs(15));
    assert!(!first.is_open());
}

#[tokio::test(start_paused = true)]
async fn the_link_keeps_its_last_fresh_state_for_late_subscribers() {
    let mut rig = Rig::new(Snapshot::Fresh);
    let mut last = rig.links.watch(&rig.host);
    assert!(last.current().1.at_ms.is_none());
    assert!(last.current().1.snapshot.is_none());
    let connection = rig.online().await;
    let read_at = last.current().1.at_ms;
    assert!(read_at.is_some());
    // Some time after the read, by the wall clock the record keeps, the
    // link is lost.
    while SystemClock.unix_ms() <= read_at.unwrap() {
        tokio::task::yield_now().await;
    }
    connection.disconnect();
    rig.wait_for(|status| matches!(status, LinkStatus::Reconnecting { .. }))
        .await;
    // Down, the link still has the state it read and the time it read it,
    // not the time of the loss; a handle taken now reads the same.
    let late = rig.links.watch(&rig.host).current().1;
    assert!(late.snapshot.is_some());
    assert_eq!(late.at_ms, read_at);
    assert_eq!(late.at_ms, last.current().1.at_ms);
}

#[tokio::test(start_paused = true)]
async fn a_connected_status_is_read_with_the_time_of_its_own_snapshot() {
    let mut rig = Rig::new(Snapshot::Fresh);
    let mut view = rig.links.watch(&rig.host);
    let mut read = Vec::new();
    // Two reads of the host, one per connection: each connected status is
    // read with the record of that very snapshot.
    for _ in 0..2 {
        let connection = rig.online().await;
        let (status, fresh) = view.current();
        let LinkStatus::Connected(snapshot) = &status else {
            panic!("connected: {status:?}");
        };
        let recorded = fresh.snapshot.expect("a connected status has its record");
        assert!(Arc::ptr_eq(snapshot, &recorded));
        assert!(fresh.at_ms.is_some());
        read.push(recorded);
        connection.disconnect();
        rig.wait_for(|status| matches!(status, LinkStatus::Reconnecting { .. }))
            .await;
    }
    assert!(!Arc::ptr_eq(&read[0], &read[1]));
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
    rig.wait_for(|status| matches!(status, LinkStatus::Connected(_)))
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
    assert!(matches!(*rig.status.borrow(), LinkStatus::Connected(_)));
    assert_eq!(rig.targets(), [ADDRESS]);
}

async fn set_history(book: &HostBook, host: &HostId, enabled: bool) {
    book.edit(|inventory| {
        let mut saved = inventory.host(host).unwrap().clone();
        saved.settings.history = Some(enabled);
        inventory.put_host(saved)
    })
    .await
    .unwrap();
}

/// A setting the session options carry, which a pending private sign-in
/// must not outlive.
async fn set_forward_agent(book: &HostBook, host: &HostId, enabled: bool) {
    book.edit(|inventory| {
        let mut saved = inventory.host(host).unwrap().clone();
        saved.settings.forward_agent = Some(enabled);
        inventory.put_host(saved)
    })
    .await
    .unwrap();
}

async fn assert_history_keeps_link(rig: &Rig, saved: &SavedFixture, transport: Arc<Transport>) {
    let original = Arc::downgrade(&transport);
    let mut probes = transport.probes.subscribe();
    drop(transport);
    set_history(&saved.book, &rig.host, true).await;
    rig.links.wake();
    timeout(STEP_TIMEOUT, probes.wait_for(|count| *count == 1))
        .await
        .unwrap()
        .unwrap();
    assert!(original.upgrade().is_some_and(|lease| lease.is_open()));
    assert!(matches!(*rig.status.borrow(), LinkStatus::Connected(_)));
    assert_eq!(rig.targets(), [ADDRESS]);
}

#[tokio::test(start_paused = true)]
async fn changing_a_setting_the_link_ignores_keeps_a_password_authenticated_link() {
    let (mut rig, saved) = saved_rig(false).await;
    *rig.connector.reply.lock().unwrap() = DialReply::Password;
    let (prompter, shown, answer) = password_prompt();
    rig.links.reconnect(&rig.host, prompter).await;
    timeout(STEP_TIMEOUT, shown.notified()).await.unwrap();
    answer
        .send(Answer::Secret(Secret::new("test password".into())))
        .unwrap();
    rig.wait_for(|status| matches!(status, LinkStatus::Connected(_)))
        .await;
    let transport = rig.newest();
    assert_history_keeps_link(&rig, &saved, transport).await;
}

#[tokio::test(start_paused = true)]
async fn changing_a_setting_the_link_ignores_keeps_a_live_link_with_the_vault_locked() {
    let (mut rig, saved) = saved_rig(true).await;
    let transport = rig.online().await;
    saved.vault.lock().await;
    assert!(rig.source.login(&rig.host).await.is_err());
    assert_history_keeps_link(&rig, &saved, transport).await;
}

#[tokio::test(start_paused = true)]
async fn changing_a_setting_still_cancels_the_pending_private_sign_in() {
    let (rig, saved) = saved_rig(false).await;
    set_forward_agent(&saved.book, &rig.host, true).await;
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
    set_forward_agent(&saved.book, &rig.host, false).await;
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
    rig.wait_for(|status| matches!(status, LinkStatus::Connected(_)))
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
    rig.wait_for(|status| matches!(status, LinkStatus::Connected(_)))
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
    rig.wait_for(|status| matches!(status, LinkStatus::Connected(_)))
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
            retry_at_ms: None,
            class: ConnectionErrorClass::Authentication,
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
    rig.wait_for(|status| matches!(status, LinkStatus::Connected(_)))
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

    rig.wait_for(|status| matches!(status, LinkStatus::Connected(_)))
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
    rig.wait_for(|status| matches!(status, LinkStatus::Connected(_)))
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
    rig.wait_for(|status| matches!(status, LinkStatus::Connected(_)))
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
    rig.wait_for(|status| matches!(status, LinkStatus::Connected(_)))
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
async fn a_link_entry_keeps_its_incarnation_and_a_recreated_one_has_a_greater() {
    let rig = Rig::new(Snapshot::Fresh);
    let (first, one) = rig.links.status_with_incarnation(&rig.host);
    let (again, same) = rig.links.status_with_incarnation(&rig.host);
    assert_eq!(one, same, "a second look at the entry numbered it again");
    assert!(first.same_channel(&again));
    rig.links.remove(&rig.host);
    let (second, two) = rig.links.status_with_incarnation(&rig.host);
    assert!(two > one);
    assert!(!second.same_channel(&first));
    // The numbers are the links', not the host's: another host's is another.
    let other = HostId::parse("other").unwrap();
    assert!(rig.links.status_with_incarnation(&other).1 > two);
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

/// The real settings book over memory stores, read by the book of saved hosts.
async fn settings_for(saved: &SavedFixture) -> Arc<SettingsBook> {
    let settings = Arc::new(
        SettingsBook::open(
            Registry::builtin(),
            Arc::new(MemorySettingsStore::new()),
            Arc::new(MemoryStateStore::new()),
        )
        .await
        .unwrap(),
    );
    assert!(saved.book.set_link_settings(Arc::clone(&settings) as _));
    settings
}

async fn put(settings: &SettingsBook, scope: Scope, id: &str, value: Value) {
    settings.write(&scope, id, value).await.unwrap();
}

fn seconds(n: u64) -> Duration {
    Duration::from_secs(n)
}

#[tokio::test(start_paused = true)]
async fn a_link_connect_reads_the_connection_settings_when_it_starts() {
    let (mut rig, saved) = saved_rig(false).await;
    let settings = settings_for(&saved).await;
    let host = HostId::parse("db").unwrap();

    // With nothing saved a connect has the limits it always had.
    rig.online().await;
    // Saved while the link is up: nothing is dialled again.
    put(&settings, Scope::App, "connections.timeout", Value::Int(60)).await;
    put(
        &settings,
        Scope::App,
        "connections.keepalive",
        Value::Int(120),
    )
    .await;
    put(
        &settings,
        Scope::App,
        "connections.jump",
        Value::Text("ops@gate:2200".into()),
    )
    .await;
    assert_eq!(rig.targets().len(), 1);

    // The next connect carries the App values.
    rig.online().await;
    // A host override beats the App value, for that host only.
    let scope = Scope::Host(host);
    settings
        .write(&scope, "connections.timeout", Value::Int(5))
        .await
        .unwrap();
    settings
        .write(&scope, "connections.keepalive", Value::Int(0))
        .await
        .unwrap();
    settings
        .write(&scope, "connections.jump", Value::Text("other".into()))
        .await
        .unwrap();
    rig.online().await;

    let dialed = rig.connector.dialed.lock().unwrap().clone();
    let tuning = |t: u64, k: Option<u64>| LinkTuning {
        connect_timeout: seconds(t),
        keepalive: k.map(seconds),
    };
    assert_eq!(
        dialed,
        [
            (tuning(15, Some(15)), vec![]),
            (tuning(60, Some(120)), vec!["ops@gate:2200".to_owned()]),
            (tuning(5, None), vec!["ops@other".to_owned()]),
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn a_host_that_sets_its_own_path_keeps_it_over_the_default_jump_host() {
    let (mut rig, saved) = saved_rig(false).await;
    let settings = settings_for(&saved).await;
    settings
        .write(
            &Scope::App,
            "connections.jump",
            Value::Text("default-gate".into()),
        )
        .await
        .unwrap();
    saved
        .book
        .edit(|inventory| {
            let mut host = inventory
                .host(&HostId::parse("db").unwrap())
                .unwrap()
                .clone();
            host.settings.jumps = Some(vec![]);
            inventory.put_host(host)
        })
        .await
        .unwrap();
    rig.online().await;
    let dialed = rig.connector.dialed.lock().unwrap().clone();
    assert_eq!(dialed.len(), 1);
    assert_eq!(dialed[0].1, Vec::<String>::new());
}

#[tokio::test(start_paused = true)]
async fn auto_reconnect_off_leaves_a_dropped_link_down_until_reconnect() {
    let (mut rig, saved) = saved_rig(false).await;
    let settings = settings_for(&saved).await;
    let off = |scope: Scope, on: bool| {
        let settings = Arc::clone(&settings);
        async move {
            settings
                .write(&scope, "connections.autoReconnect", Value::Bool(on))
                .await
                .unwrap();
        }
    };
    off(Scope::App, false).await;
    // The setting is read when the connect starts: this one was dialled with it off.
    rig.online().await.disconnect();
    let down = rig
        .wait_for(|status| matches!(status, LinkStatus::Unreachable { .. }))
        .await;
    assert!(matches!(down, LinkStatus::Unreachable { .. }), "{down:?}");
    tick(Duration::from_secs(600)).await;
    assert_eq!(rig.targets().len(), 1);
    assert!(matches!(
        *rig.status.borrow(),
        LinkStatus::Unreachable { .. }
    ));

    // A host override turns it back on for this host; the next connect reads it.
    off(Scope::Host(rig.host.clone()), true).await;
    rig.online().await.disconnect();
    rig.wait_for(|status| matches!(status, LinkStatus::Reconnecting { .. }))
        .await;
    tick(Duration::from_secs(120)).await;
    assert!(rig.targets().len() > 2);
}

#[tokio::test(start_paused = true)]
async fn a_default_identity_is_used_by_a_host_without_one_and_not_by_a_host_with_one() {
    let (rig, saved) = saved_rig(true).await;
    let settings = settings_for(&saved).await;
    let host = HostId::parse("db").unwrap();
    let own = saved.book.identity(&host).await.unwrap().unwrap();
    settings
        .write(
            &Scope::App,
            "connections.identity",
            Value::Text("fallback".into()),
        )
        .await
        .unwrap();
    // The host's own identity wins.
    assert_eq!(saved.book.identity(&host).await.unwrap(), Some(own));
    saved
        .book
        .edit(|inventory| {
            let mut other = inventory.host(&host).unwrap().clone();
            other.settings.identity = None;
            inventory.put_host(other)
        })
        .await
        .unwrap();
    assert_eq!(
        saved.book.identity(&host).await.unwrap(),
        Some(IdentityId::parse("fallback").unwrap())
    );
    drop(rig);
}

/// Answers the login gate with a fixed decision and counts the questions.
struct FixedGate {
    refuse: bool,
    asked: AtomicUsize,
    /// The identity each question carried.
    seen: Mutex<Vec<Option<IdentityId>>>,
    /// Runs while the question is pending, as a change elsewhere would.
    during: Option<Box<dyn Fn() + Send + Sync>>,
}

impl FixedGate {
    fn new(refuse: bool) -> Self {
        Self {
            refuse,
            asked: AtomicUsize::new(0),
            seen: Mutex::default(),
            during: None,
        }
    }
}

impl crate::LoginGate for FixedGate {
    fn allow<'a>(
        &'a self,
        _book: &'a HostBook,
        _host: &'a HostId,
        identity: Option<&'a IdentityId>,
    ) -> BoxFuture<'a, Result<(), String>> {
        self.seen.lock().unwrap().push(identity.cloned());
        self.asked.fetch_add(1, Ordering::Relaxed);
        if let Some(during) = &self.during {
            during();
        }
        let refuse = self.refuse;
        Box::pin(async move {
            if refuse {
                Err("waits for review".to_owned())
            } else {
                Ok(())
            }
        })
    }
}

#[tokio::test]
async fn a_login_asks_the_gate_before_it_reads_the_identity() {
    let (_rig, saved) = saved_rig(true).await;
    // Locked, reading the identity fails with Locked. So the answer a refused login gets
    // shows which came first: the gate's refusal means no credential was asked for.
    saved.vault.lock().await;
    let host = HostId::parse("db").unwrap();
    for (refuse, resolve_transport) in [(true, true), (true, false), (false, true), (false, false)]
    {
        let gate = FixedGate::new(refuse);
        let got = if resolve_transport {
            Login::resolve_transport_gated(
                &saved.book,
                &saved.vault,
                &host,
                &saved.user,
                Some(&gate),
            )
            .await
        } else {
            Login::resolve_gated(&saved.book, &saved.vault, &host, &saved.user, Some(&gate)).await
        };
        assert_eq!(gate.asked.load(Ordering::Relaxed), 1);
        match (refuse, got) {
            (true, Err(crate::LoginError::Refused(why))) => assert_eq!(why, "waits for review"),
            (false, Err(crate::LoginError::Vault(crate::vault::VaultError::Locked))) => {}
            (refuse, other) => panic!("refuse {refuse}: {other:?}"),
        }
    }
}

#[tokio::test]
async fn a_host_with_no_identity_still_asks_the_gate_and_resolves_when_it_allows() {
    let (_rig, saved) = saved_rig(false).await;
    let host = HostId::parse("db").unwrap();
    let gate = FixedGate::new(false);
    let login =
        Login::resolve_transport_gated(&saved.book, &saved.vault, &host, &saved.user, Some(&gate))
            .await
            .unwrap();
    assert_eq!(gate.asked.load(Ordering::Relaxed), 1);
    assert_eq!(login.identity, None);
}

/// Advances the paused clock by `total` in steps of `step_ms`, so a deadline and the work
/// it bounds that fall in the same jump are not both ready at once.
async fn tick_by_millis(total: Duration, step_ms: u64) {
    let steps = total.as_millis() / u128::from(step_ms);
    for _ in 0..steps {
        tick(Duration::from_millis(step_ms)).await;
    }
}

fn tuned(connect_timeout: u64) -> LinkTuning {
    LinkTuning {
        connect_timeout: seconds(connect_timeout),
        keepalive: None,
    }
}

/// Drops a connected link and lets its automatic retry dial against a host that never
/// answers. Returns the rig with that dial pending.
async fn stalled_automatic_dial(connect_timeout: u64) -> Rig {
    let mut rig = Rig::new(Snapshot::Fresh);
    *rig.source.tuning.lock().unwrap() = tuned(connect_timeout);
    rig.online().await.disconnect();
    *rig.connector.reply.lock().unwrap() = DialReply::Stall;
    // The first retry waits its backoff; then it dials, and stalls.
    rig.wait_for(|status| matches!(status, LinkStatus::Reconnecting { attempt: 1, .. }))
        .await;
    tick(Duration::from_secs(5)).await;
    rig.wait_for_dials(2).await;
    rig
}

#[tokio::test(start_paused = true)]
async fn an_automatic_dial_ends_at_the_budget_the_saved_timeout_gives_not_at_sixty_seconds() {
    // (saved timeout, a moment the dial is still pending, the moment it has ended):
    // the budget is eight phases of the timeout, so 960, 40 and 240 seconds.
    for (saved, pending, ended) in [(120_u64, 959_u64, 961_u64), (5, 39, 41), (30, 239, 241)] {
        let mut rig = stalled_automatic_dial(saved).await;
        assert_eq!(*rig.status.borrow(), LinkStatus::Connecting);
        tick(seconds(pending)).await;
        assert_eq!(
            *rig.status.borrow(),
            LinkStatus::Connecting,
            "saved {saved}"
        );
        assert_eq!(
            rig.connector.in_flight.load(Ordering::Relaxed),
            1,
            "saved {saved}"
        );
        tick(seconds(ended - pending)).await;
        let status = rig
            .wait_for(|status| matches!(status, LinkStatus::Reconnecting { attempt: 2, .. }))
            .await;
        assert!(
            matches!(status, LinkStatus::Reconnecting { .. }),
            "saved {saved}"
        );
        assert_eq!(
            rig.connector.in_flight.load(Ordering::Relaxed),
            0,
            "saved {saved}"
        );
    }
}

/// An automatic reconnect whose first address never answers: the dial takes `wait`
/// before the next address connects. Returns the status `observe` after the dial began.
async fn reconnect_after(
    connect_timeout: u64,
    jumps: usize,
    wait: Duration,
    observe: Duration,
) -> LinkStatus {
    let mut rig = Rig::new(Snapshot::Fresh);
    *rig.source.tuning.lock().unwrap() = tuned(connect_timeout);
    *rig.source.jumps.lock().unwrap() = jumps;
    rig.online().await.disconnect();
    *rig.connector.reply.lock().unwrap() = DialReply::Delay(wait);
    rig.wait_for(|status| matches!(status, LinkStatus::Reconnecting { attempt: 1, .. }))
        .await;
    // The retry waits its backoff, then dials and takes `wait` to get through.
    tick(Duration::from_secs(5)).await;
    rig.wait_for_dials(2).await;
    tick_by_millis(observe, 100).await;
    rig.status.borrow().clone()
}

#[tokio::test(start_paused = true)]
async fn an_automatic_reconnect_still_reaches_the_second_address() {
    // Default 15 s: the first address burns a whole timeout (and a second more
    // for the lookup), then the second answers. One timeout for the whole dial
    // would cancel it; the budget leaves each address its turn.
    let status = reconnect_after(15, 0, seconds(16), seconds(17)).await;
    assert!(matches!(status, LinkStatus::Connected(_)), "{status:?}");
    // Four addresses that all time out and then one that answers.
    let status = reconnect_after(15, 0, seconds(15 * 4 + 1), seconds(62)).await;
    assert!(matches!(status, LinkStatus::Connected(_)), "{status:?}");
}

#[tokio::test(start_paused = true)]
async fn each_hop_of_a_jump_chain_gets_its_own_phases() {
    // Two jump hosts and the host: three hops of eight phases of 10 s, 240 s.
    // A dial that spends 100 s on slow first addresses along the way, more than
    // one hop's budget of 80 s, still connects.
    let status = reconnect_after(10, 2, seconds(100), seconds(101)).await;
    assert!(matches!(status, LinkStatus::Connected(_)), "{status:?}");
    // The same delay with no jump hosts is past its single hop's budget.
    let status = reconnect_after(10, 0, seconds(100), Duration::from_millis(80_100)).await;
    assert!(
        matches!(status, LinkStatus::Reconnecting { .. }),
        "{status:?}"
    );
}

#[test]
fn the_dial_budget_counts_every_phase_of_every_hop_and_is_bounded() {
    let hop = |host: &str| {
        let user = UserName::parse("me").unwrap();
        tauminus_domain::Endpoint::new(user, HostName::parse(host).unwrap(), 22).unwrap()
    };
    let mut target = login("db", ADDRESS).target;
    // (saved timeout, jump hosts, budget in seconds): 8 phases per hop, 30 minutes at most.
    let table = [
        (5_u64, 0_usize, 40_u64),
        (15, 0, 120),
        (15, 1, 240),
        (120, 0, 960),
        (120, 1, 1_800),
        (120, 8, 1_800),
    ];
    for (saved, jumps, budget) in table {
        target.tuning = tuned(saved);
        target.jumps = (0..jumps)
            .map(|n| hop(&format!("hop{n}.example")))
            .collect();
        assert_eq!(
            dial_deadline(&target),
            seconds(budget),
            "{saved} s, {jumps} jumps"
        );
    }
}

/// The Connections default identity, switchable while a login waits.
struct SwitchableDefault(Mutex<Option<IdentityId>>);

impl crate::link_settings::LinkSettingsSource for SwitchableDefault {
    fn link_settings(&self, _host: &HostId) -> tauminus_domain::LinkSettings {
        tauminus_domain::LinkSettings {
            identity: self.0.lock().unwrap().clone(),
            ..tauminus_domain::LinkSettings::default()
        }
    }
}

#[tokio::test]
async fn a_login_reads_the_identity_it_asked_the_gate_about_when_the_default_changes_meanwhile() {
    let (_rig, saved) = saved_rig(true).await;
    let host = HostId::parse("db").unwrap();
    let first = saved.book.identity(&host).await.unwrap().unwrap();
    // The host inherits the default, which is `first` now.
    saved
        .book
        .edit(|inventory| {
            let mut db = inventory.host(&host).unwrap().clone();
            db.settings.identity = None;
            inventory.put_host(db)
        })
        .await
        .unwrap();
    let source = Arc::new(SwitchableDefault(Mutex::new(Some(first.clone()))));
    assert!(saved.book.set_link_settings(Arc::clone(&source) as _));
    // While the gate decides, the default moves to an identity no vault holds.
    let elsewhere = IdentityId::parse("elsewhere").unwrap();
    let mut gate = FixedGate::new(false);
    gate.during = Some(Box::new({
        let source = Arc::clone(&source);
        move || *source.0.lock().unwrap() = Some(elsewhere.clone())
    }));
    let login =
        Login::resolve_transport_gated(&saved.book, &saved.vault, &host, &saved.user, Some(&gate))
            .await
            .unwrap();
    // The gate was asked about the identity the credentials were read for, and no other.
    assert_eq!(*gate.seen.lock().unwrap(), [Some(first.clone())]);
    assert_eq!(login.identity, Some(first));
}

#[test]
fn connect_errors_map_to_the_eight_classes() {
    use std::io::{Error, ErrorKind};
    let cases = [
        (
            ConnectError::Resolve { host: "db".into() },
            ConnectionErrorClass::NetworkOrDns,
        ),
        (
            ConnectError::Refused {
                host: "db".into(),
                port: 22,
            },
            ConnectionErrorClass::NetworkOrDns,
        ),
        (
            ConnectError::Timeout {
                host: "db".into(),
                port: 22,
                seconds: 10,
            },
            ConnectionErrorClass::Timeout,
        ),
        (
            ConnectError::Io(Error::from(ErrorKind::TimedOut)),
            ConnectionErrorClass::Timeout,
        ),
        (
            ConnectError::Proxy("jump closed".into()),
            ConnectionErrorClass::ProxyOrJump,
        ),
        (
            ConnectError::HostKeyRejected {
                host: "db".into(),
                port: 22,
            },
            ConnectionErrorClass::HostKey,
        ),
        (
            ConnectError::AuthFailed {
                endpoint: "db".into(),
                tried: vec![],
            },
            ConnectionErrorClass::Authentication,
        ),
        (
            ConnectError::HostDisabled,
            ConnectionErrorClass::MissingPermission,
        ),
        (
            ConnectError::Io(Error::from(ErrorKind::PermissionDenied)),
            ConnectionErrorClass::MissingPermission,
        ),
    ];
    for (error, class) in cases {
        let failure = LinkFailure::from(error);
        assert_eq!(failure.class, class, "{}", failure.reason);
        // A passing class is retried by itself; every other class waits
        // for the user.
        assert_eq!(
            failure.kind == Failure::Passing,
            class.is_passing(),
            "{}",
            failure.reason
        );
    }
}

/// An agent runtime that makes the sessions `$1`, `$2`, … on the host asked
/// and counts the hosts it was told are removed.
#[derive(Default)]
struct Sessions {
    next: AtomicUsize,
    removed: Mutex<Vec<HostRef>>,
}

impl crate::ports::AgentRuntime for Sessions {
    fn start<'a>(
        &'a self,
        start: &'a crate::ports::AgentStart,
    ) -> BoxFuture<'a, Result<crate::ports::AgentStarted, crate::ports::AgentRuntimeError>> {
        let n = self.next.fetch_add(1, Ordering::Relaxed) + 1;
        Box::pin(async move {
            Ok(crate::ports::AgentStarted {
                key: SessionKey::new(
                    start.host.clone(),
                    tauminus_domain::RuntimeInstance::tmux(4242, 1_700_000_000),
                    tauminus_domain::RuntimeId::parse(&format!("${n}")).unwrap(),
                ),
                agent: tauminus_domain::agent_launch::LaunchToken::from_bytes(
                    [u8::try_from(n).unwrap(); 16],
                ),
                conversation: None,
                pane: None,
            })
        })
    }

    fn cancel<'a>(
        &'a self,
        _key: &'a SessionKey,
        _cli: Option<tauminus_domain::agent_launch::AgentCli>,
        _pane: Option<tauminus_domain::LaunchPane>,
        _launch: Option<&'a tauminus_domain::agent_launch::LaunchToken>,
    ) -> BoxFuture<'a, Result<(), crate::ports::AgentRuntimeError>> {
        Box::pin(async { Ok(()) })
    }

    fn locate_pane<'a>(
        &'a self,
        _key: &'a SessionKey,
        _launch: Option<&'a tauminus_domain::agent_launch::LaunchToken>,
    ) -> BoxFuture<'a, Result<Option<tauminus_domain::LaunchPane>, crate::ports::AgentRuntimeError>>
    {
        Box::pin(async { Ok(None) })
    }

    fn reconcile_one<'a>(
        &'a self,
        _host: &'a HostRef,
    ) -> BoxFuture<'a, Result<Option<crate::ports::Reconciled>, crate::ports::AgentRuntimeError>>
    {
        Box::pin(async { Ok(None) })
    }

    fn host_removed(&self, host: &HostRef) {
        self.removed.lock().unwrap().push(host.clone());
    }
}

/// Starts, over the real link: the agent records of a host whose monitored
/// link drops stay listed and go stale, once per loss, and stay while the link
/// returns; a host that is removed ends the watch and tells the runtime.
#[tokio::test(start_paused = true)]
async fn a_monitored_link_that_drops_keeps_the_agent_rows_and_marks_them_stale() {
    use crate::agents::{AgentSessions, StartRequest};
    use tauminus_domain::agent_launch::AgentCli;
    use tauminus_domain::agent_status::HostTime;

    let mut rig = Rig::new(Snapshot::Fresh);
    let first = rig.online().await;
    let runtime = Arc::new(Sessions::default());
    let sessions = Arc::new(AgentSessions::new(
        Arc::clone(&runtime) as Arc<dyn crate::ports::AgentRuntime>,
        Arc::new(crate::SessionManager::new(crate::SessionConfig::default())),
        || HostTime(1),
    ));
    let host = HostRef::Saved(rig.host.clone());
    let key = sessions
        .start(StartRequest {
            host: host.clone(),
            cli: AgentCli::Codex,
            args: Vec::new(),
            project: None,
            folder: None,
            executable: None,
        })
        .await
        .unwrap();
    let watch = sessions.watch_link(rig.host.clone(), rig.links.status(&rig.host));
    let stale = || {
        let rows = sessions.rows();
        assert_eq!(rows.len(), 1, "the row is never removed");
        assert_eq!(rows[0].key, key);
        rows[0].state.is_stale()
    };
    let wait_for_stale = |expected: bool| async move {
        timeout(STEP_TIMEOUT, async {
            while stale() != expected {
                // A sleep, so the paused clock moves and the timeout can end
                // a wait that never comes.
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the row follows the link");
    };
    assert!(!stale(), "a link that is up reports no staleness");

    // The monitored connection stops answering: the link is retried and the
    // row goes stale, still listed.
    *first.reply.lock().unwrap() = ProbeReply::Failed;
    rig.links.wake();
    rig.wait_for(|status| matches!(status, LinkStatus::Reconnecting { .. }))
        .await;
    wait_for_stale(true).await;

    // The link is back. Staleness ends by evidence, not by a connection.
    rig.wait_for(|status| matches!(status, LinkStatus::Connected(_)))
        .await;
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert!(stale());

    // Removing the host ends the watch and the runtime forgets the host.
    rig.links.remove(&rig.host);
    timeout(STEP_TIMEOUT, watch).await.unwrap().unwrap();
    assert_eq!(*runtime.removed.lock().unwrap(), [host]);
    assert_eq!(sessions.rows().len(), 1);
}

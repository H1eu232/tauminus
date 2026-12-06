// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};

use tauminus_domain::{
    DiscoveredSession, HostId, HostPath, Project, ProjectId, ProjectList, ProjectOrigin, RuntimeId,
    RuntimeInstance, RuntimeKind, Window,
};
use tokio::sync::oneshot;

use super::*;
use crate::ports::{ExecError, ExecOutput, ExecRequest};

fn saved() -> HostRef {
    HostRef::Saved(HostId::parse("web").unwrap())
}

fn record(instance_pid: u32, id: &str, name: &str, dir: &str) -> SessionRecord {
    SessionRecord {
        session: DiscoveredSession {
            key: SessionKey::new(
                saved(),
                RuntimeInstance::tmux(instance_pid, 1_700_000_000),
                RuntimeId::parse(id).unwrap(),
            ),
            name: name.to_owned(),
            os: OsFamily::Posix,
            home: None,
            windows: vec![Window {
                index: 0,
                id: Some(0),
                name: "sh".to_owned(),
                start_dir: Some(dir.to_owned()),
                current_dir: Some(dir.to_owned()),
            }],
        },
        witness: 1_700_000_001,
        attached: 0,
        panes: Vec::new(),
        space: None,
        metadata_unavailable: false,
    }
}

fn facts(sessions: Vec<SessionRecord>) -> ScanFacts {
    ScanFacts {
        runtimes: vec![RuntimeFact {
            kind: RuntimeKind::Tmux,
            state: RuntimeState::Running,
            version: Some("3.4".to_owned()),
            observed_ms: None,
            session_list_complete: None,
        }],
        sessions,
        skipped: 0,
    }
}

async fn sessions_in(rig: &Rig) -> usize {
    rig.inventory
        .get(&saved())
        .await
        .unwrap()
        .sessions
        .sessions
        .len()
}

fn names(inventory: &HostSessions) -> Vec<(&str, &str)> {
    inventory
        .sessions
        .iter()
        .map(|r| (r.session.key.runtime_id.as_str(), r.session.name.as_str()))
        .collect()
}

#[test]
fn a_renamed_session_keeps_its_key_and_place_and_updates_in_place() {
    let mut inventory = HostSessions::default();
    let first = facts(vec![
        record(1, "$0", "build", "/srv/a"),
        record(1, "$1", "logs", "/srv/b"),
    ]);
    assert_eq!(inventory.apply_success(first, 10), 2);
    // `$0` was renamed and moved on; `$2` is new and `$1` is gone.
    let second = facts(vec![
        record(1, "$2", "fresh", "/srv/c"),
        record(1, "$0", "renamed", "/srv/z"),
    ]);
    assert_eq!(inventory.apply_success(second, 20), 1);
    assert_eq!(names(&inventory), [("$0", "renamed"), ("$2", "fresh")]);
    assert_eq!(
        inventory.sessions[0].session.windows[0]
            .current_dir
            .as_deref(),
        Some("/srv/z")
    );
    assert_eq!(inventory.scanned_ms, Some(20));
}

#[test]
fn a_key_listed_twice_keeps_one_record() {
    let mut inventory = HostSessions::default();
    let new = inventory.apply_success(
        facts(vec![
            record(1, "$0", "one", "/a"),
            record(1, "$0", "two", "/a"),
        ]),
        1,
    );
    assert_eq!((new, names(&inventory)), (1, vec![("$0", "two")]));
}

#[test]
fn a_new_server_instance_is_a_new_key_and_the_old_one_is_dropped() {
    let mut inventory = HostSessions::default();
    inventory.apply_success(facts(vec![record(1, "$0", "build", "/a")]), 1);
    let new = inventory.apply_success(facts(vec![record(2, "$0", "build", "/a")]), 2);
    assert_eq!(new, 1);
    assert_eq!(inventory.sessions.len(), 1);
    assert_eq!(
        inventory.sessions[0].session.key.instance,
        RuntimeInstance::tmux(2, 1_700_000_000)
    );
}

#[test]
fn a_runtime_read_replaces_its_own_sessions_and_fact_and_nothing_else() {
    let herdr = |id: &str| {
        let mut one = record(1, id, id, "/srv");
        one.session.key = SessionKey::new(
            saved(),
            RuntimeInstance::herdr("core").unwrap(),
            RuntimeId::parse(id).unwrap(),
        );
        one
    };
    let fact = |state| RuntimeFact {
        kind: RuntimeKind::Herdr,
        state,
        version: None,
        observed_ms: None,
        session_list_complete: None,
    };
    let mut inventory = HostSessions::default();
    inventory.apply_success(facts(vec![record(1, "$0", "a", "/srv")]), 1);
    inventory.apply_failure(Reason::TimedOut, 2);
    let before = inventory.clone();
    assert_eq!(
        inventory.apply_runtime(
            fact(RuntimeState::Running),
            Some(vec![
                herdr("t1"),
                herdr("t2"),
                record(1, "$9", "stray", "/")
            ]),
            5,
        ),
        2
    );
    // A tmux record in a Herdr read is not Herdr's to add.
    assert_eq!(names(&inventory), [("$0", "a"), ("t1", "t1"), ("t2", "t2")]);
    assert_eq!(inventory.scanned_ms, before.scanned_ms);
    assert_eq!(inventory.failure, before.failure);
    assert_eq!(inventory.runtimes.len(), 2);
    // The Herdr fact carries its own read time, newer than the failed exec scan.
    assert_eq!(inventory.runtimes[0].observed_ms, Some(1));
    assert_eq!(inventory.runtimes[1].observed_ms, Some(5));

    assert_eq!(
        inventory.apply_runtime(fact(RuntimeState::NeedsUpdate), None, 6),
        0
    );
    assert_eq!(names(&inventory).len(), 3);
    assert_eq!(inventory.runtimes[1].state, RuntimeState::NeedsUpdate);

    // The exec scan keeps the Herdr part and its fact.
    inventory.apply_success(facts(vec![]), 3);
    assert_eq!(names(&inventory), [("t1", "t1"), ("t2", "t2")]);
    assert_eq!(inventory.runtimes.len(), 2);
    assert!(
        inventory
            .runtimes
            .iter()
            .any(|r| r.state == RuntimeState::NeedsUpdate)
    );

    assert_eq!(
        inventory.apply_runtime(fact(RuntimeState::Running), Some(vec![herdr("t2")]), 7),
        0
    );
    assert_eq!(names(&inventory), [("t2", "t2")]);
}

#[test]
fn a_failed_scan_changes_only_the_failure() {
    let mut inventory = HostSessions::default();
    inventory.apply_success(facts(vec![record(1, "$0", "build", "/a")]), 10);
    let before = inventory.clone();
    for reason in Reason::ALL {
        inventory.apply_failure(reason, 99);
        let mut expected = before.clone();
        expected.failure = Some(Failure { reason, at_ms: 99 });
        assert_eq!(inventory, expected, "{reason:?}");
    }
    // A later success clears the failure.
    inventory.apply_success(facts(vec![record(1, "$0", "build", "/a")]), 100);
    assert_eq!(inventory.failure, None);
}

#[test]
fn reasons_are_a_closed_set_of_fixed_plain_messages() {
    let mut codes = std::collections::BTreeSet::new();
    for reason in Reason::ALL {
        assert!(codes.insert(reason.code()), "{reason:?} repeats a code");
        assert_eq!(Reason::from_code(reason.code()), Some(reason));
        let message = reason.message();
        assert!(!message.is_empty() && message.len() <= 80, "{message}");
        assert!(
            !message.chars().any(char::is_control)
                && !message.contains('\u{2014}')
                && !message.contains(" \u{b7} "),
            "{message}"
        );
        assert_eq!(reason.to_string(), message);
    }
    assert_eq!(
        Reason::from_code("tmux: permission denied for hunter2"),
        None
    );
}

// ---- the use case ----

#[derive(Default)]
struct MemStore {
    rows: Mutex<HashMap<HostRef, HostSessions>>,
    fail_reads: Mutex<Option<StateError>>,
    max_sessions: Mutex<Option<usize>>,
    writes: AtomicUsize,
}

impl SessionStore for MemStore {
    fn get<'a>(&'a self, host: &'a HostRef) -> BoxFuture<'a, Result<HostSessions, StateError>> {
        Box::pin(async move {
            if let Some(error) = self.fail_reads.lock().unwrap().take() {
                return Err(error);
            }
            Ok(self
                .rows
                .lock()
                .unwrap()
                .get(host)
                .cloned()
                .unwrap_or_default())
        })
    }
    fn put<'a>(
        &'a self,
        host: &'a HostRef,
        sessions: &'a HostSessions,
        _: i64,
    ) -> BoxFuture<'a, Result<(), StateError>> {
        Box::pin(async move {
            if let Some(max) = *self.max_sessions.lock().unwrap()
                && sessions.sessions.len() > max
            {
                return Err(StateError::Limit {
                    what: "inventory",
                    max,
                });
            }
            self.writes.fetch_add(1, Ordering::SeqCst);
            self.rows
                .lock()
                .unwrap()
                .insert(host.clone(), sessions.clone());
            Ok(())
        })
    }
}

/// The login the saved host has right now, as a number the test edits.
struct Bindings(Mutex<u8>);
impl HostBindings for Bindings {
    fn current<'a>(&'a self, _: &'a HostRef) -> BoxFuture<'a, Result<Option<String>, String>> {
        Box::pin(async move { Ok(Some(format!("login-{}", self.0.lock().unwrap()))) })
    }
}

/// A host whose every call waits for the test to release its output.
#[derive(Default)]
struct GatedExec {
    answers: Mutex<VecDeque<oneshot::Receiver<Result<ExecOutput, ExecError>>>>,
    calls: AtomicUsize,
    requests: Mutex<Vec<ExecRequest>>,
}

impl GatedExec {
    fn arm(&self) -> oneshot::Sender<Result<ExecOutput, ExecError>> {
        let (tx, rx) = oneshot::channel();
        self.answers.lock().unwrap().push_back(rx);
        tx
    }
}

impl HostExec for GatedExec {
    fn run<'a>(
        &'a self,
        _: &'a HostRef,
        request: ExecRequest,
    ) -> BoxFuture<'a, Result<ExecOutput, ExecError>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.requests.lock().unwrap().push(request);
            let rx = self.answers.lock().unwrap().pop_front().expect("armed");
            rx.await
                .unwrap_or_else(|_| Err(ExecError::Spawn("gate dropped".into())))
        })
    }
}

/// Reads what the test queued for each parse, in order.
#[derive(Default)]
struct QueueScanner {
    parsed: Arc<Mutex<VecDeque<Result<ScanFacts, Reason>>>>,
}

impl SessionScanner for QueueScanner {
    fn argv(&self, family: OsFamily) -> Option<Vec<String>> {
        (family == OsFamily::Posix).then(|| vec!["sh".into(), "-c".into(), "scan".into()])
    }

    fn parse(&self, _: &HostRef, _: OsFamily, _: &ExecOutput) -> Result<ScanFacts, Reason> {
        self.parsed
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Err(Reason::BadOutput))
    }
}

/// The right to answer one scan: what it parses to, then its output.
struct Gate {
    tx: oneshot::Sender<Result<ExecOutput, ExecError>>,
    parsed: Arc<Mutex<VecDeque<Result<ScanFacts, Reason>>>>,
}

impl Gate {
    fn send(self, result: Result<ScanFacts, Reason>) -> Result<(), ()> {
        self.parsed.lock().unwrap().push_back(result);
        self.tx.send(Ok(out("ok"))).map_err(|_| ())
    }
}

fn out(text: &str) -> ExecOutput {
    ExecOutput {
        post_pin_error: None,
        code: Some(0),
        stdout: text.as_bytes().to_vec(),
        stderr: Vec::new(),
        stopped_at_cap: false,
        truncated: false,
    }
}

struct Placements {
    list: ProjectList,
    reads: AtomicUsize,
}
impl PlacementSource for Placements {
    fn load(&self) -> BoxFuture<'_, Result<PlacementInput, String>> {
        Box::pin(async move {
            self.reads.fetch_add(1, Ordering::SeqCst);
            Ok(PlacementInput {
                projects: self.list.clone(),
                confirmed: std::collections::BTreeMap::new(),
            })
        })
    }
}

struct Rig {
    inventory: Arc<Inventory>,
    store: Arc<MemStore>,
    exec: Arc<GatedExec>,
    scanner: Arc<QueueScanner>,
    bindings: Arc<Bindings>,
    placements: Arc<Placements>,
}

fn project(path: &str) -> Project {
    Project {
        id: ProjectId::parse("api").unwrap(),
        name: tauminus_domain::Label::parse("api").unwrap(),
        host: saved(),
        path: HostPath::parse(OsFamily::Posix, path).unwrap(),
        origin: ProjectOrigin::Manual,
        order: 0,
    }
}

fn rig(projects: Vec<Project>) -> Rig {
    let store = Arc::new(MemStore::default());
    let exec = Arc::new(GatedExec::default());
    let scanner = Arc::new(QueueScanner::default());
    let bindings = Arc::new(Bindings(Mutex::new(1)));
    let placements = Arc::new(Placements {
        list: ProjectList::new(projects).unwrap(),
        reads: AtomicUsize::new(0),
    });
    Rig {
        inventory: Arc::new(Inventory::new(
            Arc::clone(&scanner) as Arc<dyn SessionScanner>,
            Arc::clone(&store) as Arc<dyn SessionStore>,
            Arc::clone(&bindings) as Arc<dyn HostBindings>,
            Arc::clone(&placements) as Arc<dyn PlacementSource>,
        )),
        store,
        exec,
        scanner,
        bindings,
        placements,
    }
}

impl Rig {
    /// Starts a scan on the login the host has now and returns its task.
    fn start(&self) -> tokio::task::JoinHandle<Result<ScanOutcome, InventoryError>> {
        self.start_with(None)
    }

    /// Starts a scan whose lease also reads Herdr from `herdr`.
    fn start_with(
        &self,
        herdr: Option<Arc<HerdrReads>>,
    ) -> tokio::task::JoinHandle<Result<ScanOutcome, InventoryError>> {
        let inventory = Arc::clone(&self.inventory);
        let exec = Arc::clone(&self.exec);
        let binding = Some(format!("login-{}", self.bindings.0.lock().unwrap()));
        tokio::spawn(async move {
            let flight = inventory.begin(&saved())?;
            flight
                .scan(
                    ScanLease {
                        exec: &*exec,
                        family: OsFamily::Posix,
                        binding,
                        herdr: herdr.as_deref().map(|h| h as &dyn HerdrSource),
                    },
                    50,
                )
                .await
        })
    }

    /// Arms the host for one scan.
    fn arm(&self) -> Gate {
        Gate {
            tx: self.exec.arm(),
            parsed: Arc::clone(&self.scanner.parsed),
        }
    }

    /// Waits until the running scan reached the host (took its answer).
    async fn running(&self) {
        while !self.exec.answers.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    }

    fn edit_login(&self) {
        let mut login = self.bindings.0.lock().unwrap();
        *login = if *login == 1 { 2 } else { 1 };
    }
}

#[tokio::test]
async fn a_scan_stores_its_sessions_and_reads_back_for_the_same_login() {
    let rig = rig(vec![]);
    let answer = rig.arm();
    let task = rig.start();
    rig.running().await;
    assert!(rig.inventory.get(&saved()).await.unwrap().scanning);
    answer
        .send(Ok(facts(vec![record(1, "$0", "build", "/srv/a")])))
        .unwrap();
    let outcome = task.await.unwrap().unwrap();
    assert_eq!(outcome.new, 1);
    let snapshot = rig.inventory.get(&saved()).await.unwrap();
    assert!(!snapshot.scanning);
    assert_eq!(snapshot.sessions.scanned_ms, Some(50));
    assert_eq!(names(&snapshot.sessions), [("$0", "build")]);
}

#[tokio::test]
async fn a_failed_scan_keeps_the_last_sessions_and_their_time_and_says_why() {
    let rig = rig(vec![]);
    let answer = rig.arm();
    let task = rig.start();
    answer
        .send(Ok(facts(vec![record(1, "$0", "build", "/srv/a")])))
        .unwrap();
    task.await.unwrap().unwrap();

    let answer = rig.arm();
    let task = rig.start();
    answer.send(Err(Reason::Overflow)).unwrap();
    let outcome = task.await.unwrap().unwrap();
    assert_eq!(outcome.new, 0);
    let snapshot = rig.inventory.get(&saved()).await.unwrap();
    assert_eq!(names(&snapshot.sessions), [("$0", "build")]);
    assert_eq!(snapshot.sessions.scanned_ms, Some(50));
    assert_eq!(
        snapshot.sessions.failure,
        Some(Failure {
            reason: Reason::Overflow,
            at_ms: 50
        })
    );
}

#[tokio::test]
async fn a_second_scan_of_a_host_is_refused_while_one_runs_also_after_cancel() {
    let rig = rig(vec![]);
    let _answer = rig.arm();
    let task = rig.start();
    rig.running().await;
    assert!(matches!(
        rig.inventory.begin(&saved()),
        Err(InventoryError::Busy)
    ));
    // Cancelling the task drops the flight, so the claim ends with it.
    task.abort();
    let _ = task.await;
    assert!(!rig.inventory.scanning(&saved()));
    assert!(rig.inventory.begin(&saved()).is_ok());
    // Another host is not blocked by this one.
    let other = HostRef::Saved(HostId::parse("db").unwrap());
    let _first = rig.inventory.begin(&saved()).err();
    assert!(rig.inventory.begin(&other).is_ok());
}

#[tokio::test]
async fn a_result_for_a_login_the_host_no_longer_has_writes_nothing() {
    let rig = rig(vec![]);
    let answer = rig.arm();
    let task = rig.start();
    rig.running().await;
    rig.edit_login();
    answer
        .send(Ok(facts(vec![record(1, "$0", "old-endpoint", "/a")])))
        .unwrap();
    assert!(matches!(
        task.await.unwrap(),
        Err(InventoryError::HostChanged)
    ));
    assert_eq!(rig.store.writes.load(Ordering::SeqCst), 0);
    assert_eq!(sessions_in(&rig).await, 0);
}

#[tokio::test]
async fn a_lease_taken_for_a_login_that_was_edited_never_scans() {
    let rig = rig(vec![]);
    let flight = rig.inventory.begin(&saved()).unwrap();
    let stale = Some("login-9".to_owned());
    let result = flight
        .scan(
            ScanLease {
                exec: &*rig.exec,
                family: OsFamily::Posix,
                binding: stale,
                herdr: None,
            },
            1,
        )
        .await;
    assert!(matches!(result, Err(InventoryError::HostChanged)));
    assert_eq!(rig.exec.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn facts_of_another_login_are_never_returned_and_a_new_scan_replaces_them() {
    let rig = rig(vec![]);
    let answer = rig.arm();
    let task = rig.start();
    answer
        .send(Ok(facts(vec![record(1, "$0", "old", "/a")])))
        .unwrap();
    task.await.unwrap().unwrap();
    rig.edit_login();
    assert_eq!(sessions_in(&rig).await, 0);
    let answer = rig.arm();
    let task = rig.start();
    answer
        .send(Ok(facts(vec![record(7, "$3", "new", "/b")])))
        .unwrap();
    task.await.unwrap().unwrap();
    let snapshot = rig.inventory.get(&saved()).await.unwrap();
    assert_eq!(names(&snapshot.sessions), [("$3", "new")]);
}

#[tokio::test]
async fn a_transient_read_failure_stops_the_scan_and_keeps_the_last_good_row() {
    let rig = rig(vec![]);
    let answer = rig.arm();
    let task = rig.start();
    answer
        .send(Ok(facts(vec![record(1, "$0", "build", "/a")])))
        .unwrap();
    task.await.unwrap().unwrap();
    let writes = rig.store.writes.load(Ordering::SeqCst);

    *rig.store.fail_reads.lock().unwrap() = Some(StateError::Unavailable("busy".into()));
    assert!(matches!(
        rig.inventory.get(&saved()).await,
        Err(InventoryError::Store(_))
    ));

    let answer = rig.arm();
    let task = rig.start();
    rig.running().await;
    *rig.store.fail_reads.lock().unwrap() = Some(StateError::Unavailable("busy".into()));
    answer
        .send(Ok(facts(vec![record(1, "$9", "other", "/z")])))
        .unwrap();
    assert!(matches!(task.await.unwrap(), Err(InventoryError::Store(_))));
    assert_eq!(rig.store.writes.load(Ordering::SeqCst), writes);
    let snapshot = rig.inventory.get(&saved()).await.unwrap();
    assert_eq!(names(&snapshot.sessions), [("$0", "build")]);
}

#[tokio::test]
async fn a_damaged_or_newer_row_counts_as_no_previous_list_and_is_replaced() {
    for error in [
        StateError::Corrupt("x".into()),
        StateError::NewerVersion {
            found: 9,
            supported: 1,
        },
    ] {
        let rig = rig(vec![]);
        *rig.store.fail_reads.lock().unwrap() = Some(error);
        let answer = rig.arm();
        let task = rig.start();
        answer
            .send(Ok(facts(vec![record(1, "$0", "build", "/a")])))
            .unwrap();
        task.await.unwrap().unwrap();
        assert_eq!(
            names(&rig.inventory.get(&saved()).await.unwrap().sessions),
            [("$0", "build")]
        );
    }
}

#[tokio::test]
async fn a_list_too_big_to_keep_leaves_the_old_list_and_says_so() {
    let rig = rig(vec![]);
    let answer = rig.arm();
    let task = rig.start();
    answer
        .send(Ok(facts(vec![record(1, "$0", "build", "/a")])))
        .unwrap();
    task.await.unwrap().unwrap();
    *rig.store.max_sessions.lock().unwrap() = Some(1);
    let answer = rig.arm();
    let task = rig.start();
    answer
        .send(Ok(facts(vec![
            record(1, "$0", "build", "/a"),
            record(1, "$1", "more", "/a"),
        ])))
        .unwrap();
    let outcome = task.await.unwrap().unwrap();
    assert_eq!(outcome.new, 0);
    let snapshot = rig.inventory.get(&saved()).await.unwrap();
    assert_eq!(names(&snapshot.sessions), [("$0", "build")]);
    assert_eq!(
        snapshot.sessions.failure.map(|f| f.reason),
        Some(Reason::TooLarge)
    );
}

#[tokio::test]
async fn a_lease_that_failed_files_its_reason_under_the_login_it_resolved() {
    let rig = rig(vec![]);
    let answer = rig.arm();
    let task = rig.start();
    answer
        .send(Ok(facts(vec![record(1, "$0", "build", "/a")])))
        .unwrap();
    task.await.unwrap().unwrap();

    let flight = rig.inventory.begin(&saved()).unwrap();
    let outcome = flight
        .failed(Reason::ConnectFailed, Ok(Some("login-1".into())), 70)
        .await
        .unwrap();
    assert_eq!(names(&outcome.sessions), [("$0", "build")]);
    assert_eq!(
        outcome.sessions.failure,
        Some(Failure {
            reason: Reason::ConnectFailed,
            at_ms: 70
        })
    );
    // A failure of a login the host no longer has is dropped.
    let flight = rig.inventory.begin(&saved()).unwrap();
    assert!(matches!(
        flight
            .failed(Reason::ConnectFailed, Ok(Some("login-2".into())), 80)
            .await,
        Err(InventoryError::HostChanged)
    ));
    // An unresolved login is reported and never stored.
    let writes = rig.store.writes.load(Ordering::SeqCst);
    let flight = rig.inventory.begin(&saved()).unwrap();
    let outcome = flight
        .failed(Reason::Unreachable, Err("no login".into()), 90)
        .await
        .unwrap();
    assert_eq!(
        outcome.sessions.failure.map(|f| f.reason),
        Some(Reason::Unreachable)
    );
    assert_eq!(rig.store.writes.load(Ordering::SeqCst), writes);
}

#[tokio::test]
async fn finding_a_session_never_creates_a_project() {
    let rig = rig(vec![project("/srv/api")]);
    let answer = rig.arm();
    let task = rig.start();
    answer
        .send(Ok(facts(vec![
            record(1, "$0", "inside", "/srv/api/src"),
            record(1, "$1", "outside", "/home/me"),
        ])))
        .unwrap();
    task.await.unwrap().unwrap();
    let snapshot = rig.inventory.get(&saved()).await.unwrap();
    // One session has a project, one stays Unassigned, and the project list the
    // scan read is the list it started with: the use case holds a reader only.
    assert_eq!(snapshot.unassigned, Some(1));
    assert!(rig.placements.reads.load(Ordering::SeqCst) >= 1);
    let after = rig.placements.load().await.unwrap();
    assert_eq!(after.projects, rig.placements.list);
}

// ---- Herdr ----

/// The Herdr reads of the next scans, in order.
#[derive(Default)]
struct HerdrReads(Mutex<VecDeque<Result<HerdrScan, ExecError>>>);

impl HerdrSource for HerdrReads {
    fn read(&self) -> BoxFuture<'_, Result<HerdrScan, ExecError>> {
        let next = self
            .0
            .lock()
            .unwrap()
            .pop_front()
            .expect("a Herdr read was planned");
        Box::pin(async move { next })
    }
}

fn herdr_terminal(address: &str, cwd: &str, space: &str) -> crate::host_links::HerdrSession {
    crate::host_links::HerdrSession {
        key: SessionKey::new(
            saved(),
            RuntimeInstance::herdr("core").unwrap(),
            RuntimeId::parse(address).unwrap(),
        ),
        created_ms: Some(7),
        name: Some(address.to_owned()),
        cwd: Some(cwd.to_owned()),
        current_dir: None,
        labels: std::collections::BTreeMap::from([(
            crate::host_links::HERDR_SPACE_LABEL.to_owned(),
            space.to_owned(),
        )]),
        metadata_unavailable: false,
    }
}

async fn scan_with_herdr(rig: &Rig, tmux: Vec<SessionRecord>, herdr: Result<HerdrScan, ExecError>) {
    let reads = Arc::new(HerdrReads::default());
    reads.0.lock().unwrap().push_back(herdr);
    let answer = rig.arm();
    let task = rig.start_with(Some(reads));
    answer.send(Ok(facts(tmux))).unwrap();
    task.await.unwrap().unwrap();
}

fn herdr_state(sessions: &HostSessions) -> Option<(RuntimeState, Option<&str>)> {
    sessions
        .runtimes
        .iter()
        .find(|r| r.kind == RuntimeKind::Herdr)
        .map(|r| (r.state, r.version.as_deref()))
}

#[tokio::test]
async fn a_scan_lists_tmux_and_herdr_together_and_each_read_replaces_only_its_own() {
    let rig = rig(vec![project("/srv/api")]);
    let tmux = || vec![record(1, "$0", "build", "/srv/api")];
    scan_with_herdr(
        &rig,
        tmux(),
        Ok(HerdrScan::Running {
            version: "0.1.22".into(),
            sessions: vec![
                herdr_terminal("t1", "/srv/train", "s1"),
                herdr_terminal("t2", "/srv/eval", "s2"),
            ],
        }),
    )
    .await;
    let snapshot = rig.inventory.get(&saved()).await.unwrap();
    assert_eq!(
        names(&snapshot.sessions),
        [("$0", "build"), ("t1", "t1"), ("t2", "t2")]
    );
    assert_eq!(
        herdr_state(&snapshot.sessions),
        Some((RuntimeState::Running, Some("0.1.22")))
    );
    // Two spaces no project holds are shown as two projects; none is stored.
    let placements = snapshot.placements.unwrap();
    assert!(matches!(placements[0], Placement::Project { .. }));
    assert!(matches!(&placements[1], Placement::Space { space, .. } if space == "s1"));
    assert!(matches!(&placements[2], Placement::Space { space, .. } if space == "s2"));
    assert_eq!(snapshot.unassigned, Some(0));
    assert_eq!(
        rig.placements.load().await.unwrap().projects,
        rig.placements.list
    );

    // A Herdr read that fails keeps the Herdr sessions, but no longer says
    // Herdr runs, even though the tmux scan beside it succeeded and the
    // inventory has no failure; tmux is replaced.
    scan_with_herdr(&rig, vec![], Err(ExecError::TimedOut)).await;
    let snapshot = rig.inventory.get(&saved()).await.unwrap();
    assert_eq!(names(&snapshot.sessions), [("t1", "t1"), ("t2", "t2")]);
    assert_eq!(snapshot.sessions.failure, None);
    assert_eq!(
        herdr_state(&snapshot.sessions),
        Some((RuntimeState::Unconfirmed, Some("0.1.22")))
    );
    // A later good read confirms it again.
    scan_with_herdr(
        &rig,
        vec![],
        Ok(HerdrScan::Running {
            version: "0.1.22".into(),
            sessions: vec![
                herdr_terminal("t1", "/srv/train", "s1"),
                herdr_terminal("t2", "/srv/eval", "s2"),
            ],
        }),
    )
    .await;
    let snapshot = rig.inventory.get(&saved()).await.unwrap();
    assert_eq!(
        herdr_state(&snapshot.sessions),
        Some((RuntimeState::Running, Some("0.1.22")))
    );

    // A core that needs an update says so with its version, and keeps them.
    scan_with_herdr(
        &rig,
        tmux(),
        Ok(HerdrScan::NeedsUpdate {
            version: "0.1.20".into(),
        }),
    )
    .await;
    let snapshot = rig.inventory.get(&saved()).await.unwrap();
    assert_eq!(
        herdr_state(&snapshot.sessions),
        Some((RuntimeState::NeedsUpdate, Some("0.1.20")))
    );
    assert_eq!(
        names(&snapshot.sessions),
        [("t1", "t1"), ("t2", "t2"), ("$0", "build")]
    );
    // The stored row reads back as written.
    assert_eq!(
        rig.store.get(&saved()).await.unwrap().runtimes,
        snapshot.sessions.runtimes
    );

    // No core: its sessions are gone, and the tmux ones stay.
    scan_with_herdr(&rig, tmux(), Ok(HerdrScan::Absent)).await;
    let snapshot = rig.inventory.get(&saved()).await.unwrap();
    assert_eq!(names(&snapshot.sessions), [("$0", "build")]);
    assert_eq!(
        herdr_state(&snapshot.sessions),
        Some((RuntimeState::Absent, None))
    );
}

#[tokio::test]
async fn herdr_is_not_read_on_a_windows_login() {
    let rig = rig(vec![]);
    let reads = HerdrReads::default();
    reads.0.lock().unwrap().push_back(Ok(HerdrScan::Absent));
    rig.inventory
        .begin(&saved())
        .unwrap()
        .scan(
            ScanLease {
                exec: &*rig.exec,
                family: OsFamily::Windows,
                binding: Some("login-1".into()),
                herdr: Some(&reads),
            },
            5,
        )
        .await
        .unwrap();
    assert_eq!(reads.0.lock().unwrap().len(), 1);
}

// ---- every order of events ----

/// What the test does next. `Release` answers the running scan.
#[derive(Debug, Clone, Copy)]
enum Event {
    Begin,
    ReleaseOk(u8),
    ReleaseFail,
    EditLogin,
}

const EVENTS: [Event; 5] = [
    Event::Begin,
    Event::ReleaseOk(1),
    Event::ReleaseOk(2),
    Event::ReleaseFail,
    Event::EditLogin,
];

/// The reference: what the stored row and the host's state must be.
#[derive(Default)]
struct Model {
    login: u8,
    /// The login the running scan started under.
    running: Option<u8>,
    stored: Option<Stored>,
}

#[derive(Clone)]
struct Stored {
    login: u8,
    version: Option<u8>,
    failed: bool,
}

impl Model {
    fn visible(&self) -> Option<Stored> {
        self.stored
            .clone()
            .filter(|stored| stored.login == self.login)
    }
}

fn sessions_of(version: u8) -> ScanFacts {
    facts(vec![record(
        u32::from(version),
        "$0",
        &format!("v{version}"),
        "/a",
    )])
}

fn version_of(inventory: &HostSessions) -> Option<u8> {
    inventory
        .sessions
        .first()
        .map(|r| r.session.name.trim_start_matches('v').parse().unwrap())
}

type Handle = tokio::task::JoinHandle<Result<ScanOutcome, InventoryError>>;

/// The real use case, the model and the scan the test holds open.
struct Run {
    rig: Rig,
    model: Model,
    held: Option<(Handle, Gate)>,
    label: String,
}

impl Run {
    async fn begin(&mut self) {
        if self.model.running.is_some() {
            assert!(
                matches!(
                    self.rig.inventory.begin(&saved()),
                    Err(InventoryError::Busy)
                ),
                "{}: a second scan must be refused",
                self.label
            );
            return;
        }
        self.model.running = Some(self.model.login);
        let answer = self.rig.arm();
        let handle = self.rig.start();
        self.rig.running().await;
        self.held = Some((handle, answer));
    }

    async fn release(&mut self, result: Result<ScanFacts, Reason>, version: Option<u8>) {
        let Some((handle, answer)) = self.held.take() else {
            return;
        };
        let started_under = self.model.running.take().expect("the model runs it");
        answer.send(result).unwrap();
        let finished = handle.await.unwrap();
        if started_under == self.model.login {
            finished.unwrap_or_else(|e| panic!("{}: {e}", self.label));
            let previous = self.model.visible().and_then(|p| p.version);
            self.model.stored = Some(Stored {
                login: self.model.login,
                version: version.or(previous),
                failed: version.is_none(),
            });
        } else {
            assert!(
                matches!(finished, Err(InventoryError::HostChanged)),
                "{}: a stale result must be dropped",
                self.label
            );
        }
    }

    /// The reader sees what the model says, and a scan runs when it says so.
    async fn check(&self) {
        let snapshot = self.rig.inventory.get(&saved()).await.unwrap();
        let expect = self.model.visible();
        assert_eq!(
            version_of(&snapshot.sessions),
            expect.as_ref().and_then(|s| s.version),
            "{}: visible sessions",
            self.label
        );
        assert_eq!(
            snapshot.sessions.failure.is_some(),
            expect.as_ref().is_some_and(|s| s.failed),
            "{}: failure flag",
            self.label
        );
        assert_eq!(
            snapshot.scanning,
            self.model.running.is_some(),
            "{}: scanning",
            self.label
        );
    }
}

/// Runs one order of events against the real use case and the model and
/// checks every invariant after each step.
async fn run_order(order: &[Event]) {
    let mut run = Run {
        rig: rig(vec![]),
        model: Model {
            login: 1,
            ..Model::default()
        },
        held: None,
        label: String::new(),
    };
    for (step, event) in order.iter().enumerate() {
        run.label = format!("{order:?} at {step}");
        match *event {
            Event::Begin => run.begin().await,
            Event::ReleaseOk(v) => run.release(Ok(sessions_of(v)), Some(v)).await,
            Event::ReleaseFail => run.release(Err(Reason::TimedOut), None).await,
            Event::EditLogin => {
                run.rig.edit_login();
                run.model.login = if run.model.login == 1 { 2 } else { 1 };
            }
        }
        run.check().await;
    }
    // End every order cleanly so no task is left holding the claim.
    if let Some((handle, answer)) = run.held.take() {
        drop(answer);
        let _ = handle.await;
    }
    assert!(
        !run.rig.inventory.scanning(&saved()),
        "{order:?}: claim released"
    );
}

/// Every sequence of up to six events over five kinds (19 531 orders).
#[tokio::test(flavor = "current_thread")]
async fn every_order_of_scan_finish_failure_and_host_edit_keeps_the_invariants() {
    let mut orders: Vec<Vec<Event>> = vec![Vec::new()];
    let mut frontier: Vec<Vec<Event>> = vec![Vec::new()];
    for _ in 0..6 {
        let mut next = Vec::new();
        for order in &frontier {
            for event in EVENTS {
                let mut longer = order.clone();
                longer.push(event);
                next.push(longer);
            }
        }
        orders.extend(next.iter().cloned());
        frontier = next;
    }
    assert_eq!(orders.len(), 19_531);
    for order in &orders {
        run_order(order).await;
    }
}

// ---- what the use case asks of the host and refuses before parsing ----

/// Runs one scan whose host answers `answer`, and returns the stored failure
/// (if any) and how many times the scanner read the output.
async fn scan_answer(answer: Result<ExecOutput, ExecError>) -> (Option<Reason>, usize) {
    let rig = rig(vec![]);
    let gate = rig.exec.arm();
    rig.scanner
        .parsed
        .lock()
        .unwrap()
        .push_back(Ok(facts(vec![])));
    let task = rig.start();
    gate.send(answer).unwrap();
    task.await.unwrap().unwrap();
    let left = rig.scanner.parsed.lock().unwrap().len();
    let failure = rig.inventory.get(&saved()).await.unwrap().sessions.failure;
    (failure.map(|f| f.reason), 1 - left)
}

#[expect(clippy::unnecessary_wraps, reason = "the host answers with a Result")]
fn bytes(stdout: Vec<u8>, code: Option<i32>, truncated: bool) -> Result<ExecOutput, ExecError> {
    Ok(ExecOutput {
        post_pin_error: None,
        code,
        stdout,
        stderr: Vec::new(),
        stopped_at_cap: false,
        truncated,
    })
}

#[tokio::test]
async fn output_over_the_bounds_fails_the_scan_before_it_is_read_whatever_the_exit() {
    let lines = |n: usize| "x\n".repeat(n).into_bytes();
    let big = vec![b'a'; MAX_OUTPUT + 1];
    for code in [Some(0), Some(1), Some(2), None] {
        for (label, answer) in [
            ("truncated", bytes(b"ok".to_vec(), code, true)),
            ("over 8 MiB", bytes(big.clone(), code, false)),
            (
                "over 20 000 lines",
                bytes(lines(MAX_LINES + 1), code, false),
            ),
            (
                "a last line with no newline",
                bytes([lines(MAX_LINES), b"y".to_vec()].concat(), code, false),
            ),
        ] {
            assert_eq!(
                scan_answer(answer).await,
                (Some(Reason::Overflow), 0),
                "{label}, exit {code:?}: failed and never parsed"
            );
        }
    }
    // Exactly at the bounds is read.
    for answer in [
        bytes(lines(MAX_LINES), Some(0), false),
        bytes(vec![b'a'; MAX_OUTPUT], Some(0), false),
        bytes(Vec::new(), Some(0), false),
    ] {
        assert_eq!(scan_answer(answer).await, (None, 1));
    }
}

#[tokio::test]
async fn a_host_that_fails_is_a_reason_from_the_closed_set() {
    for (error, reason) in [
        (ExecError::TimedOut, Reason::TimedOut),
        (
            ExecError::Unreachable("password hunter2".into()),
            Reason::Unreachable,
        ),
        (
            ExecError::Spawn("/bin/secret: not found".into()),
            Reason::NotStarted,
        ),
    ] {
        assert_eq!(scan_answer(Err(error)).await, (Some(reason), 0));
    }
}

#[tokio::test]
async fn the_scan_asks_for_one_bounded_call_on_the_open_connection_only() {
    let rig = rig(vec![]);
    let gate = rig.arm();
    let task = rig.start();
    rig.running().await;
    gate.send(Ok(facts(vec![]))).unwrap();
    task.await.unwrap().unwrap();
    let requests = rig.exec.requests.lock().unwrap();
    assert_eq!(requests.len(), 1, "one exec call per scan");
    let request = &requests[0];
    assert_eq!(request.argv, ["sh", "-c", "scan"]);
    assert_eq!(request.max_output, MAX_OUTPUT);
    assert_eq!(request.timeout, SCAN_TIMEOUT);
    assert!(request.live_only, "a scan never logs in");
}

#[tokio::test]
async fn a_family_the_scanner_cannot_scan_is_unsupported_and_runs_nothing() {
    let rig = rig(vec![]);
    let flight = rig.inventory.begin(&saved()).unwrap();
    let outcome = flight
        .scan(
            ScanLease {
                exec: &*rig.exec,
                family: OsFamily::Windows,
                binding: Some("login-1".into()),
                herdr: None,
            },
            5,
        )
        .await
        .unwrap();
    assert_eq!(
        outcome.sessions.failure.map(|f| f.reason),
        Some(Reason::Unsupported)
    );
    assert_eq!(rig.exec.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn a_host_that_never_answers_ends_as_timed_out_and_frees_the_host() {
    let rig = rig(vec![]);
    let _gate = rig.arm();
    let task = rig.start();
    rig.running().await;
    tokio::time::advance(SCAN_TIMEOUT + Duration::from_secs(3)).await;
    task.await.unwrap().unwrap();
    let snapshot = rig.inventory.get(&saved()).await.unwrap();
    assert_eq!(
        snapshot.sessions.failure.map(|f| f.reason),
        Some(Reason::TimedOut)
    );
    assert!(!snapshot.scanning);
}

// ---- placement of each session ----

fn project_named(id: &str, path: &str) -> Project {
    Project {
        id: ProjectId::parse(id).unwrap(),
        name: tauminus_domain::Label::parse(id).unwrap(),
        host: saved(),
        path: HostPath::parse(OsFamily::Posix, path).unwrap(),
        origin: ProjectOrigin::Manual,
        order: 0,
    }
}

fn two_windows(id: &str, first: Option<&str>, second: Option<&str>) -> SessionRecord {
    let mut one = record(1, id, id, "/unused");
    let window = |index: u32, dir: Option<&str>| Window {
        index,
        id: Some(index),
        name: "sh".to_owned(),
        start_dir: dir.map(str::to_owned),
        current_dir: None,
    };
    one.session.windows = vec![window(0, first), window(1, second)];
    one
}

fn input(projects: Vec<Project>) -> PlacementInput {
    PlacementInput {
        projects: ProjectList::new(projects).unwrap(),
        confirmed: std::collections::BTreeMap::new(),
    }
}

fn held(records: Vec<SessionRecord>) -> HostSessions {
    let mut sessions = HostSessions::default();
    sessions.apply_success(facts(records), 1);
    sessions
}

#[test]
fn every_session_is_placed_in_a_project_or_left_unassigned_with_its_reason() {
    let sessions = held(vec![
        record(1, "$0", "inside", "/srv/api/src"),
        record(1, "$1", "outside", "/home/me"),
        two_windows("$2", Some("/srv/api"), Some("/srv/web")),
        two_windows("$3", Some("/srv/api"), None),
        two_windows("$4", Some("/srv/api"), Some("/srv/api/docs")),
    ]);
    let input = input(vec![
        project_named("api", "/srv/api"),
        project_named("web", "/srv/web"),
    ]);
    let placed = place_all(&sessions, &input);
    let api = ProjectId::parse("api").unwrap();
    assert_eq!(
        placed,
        vec![
            Placement::Project {
                id: api.clone(),
                confirmed: false
            },
            Placement::Unassigned {
                reason: tauminus_domain::UnassignedReason::Outside { window: 0 }
            },
            Placement::Unassigned {
                reason: tauminus_domain::UnassignedReason::Span { projects: 2 }
            },
            Placement::Unassigned {
                reason: tauminus_domain::UnassignedReason::NoDirectory { window: 1 }
            },
            Placement::Project {
                id: api,
                confirmed: false
            },
        ]
    );
    assert_eq!(unassigned_in(&placed), 3);
}

#[test]
fn a_mapping_the_user_confirmed_wins_and_a_scan_never_adds_one() {
    let sessions = held(vec![record(1, "$0", "build", "/home/me")]);
    let mut mapped = input(vec![project_named("api", "/srv/api")]);
    let key = sessions.sessions[0].session.key.clone();
    mapped
        .confirmed
        .insert(key, ProjectId::parse("api").unwrap());
    assert_eq!(
        place_all(&sessions, &mapped),
        vec![Placement::Project {
            id: ProjectId::parse("api").unwrap(),
            confirmed: true
        }]
    );
    // Without the mapping the same session is outside every project.
    let none = place_all(&sessions, &input(vec![project_named("api", "/srv/api")]));
    assert!(matches!(none[0], Placement::Unassigned { .. }));
}

/// Projects that cannot be read.
struct Unreadable;
impl PlacementSource for Unreadable {
    fn load(&self) -> BoxFuture<'_, Result<PlacementInput, String>> {
        Box::pin(async { Err("the project list is unavailable".to_owned()) })
    }
}

#[tokio::test]
async fn a_snapshot_places_each_session_in_scan_order_and_places_none_when_projects_are_unreadable()
{
    let rig = rig(vec![project("/srv/api")]);
    let answer = rig.arm();
    let task = rig.start();
    answer
        .send(Ok(facts(vec![
            record(1, "$0", "inside", "/srv/api/src"),
            record(1, "$1", "outside", "/home/me"),
        ])))
        .unwrap();
    task.await.unwrap().unwrap();
    let snapshot = rig.inventory.get(&saved()).await.unwrap();
    let placements = snapshot.placements.expect("placed");
    assert_eq!(placements.len(), snapshot.sessions.sessions.len());
    assert!(matches!(placements[0], Placement::Project { .. }));
    assert!(matches!(placements[1], Placement::Unassigned { .. }));
    assert_eq!(snapshot.unassigned, Some(1));

    // The same inventory over projects that cannot be read: nothing is placed,
    // and nothing is guessed.
    let blind = Inventory::new(
        Arc::clone(&rig.scanner) as Arc<dyn SessionScanner>,
        Arc::clone(&rig.store) as Arc<dyn SessionStore>,
        Arc::clone(&rig.bindings) as Arc<dyn HostBindings>,
        Arc::new(Unreadable),
    );
    let snapshot = blind.get(&saved()).await.unwrap();
    assert_eq!(snapshot.placements, None);
    assert_eq!(snapshot.unassigned, None);
    assert_eq!(snapshot.sessions.sessions.len(), 2);
}

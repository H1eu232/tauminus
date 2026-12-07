// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::sync::atomic::{AtomicU8, Ordering};

use tauminus_domain::agent_journal::Position;
use tauminus_domain::agent_status::{Activity, HookReport, InputKind, Stamp};
use tauminus_domain::{
    HostId, LaunchPane, PaneId, RuntimeId, RuntimeInstance, SessionKind, SessionMeta,
};
use tokio::sync::mpsc;

use super::*;
use crate::SessionConfig;
use crate::ports::{BoxFuture, OutputSink, SinkClosed, TerminalEvent, TerminalStream, Terminator};

/// The pane an agent was launched in, with a pid that follows its id.
fn launch_pane(id: u32) -> LaunchPane {
    LaunchPane {
        id: PaneId(id),
        pid: 5000 + id,
    }
}

/// A cancel as the runtime got it: the key, the agent and the pane.
type Cancel = (SessionKey, Option<AgentCli>, Option<LaunchPane>);

/// Starts sessions `$1`, `$2`, â€¦ on the host asked, with launch keys that
/// count up too, and records every start and cancel.

#[derive(Default)]
struct FakeRuntime {
    next: AtomicU8,
    starts: Mutex<Vec<AgentStart>>,
    cancels: Mutex<Vec<Cancel>>,
    /// Every start answers with this launch key, whatever the count.
    same_agent: Mutex<Option<LaunchToken>>,
    /// The starts could not say which pane the agent runs in.
    no_pane: std::sync::atomic::AtomicBool,
    /// Every time the runtime was asked for a pane.
    located: Mutex<Vec<SessionKey>>,
    /// The launch key each of those asks, and each cancel carried.
    located_for: Mutex<Vec<Option<LaunchToken>>>,
    launches: Mutex<Vec<Option<LaunchToken>>>,
    /// The next starts answer that the host is full, until reconciled.
    full: std::sync::atomic::AtomicBool,
    /// What reconciling finds, one session at a time.
    reconciled: Mutex<Vec<crate::ports::Reconciled>>,
    /// Every time a reconcile was asked, and the hosts removed.
    reconciles: Mutex<usize>,
    removed: Mutex<Vec<HostRef>>,
}

impl AgentRuntime for FakeRuntime {
    fn start<'a>(
        &'a self,
        start: &'a AgentStart,
    ) -> BoxFuture<'a, Result<crate::ports::AgentStarted, AgentRuntimeError>> {
        Box::pin(async move {
            if self.full.load(Ordering::Relaxed) {
                self.starts.lock().unwrap().push(start.clone());
                return Err(AgentRuntimeError::Full(
                    "web has 16 unconfirmed starts".into(),
                ));
            }
            let n = self.next.fetch_add(1, Ordering::Relaxed) + 1;
            self.starts.lock().unwrap().push(start.clone());
            let agent = self.same_agent.lock().unwrap().clone();
            Ok(crate::ports::AgentStarted {
                key: key_on(&start.host, n),
                agent: agent.unwrap_or_else(|| token(n)),
                // As the real runtime: Claude Code's new conversation gets an id.
                conversation: (start.cli == AgentCli::ClaudeCode && start.resume.is_none()).then(
                    || AgentRef::parse(&format!("00000000-0000-4000-8000-{n:012x}")).unwrap(),
                ),
                pane: (!self.no_pane.load(Ordering::Relaxed))
                    .then_some(launch_pane(u32::from(n) * 10)),
            })
        })
    }

    fn cancel<'a>(
        &'a self,
        key: &'a SessionKey,
        cli: Option<AgentCli>,
        pane: Option<LaunchPane>,
        launch: Option<&'a LaunchToken>,
    ) -> BoxFuture<'a, Result<(), AgentRuntimeError>> {
        self.launches.lock().unwrap().push(launch.cloned());
        self.cancels.lock().unwrap().push((key.clone(), cli, pane));
        Box::pin(async { Ok(()) })
    }

    fn locate_pane<'a>(
        &'a self,
        key: &'a SessionKey,
        launch: Option<&'a LaunchToken>,
    ) -> BoxFuture<'a, Result<Option<LaunchPane>, AgentRuntimeError>> {
        self.located.lock().unwrap().push(key.clone());
        self.located_for.lock().unwrap().push(launch.cloned());
        Box::pin(async { Ok(Some(launch_pane(77))) })
    }

    fn reconcile_one<'a>(
        &'a self,
        _host: &'a HostRef,
    ) -> BoxFuture<'a, Result<Option<crate::ports::Reconciled>, AgentRuntimeError>> {
        *self.reconciles.lock().unwrap() += 1;
        let found = {
            let mut found = self.reconciled.lock().unwrap();
            (!found.is_empty()).then(|| found.remove(0))
        };
        if found.is_some() {
            // What was found frees a place: the host is no longer full.
            self.full.store(false, Ordering::Relaxed);
        }
        Box::pin(async move { Ok(found) })
    }

    fn host_removed(&self, host: &HostRef) {
        self.removed.lock().unwrap().push(host.clone());
    }
}

fn host(name: &str) -> HostRef {
    HostRef::Saved(HostId::parse(name).unwrap())
}

fn key_on(host: &HostRef, n: u8) -> SessionKey {
    SessionKey::new(
        host.clone(),
        RuntimeInstance::tmux(4242, 1_700_000_000),
        RuntimeId::parse(&format!("${n}")).unwrap(),
    )
}

fn token(n: u8) -> LaunchToken {
    LaunchToken::from_bytes([n; 16])
}

fn project() -> ProjectId {
    ProjectId::parse("web").unwrap()
}

fn request(on: &HostRef) -> StartRequest {
    StartRequest {
        host: on.clone(),
        cli: AgentCli::ClaudeCode,
        args: Vec::new(),
        project: Some(project()),
        folder: Some("/srv/web".into()),
        executable: None,
    }
}

const HOOKS: Tracking = Tracking {
    hooks: true,
    screens: false,
    process: false,
    no_helper: false,
    cli_unknown: false,
};

struct World {
    agents: Arc<AgentSessions>,
    runtime: Arc<FakeRuntime>,
    sessions: Arc<SessionManager>,
}

fn world() -> World {
    let runtime = Arc::new(FakeRuntime::default());
    let sessions = Arc::new(SessionManager::new(SessionConfig::default()));
    let agents = Arc::new(AgentSessions::new(
        Arc::clone(&runtime) as Arc<dyn AgentRuntime>,
        Arc::clone(&sessions),
        || HostTime(7),
    ));
    World {
        agents,
        runtime,
        sessions,
    }
}

/// A hook line of launch `n` with sequence number `seq`.
fn hook(n: u8, seq: u64, report: HookReport) -> JournalItem {
    hook_after(n, seq, report, 0)
}

/// A line decoded after `restart` restarts of the journal.
fn hook_after(n: u8, seq: u64, report: HookReport, restart: u64) -> JournalItem {
    JournalItem::Evidence {
        agent: token(n),
        evidence: Evidence::Hook(
            Stamp {
                seq,
                at: HostTime(seq),
            },
            report,
        ),
        position: Position {
            generation: 1,
            offset: seq.saturating_mul(100),
        },
        restart,
    }
}

fn row(agents: &AgentSessions, key: &SessionKey) -> AgentRow {
    agents
        .rows()
        .into_iter()
        .find(|row| &row.key == key)
        .unwrap()
}

/// Attaches `key` to the made-up stream `id`.
fn attach(agents: &AgentSessions, key: &SessionKey, id: u64) {
    let slot = agents.reserve(key).unwrap();
    agents.attach(slot, SessionId::new(id)).unwrap();
}

/// A started agent on a host whose hooks report, attached to stream `id`
/// and idle by its hook.
async fn idle_agent(world: &World, on: &HostRef, id: u64) -> SessionKey {
    world.agents.set_tracking(on, HOOKS);
    let key = world.agents.start(request(on)).await.unwrap();
    let n = world.runtime.next.load(Ordering::Relaxed);
    world.agents.journal(on, hook(n, 1, HookReport::Idle));
    attach(&world.agents, &key, id);
    key
}

#[tokio::test]
async fn two_sessions_of_one_agent_in_one_project_are_two_records_and_never_merge() {
    let world = world();
    let web = host("web");
    world.agents.set_tracking(&web, HOOKS);
    let first = world.agents.start(request(&web)).await.unwrap();
    let second = world.agents.start(request(&web)).await.unwrap();
    assert_ne!(first, second);
    assert_eq!(world.agents.rows().len(), 2);

    // Evidence of one launch changes its own record only.
    world.agents.journal(&web, hook(1, 1, HookReport::Working));
    assert_eq!(
        row(&world.agents, &first).state.activity(),
        Activity::Working
    );
    assert_eq!(
        row(&world.agents, &second).state.activity(),
        Activity::Starting
    );

    // One conversation reference on both is no reason to merge them.
    let conversation = AgentRef::parse("c0ffee").unwrap();
    world
        .agents
        .set_conversation(&first, conversation.clone())
        .unwrap();
    world
        .agents
        .set_conversation(&second, conversation)
        .unwrap();
    assert_eq!(world.agents.rows().len(), 2);

    // A key the runtime gives twice does not replace the record.
    assert!(matches!(
        world.agents.discovered(first.clone(), None, None, None),
        Err(AgentError::Duplicate)
    ));
    assert_eq!(
        row(&world.agents, &first).state.activity(),
        Activity::Working
    );
}

/// A host the runtime says is full is reconciled before the start is tried
/// once more: a session found is a row, none is ended, and a host that is
/// still full refuses with the runtime's words.
#[tokio::test]
async fn a_full_host_is_reconciled_then_the_start_goes_on_or_is_refused() {
    let world = world();
    let web = host("web");
    world.runtime.full.store(true, Ordering::Relaxed);
    let found = key_on(&web, 50);
    world
        .runtime
        .reconciled
        .lock()
        .unwrap()
        .push(crate::ports::Reconciled {
            cli: AgentCli::Codex,
            folder: Some("/srv/db".into()),
            project: Some(project()),
            started: crate::ports::AgentStarted {
                key: found.clone(),
                agent: token(50),
                conversation: None,
                pane: Some(launch_pane(5)),
            },
        });
    let started = world.agents.start(request(&web)).await.unwrap();
    assert_eq!(world.agents.rows().len(), 2);
    assert_eq!(row(&world.agents, &found).cli, Some(AgentCli::Codex));
    assert_eq!(row(&world.agents, &found).project, Some(project()));
    assert!(world.agents.rows().iter().any(|r| r.key == started));
    // The found session's hook line reaches it: its launch key is recorded.
    world.agents.journal(&web, hook(50, 1, HookReport::Working));
    assert_eq!(
        row(&world.agents, &found).state.activity(),
        Activity::Working
    );

    // Still full, nothing to reconcile: refused with the runtime's words.
    world.runtime.full.store(true, Ordering::Relaxed);
    let refused = world.agents.start(request(&web)).await;
    assert!(
        matches!(
            &refused,
            Err(AgentError::Runtime(AgentRuntimeError::Full(_)))
        ),
        "{refused:?}"
    );
    assert_eq!(world.agents.rows().len(), 2);
}

/// A session whose stream was attached before the start's answer came has a
/// bare row. The retry that adopts the session fills it instead of failing
/// for good with a duplicate.
#[tokio::test]
async fn adopting_a_session_that_has_a_bare_row_fills_it_and_keeps_one_row() {
    let world = world();
    let web = host("web");
    let key = key_on(&web, 1);
    world
        .agents
        .discovered(key.clone(), None, None, None)
        .unwrap();
    assert_eq!(row(&world.agents, &key).cli, None);

    let adopted = world.agents.start(request(&web)).await.unwrap();
    assert_eq!(adopted, key);
    assert_eq!(world.agents.rows().len(), 1);
    let shown = row(&world.agents, &key);
    assert_eq!(shown.cli, Some(AgentCli::ClaudeCode));
    assert_eq!(shown.project, Some(project()));
    assert!(shown.conversation.is_some());
    // The launch key is the row's: the agent's hook reaches it.
    world.agents.journal(&web, hook(1, 1, HookReport::Working));
    assert_eq!(row(&world.agents, &key).state.activity(), Activity::Working);
    // The pane is known, so a cancel goes to it and asks nobody.
    world.agents.cancel(&key).await.unwrap();
    assert_eq!(
        world.runtime.cancels.lock().unwrap()[0],
        (
            key.clone(),
            Some(AgentCli::ClaudeCode),
            Some(launch_pane(10))
        )
    );
    assert!(world.runtime.located.lock().unwrap().is_empty());
    // And the conversation can be resumed.
    world.agents.resume(&key).await.unwrap();
}

/// A row that has a launch key of its own is another launch's: the start
/// that meets it is a duplicate and the row is left as it was.
#[tokio::test]
async fn a_row_with_another_launch_key_is_not_filled_by_a_start() {
    let world = world();
    let web = host("web");
    let key = key_on(&web, 1);
    world
        .agents
        .discovered(key.clone(), Some(token(99)), None, None)
        .unwrap();
    let refused = world.agents.start(request(&web)).await;
    assert!(matches!(refused, Err(AgentError::Duplicate)), "{refused:?}");
    assert_eq!(world.agents.rows().len(), 1);
    assert_eq!(row(&world.agents, &key).cli, None);
    // The session the row names is not the runtime's to end.
}

#[tokio::test]
async fn a_lost_link_marks_the_host_s_records_stale_and_removes_none() {
    let world = world();
    let (web, db) = (host("web"), host("db"));
    let on_web = idle_agent(&world, &web, 1).await;
    let other_on_web = world.agents.start(request(&web)).await.unwrap();
    let on_db = idle_agent(&world, &db, 2).await;

    world.agents.link_lost(&web);

    assert_eq!(world.agents.rows().len(), 3);
    for key in [&on_web, &other_on_web] {
        let row = row(&world.agents, key);
        assert!(row.state.is_stale(), "{key:?}");
        // Neither finished nor cancelled: only marked.
        assert_eq!(row.state.result(), None);
    }
    assert!(!row(&world.agents, &on_db).state.is_stale());
    assert_eq!(row(&world.agents, &on_web).state.activity(), Activity::Idle);

    // A detached session stays as well, stale.
    world.agents.detach(&on_db).unwrap();
    let detached = row(&world.agents, &on_db);
    assert!(detached.state.is_stale());
    assert_eq!(detached.attached, None);
    assert_eq!(world.agents.rows().len(), 3);

    // A hook line that comes while the link is down is applied, not dropped
    // (the reader's position has moved past it), and it cannot clear the
    // staleness the loss set.
    world.agents.journal(&web, hook(1, 2, HookReport::Working));
    assert!(row(&world.agents, &on_web).state.is_stale());
    assert_eq!(
        row(&world.agents, &on_web).state.activity(),
        Activity::Working
    );
    // The link is back: the next hook line of the session makes it fresh.
    world.agents.link_regained(&web);
    world.agents.journal(&web, hook(1, 3, HookReport::Working));
    assert!(!row(&world.agents, &on_web).state.is_stale());
    assert_eq!(
        row(&world.agents, &on_web).state.activity(),
        Activity::Working
    );
}

/// What is tracked is what reads now. The screen is tracked while the pane is
/// attached and only then; hooks and the process check are not read in this
/// build, and the row says so rather than "nothing reports" once the screen
/// has.
#[tokio::test]
async fn a_row_tracks_the_screen_while_its_pane_is_attached_and_names_what_is_not_read() {
    let world = world();
    let web = host("web");
    let key = world.agents.start(request(&web)).await.unwrap();
    let detached = row(&world.agents, &key).tracking;
    assert!(!detached.reports_status());
    assert_eq!(
        detached.describe(),
        "Hook events are not read on this host; its screen is read only through a pane stream (a full tmux view shows whichever window is selected); process exits are not checked now"
    );

    attach(&world.agents, &key, 7);
    let attached = row(&world.agents, &key).tracking;
    assert!(attached.reports_status());
    assert_eq!(
        attached.describe(),
        "Hook events are not read on this host; the screen of the pane stream is read; process exits are not checked now"
    );
    assert!(!attached.hooks);

    // Detached again: nothing reads it, whatever it showed before.
    world.agents.detach(&key).unwrap();
    assert!(!row(&world.agents, &key).tracking.reports_status());
}

/// A detached agent's own sources still reach its row: its hook line by its
/// launch key and its process exit by its session key, by the same single-step
/// rules as a stream's report, and neither while the link is down.
#[tokio::test]
async fn a_detached_agent_s_hook_report_and_process_exit_update_its_row() {
    use tauminus_domain::agent_status::{ExitCause, ProcessReport};
    let world = world();
    let web = host("web");
    world.agents.set_tracking(&web, HOOKS);
    let key = world.agents.start(request(&web)).await.unwrap();
    assert_eq!(row(&world.agents, &key).attached, None);

    world.agents.journal(&web, hook(1, 1, HookReport::Working));
    assert_eq!(row(&world.agents, &key).state.activity(), Activity::Working);

    // The link goes: a hook line that comes is applied and the row stays
    // stale, and an exit is dropped.
    world.agents.link_lost(&web);
    world.agents.journal(&web, hook(1, 2, HookReport::Idle));
    assert_eq!(row(&world.agents, &key).state.activity(), Activity::Idle);
    assert!(row(&world.agents, &key).state.is_stale());
    world
        .agents
        .process(
            &key,
            Stamp {
                seq: 1,
                at: HostTime(50),
            },
            ProcessReport::Exited(ExitCause::Exited { code: 1 }),
        )
        .unwrap();
    assert_eq!(row(&world.agents, &key).state.activity(), Activity::Idle);
    assert!(!row(&world.agents, &key).state.has_exited());
    assert!(row(&world.agents, &key).state.is_stale());

    // The link is back: the exit ends the run, and its turn is Interrupted.
    world.agents.link_regained(&web);
    world
        .agents
        .process(
            &key,
            Stamp {
                seq: 2,
                at: HostTime(60),
            },
            ProcessReport::Exited(ExitCause::Exited { code: 1 }),
        )
        .unwrap();
    let ended = row(&world.agents, &key).state;
    assert!(ended.has_exited());
    assert_eq!(ended.activity(), Activity::Unknown);
    assert!(matches!(
        world.agents.process(
            &key_on(&web, 77),
            Stamp {
                seq: 1,
                at: HostTime(1)
            },
            ProcessReport::Running
        ),
        Err(AgentError::NotFound)
    ));
}

/// A process check that answers from a table and counts its asks.
#[derive(Default)]
struct FakeCheck {
    answers: Mutex<HashMap<SessionKey, ProcessVerdict>>,
    asks: Mutex<Vec<Vec<ProcessTarget>>>,
    /// The host cannot be asked.
    fails: std::sync::atomic::AtomicBool,
    /// Runs once while the host is being asked: what happens on the link
    /// between the question and the answer.
    during: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl ProcessCheck for FakeCheck {
    fn check<'a>(
        &'a self,
        _host: &'a HostRef,
        targets: &'a [ProcessTarget],
    ) -> BoxFuture<'a, Result<Vec<(SessionKey, ProcessVerdict)>, AgentRuntimeError>> {
        self.asks.lock().unwrap().push(targets.to_vec());
        if let Some(during) = self.during.lock().unwrap().take() {
            during();
        }
        let failed = self.fails.load(Ordering::Relaxed);
        let answers = self.answers.lock().unwrap().clone();
        let found: Vec<_> = targets
            .iter()
            .map(|target| {
                let verdict = answers
                    .get(&target.key)
                    .copied()
                    .unwrap_or(ProcessVerdict::Running);
                (target.key.clone(), verdict)
            })
            .collect();
        Box::pin(async move {
            if failed {
                Err(AgentRuntimeError::Unavailable("not connected".into()))
            } else {
                Ok(found)
            }
        })
    }
}

/// Waits until `until` holds, up to two seconds.
async fn eventually(until: impl Fn() -> bool) {
    for _ in 0..400 {
        if until() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("it did not come");
}

const EVERY: Duration = Duration::from_millis(5);

/// A detached agent's process that ends reaches its row from the check itself:
/// the poller asks the host for the pane the record holds, with its pid, and a
/// found end is evidence. The host kept no status, so none is made up, and a
/// turn in progress ends with no evidence of its result.
#[tokio::test]
async fn the_process_check_ends_a_detached_row_whose_pane_is_gone() {
    let world = world();
    let web = host("web");
    world.agents.set_tracking(&web, HOOKS);
    let key = world.agents.start(request(&web)).await.unwrap();
    world.agents.journal(&web, hook(1, 1, HookReport::Working));
    assert_eq!(row(&world.agents, &key).state.activity(), Activity::Working);
    assert!(!row(&world.agents, &key).tracking.process);

    let check = Arc::new(FakeCheck::default());
    let follower = world
        .agents
        .follow_processes(web.clone(), Arc::clone(&check) as _, EVERY);
    // It runs: the row says the process is checked, and what it asks about is
    // the pane the start gave, with its pid.
    eventually(|| row(&world.agents, &key).tracking.process).await;
    let asked = check.asks.lock().unwrap()[0].clone();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].key, key);
    assert_eq!(asked[0].pane, launch_pane(10));
    assert_eq!(row(&world.agents, &key).state.activity(), Activity::Working);

    // The pane is gone and the host kept no status.
    check.answers.lock().unwrap().insert(
        key.clone(),
        ProcessVerdict::Ended {
            code: None,
            signal: None,
        },
    );
    eventually(|| row(&world.agents, &key).state.has_exited()).await;
    let ended = row(&world.agents, &key).state;
    assert_eq!(ended.activity(), Activity::Unknown);
    assert_eq!(
        ended.result(),
        Some(tauminus_domain::agent_status::TurnResult::Unconfirmed)
    );
    // An end is asked about no more.
    let asks = check.asks.lock().unwrap().len();
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(check.asks.lock().unwrap().len(), asks, "{asks}");
    follower.abort();
}

/// The link drops between the host's answer and its being applied: the report
/// is dropped, and the row is not told it was taken. After the link is back the
/// next check asks again, and the end reaches the row.
#[tokio::test]
async fn an_end_dropped_for_a_link_loss_is_not_latched_and_is_found_after_the_link_is_back() {
    let world = world();
    let web = host("web");
    let key = world.agents.start(request(&web)).await.unwrap();
    let check = Arc::new(FakeCheck::default());
    check.answers.lock().unwrap().insert(
        key.clone(),
        ProcessVerdict::Ended {
            code: Some(2),
            signal: None,
        },
    );
    {
        let agents = Arc::clone(&world.agents);
        let web = web.clone();
        *check.during.lock().unwrap() = Some(Box::new(move || agents.link_lost(&web)));
    }
    let follower = world
        .agents
        .follow_processes(web.clone(), Arc::clone(&check) as _, EVERY);
    eventually(|| !check.asks.lock().unwrap().is_empty()).await;
    // The end was answered and dropped: the row is not ended, and nothing is
    // asked while the link is down.
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(!row(&world.agents, &key).state.has_exited());
    assert_eq!(check.asks.lock().unwrap().len(), 1);

    world.agents.link_regained(&web);
    eventually(|| row(&world.agents, &key).state.has_exited()).await;
    assert_eq!(
        check.asks.lock().unwrap().len(),
        2,
        "asked again, not latched"
    );
    follower.abort();
}

/// What `process` says of a report it dropped for the link, and one it took.
#[tokio::test]
async fn process_says_whether_it_took_the_report_or_dropped_it() {
    let world = world();
    let web = host("web");
    let key = world.agents.start(request(&web)).await.unwrap();
    let stamp = |seq| Stamp {
        seq,
        at: HostTime(seq),
    };
    world.agents.link_lost(&web);
    assert_eq!(
        world
            .agents
            .process(&key, stamp(1), ProcessReport::Running)
            .unwrap(),
        Applied::Dropped
    );
    world.agents.link_regained(&web);
    assert_eq!(
        world
            .agents
            .process(&key, stamp(2), ProcessReport::Running)
            .unwrap(),
        Applied::Taken
    );
}

/// A status the host kept (a dead pane the user keeps) is the cause: a status
/// is an exit by itself, a signal is a kill.
#[tokio::test]
async fn the_process_check_reports_the_status_or_signal_the_host_kept() {
    use tauminus_domain::agent_status::TurnResult;
    for (verdict, result) in [
        (
            ProcessVerdict::Ended {
                code: Some(0),
                signal: None,
            },
            TurnResult::Unconfirmed,
        ),
        (
            ProcessVerdict::Ended {
                code: Some(3),
                signal: None,
            },
            TurnResult::Interrupted,
        ),
        (
            ProcessVerdict::Ended {
                code: None,
                signal: Some(9),
            },
            TurnResult::Interrupted,
        ),
    ] {
        let world = world();
        let web = host("web");
        world.agents.set_tracking(&web, HOOKS);
        let key = world.agents.start(request(&web)).await.unwrap();
        world.agents.journal(&web, hook(1, 1, HookReport::Working));
        let check = Arc::new(FakeCheck::default());
        check.answers.lock().unwrap().insert(key.clone(), verdict);
        let follower = world
            .agents
            .follow_processes(web.clone(), Arc::clone(&check) as _, EVERY);
        eventually(|| row(&world.agents, &key).state.has_exited()).await;
        assert_eq!(row(&world.agents, &key).state.result(), Some(result));
        follower.abort();
    }
}

/// While the link is down the host is not asked and the row says the process
/// is not checked; evidence is dropped for the time and the check starts again
/// when the link is back.
#[tokio::test]
async fn the_process_check_stops_with_the_link_and_starts_again_when_it_is_back() {
    let world = world();
    let web = host("web");
    let key = world.agents.start(request(&web)).await.unwrap();
    let check = Arc::new(FakeCheck::default());
    let follower = world
        .agents
        .follow_processes(web.clone(), Arc::clone(&check) as _, EVERY);
    eventually(|| row(&world.agents, &key).tracking.process).await;

    world.agents.link_lost(&web);
    assert!(
        !row(&world.agents, &key).tracking.process,
        "it says so at once"
    );
    // A tick may be in flight: let it end, then count.
    tokio::time::sleep(Duration::from_millis(40)).await;
    let asks = check.asks.lock().unwrap().len();
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        check.asks.lock().unwrap().len(),
        asks,
        "not asked while down"
    );
    assert!(!row(&world.agents, &key).tracking.process);

    world.agents.link_regained(&web);
    eventually(|| check.asks.lock().unwrap().len() > asks).await;
    eventually(|| row(&world.agents, &key).tracking.process).await;
    follower.abort();
}

/// A host that cannot be asked is no evidence: the process is not tracked, no
/// row changes, and the next answer makes it tracked again. A record whose pane
/// is not known is not asked about and is never tracked.
#[tokio::test]
async fn the_process_check_makes_up_nothing_for_a_host_it_cannot_ask_or_a_pane_it_lacks() {
    let world = world();
    let web = host("web");
    let key = world.agents.start(request(&web)).await.unwrap();
    world.runtime.no_pane.store(true, Ordering::Relaxed);
    let unknown = world.agents.start(request(&web)).await.unwrap();
    let before = row(&world.agents, &key).state;
    let check = Arc::new(FakeCheck::default());
    check.fails.store(true, Ordering::Relaxed);
    let follower = world
        .agents
        .follow_processes(web.clone(), Arc::clone(&check) as _, EVERY);
    eventually(|| !check.asks.lock().unwrap().is_empty()).await;
    assert!(!row(&world.agents, &key).tracking.process);
    assert_eq!(row(&world.agents, &key).state, before, "no row changed");
    check.fails.store(false, Ordering::Relaxed);
    eventually(|| row(&world.agents, &key).tracking.process).await;
    assert!(
        !row(&world.agents, &unknown).tracking.process,
        "no pane, nothing to check"
    );
    assert!(
        check
            .asks
            .lock()
            .unwrap()
            .iter()
            .flatten()
            .all(|target| target.key == key),
        "the record with no pane is never asked about"
    );
    follower.abort();
}

/// The journal reader's channel feeds the rows for as long as it is open: the
/// host says hooks are tracked then, and when it ends hooks are not tracked
/// and every row of the host is stale by a gap that the next line of its
/// launch ends.
#[tokio::test]
async fn a_followed_journal_feeds_the_rows_and_says_when_it_stops() {
    let world = world();
    let web = host("web");
    let key = world.agents.start(request(&web)).await.unwrap();
    assert!(!row(&world.agents, &key).tracking.hooks);

    let (items, feed) = mpsc::channel(8);
    let follower = world.agents.follow_journal(web.clone(), feed);
    assert!(row(&world.agents, &key).tracking.hooks);
    items.send(hook(1, 1, HookReport::Working)).await.unwrap();
    for _ in 0..400 {
        if row(&world.agents, &key).state.activity() == Activity::Working {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(row(&world.agents, &key).state.activity(), Activity::Working);

    drop(items);
    follower.await.unwrap();
    let after = row(&world.agents, &key);
    assert!(!after.tracking.hooks);
    assert!(after.state.is_stale(), "events may have been missed");
    assert_eq!(after.state.activity(), Activity::Working);
}

/// A reader that is replaced (the connection came back and a new one read
/// the journal) is the current one; the old one stopping afterwards ends
/// nothing that is the new one's: hooks stay tracked and no gap is marked.
#[tokio::test]
async fn an_older_journal_follower_stopping_after_a_newer_one_began_changes_nothing() {
    let world = world();
    let web = host("web");
    let key = world.agents.start(request(&web)).await.unwrap();
    let (old_items, old_feed) = mpsc::channel(8);
    let old = world.agents.follow_journal(web.clone(), old_feed);
    let (new_items, new_feed) = mpsc::channel(8);
    let new = world.agents.follow_journal(web.clone(), new_feed);
    new_items
        .send(hook(1, 1, HookReport::Working))
        .await
        .unwrap();
    for _ in 0..400 {
        if row(&world.agents, &key).state.activity() == Activity::Working {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    drop(old_items);
    old.await.unwrap();
    let after = row(&world.agents, &key);
    assert!(after.tracking.hooks, "the new follower still reads");
    assert!(!after.state.is_stale(), "no gap was marked");

    drop(new_items);
    new.await.unwrap();
    assert!(!row(&world.agents, &key).tracking.hooks);
}

#[tokio::test]
async fn a_host_without_any_status_source_lists_its_sessions_as_unknown_and_says_what_is_tracked() {
    let world = world();
    let bare = host("bare");
    let started = world.agents.start(request(&bare)).await.unwrap();
    let found = key_on(&bare, 9);
    world
        .agents
        .discovered(found.clone(), None, Some(AgentCli::Codex), None)
        .unwrap();
    for key in [&started, &found] {
        let row = row(&world.agents, key);
        assert_eq!(row.state.activity(), Activity::Unknown);
        assert!(!row.tracking.reports_status());
        assert!(row.tracking.describe().starts_with(
            "Hook events are not read on this host; its screen is read only through a pane stream"
        ));
    }

    // Where hooks report, a launch is Starting until they confirm it.
    let web = host("web");
    world.agents.set_tracking(&web, HOOKS);
    let launched = world.agents.start(request(&web)).await.unwrap();
    let row = row(&world.agents, &launched);
    assert_eq!(row.state.activity(), Activity::Starting);
    assert_eq!(
        row.tracking.describe(),
        "Hook events are read; its screen is read only through a pane stream (a full tmux view shows whichever window is selected); process exits are not checked now"
    );
    // Every tracking says something different.
    let all = [
        Tracking::default(),
        HOOKS,
        Tracking {
            screens: true,
            ..Tracking::default()
        },
        Tracking {
            hooks: true,
            screens: true,
            ..Tracking::default()
        },
        Tracking {
            process: true,
            ..Tracking::default()
        },
        Tracking {
            no_helper: true,
            ..Tracking::default()
        },
        Tracking {
            cli_unknown: true,
            ..Tracking::default()
        },
    ]
    .map(Tracking::describe);
    for (i, a) in all.iter().enumerate() {
        for b in &all[i + 1..] {
            assert_ne!(a, b);
        }
    }
}

fn open_gate_stream(world: &World, agent: bool) -> (SessionId, mpsc::Sender<TerminalEvent>) {
    let (id, events, _) = gate_stream_with_input(world, agent);
    (id, events)
}

fn gate_stream_with_input(
    world: &World,
    agent: bool,
) -> (
    SessionId,
    mpsc::Sender<TerminalEvent>,
    mpsc::Receiver<crate::ports::TerminalInput>,
) {
    gate_stream_of(
        world,
        SessionMeta {
            agent,
            ..SessionMeta::of(SessionKind::Ssh)
        },
    )
}

fn gate_stream_of(
    world: &World,
    meta: SessionMeta,
) -> (
    SessionId,
    mpsc::Sender<TerminalEvent>,
    mpsc::Receiver<crate::ports::TerminalInput>,
) {
    struct Quiet;
    impl OutputSink for Quiet {
        fn send_output(&self, _batch: Vec<u8>) -> Result<(), SinkClosed> {
            Ok(())
        }
        fn send_exit(&self, _code: Option<u32>) {}
    }
    struct Nothing;
    impl Terminator for Nothing {
        fn terminate(&self) {}
    }
    let (input, drain) = mpsc::channel(8);
    let (keep, events) = mpsc::channel(8);
    let stream = TerminalStream {
        input,
        events,
        terminator: Box::new(Nothing),
    };
    let id = world
        .sessions
        .attach(world.sessions.reserve().unwrap(), stream, Quiet, meta);
    (id, keep, drain)
}

#[tokio::test]
async fn the_gate_refuses_a_needs_input_target_and_returns_it_in_the_skipped_list() {
    let world = world();
    let web = host("web");
    let (_id1, _one) = open_gate_stream(&world, true);
    let (_id2, _two) = open_gate_stream(&world, true);
    let idle = idle_agent(&world, &web, 1).await;
    let waiting = idle_agent(&world, &web, 2).await;
    world.agents.journal(
        &web,
        hook(2, 2, HookReport::NeedsInput(Some(InputKind::Permission))),
    );
    // A stream that shows no agent is no business of the gate.
    let (plain, _keep) = open_gate_stream(&world, false);

    let gated = world
        .agents
        .gate(&[SessionId::new(1), SessionId::new(2), plain]);

    assert_eq!(gated.allowed, [plain]);
    assert_eq!(
        gated.skipped,
        [
            GateSkip {
                id: SessionId::new(1),
                key: Some(idle.clone()),
                refusal: Refusal::Advisory
            },
            GateSkip {
                id: SessionId::new(2),
                key: Some(waiting),
                refusal: Refusal::NeedsInput,
            }
        ]
    );
    assert_eq!(row(&world.agents, &idle).state.activity(), Activity::Idle);
}

#[tokio::test]
async fn the_gate_refuses_unknown_and_stale_targets_with_distinct_reasons() {
    let world = world();
    let (web, bare) = (host("web"), host("bare"));
    let (_id1, _one) = open_gate_stream(&world, true);
    let (_id2, _two) = open_gate_stream(&world, true);
    let (_id3, _three) = open_gate_stream(&world, true);
    let fresh = idle_agent(&world, &web, 1).await;
    let stale = idle_agent(&world, &web, 2).await;
    world.agents.journal(
        &web,
        JournalItem::Gap {
            agent: token(2),
            last: 1,
            next: 3,
        },
    );
    let unknown = world.agents.start(request(&bare)).await.unwrap();
    attach(&world.agents, &unknown, 3);

    let gated = world
        .agents
        .gate(&[SessionId::new(1), SessionId::new(2), SessionId::new(3)]);

    assert_eq!(gated.allowed, Vec::<SessionId>::new());
    let reasons: Vec<_> = gated
        .skipped
        .iter()
        .map(|skip| (skip.key.clone().unwrap(), skip.refusal))
        .collect();
    assert_eq!(
        reasons,
        [
            (fresh, Refusal::Advisory),
            (stale, Refusal::Stale),
            (unknown, Refusal::Unknown)
        ]
    );
    assert_ne!(Refusal::Stale.reason(), Refusal::Unknown.reason());

    // A lost link refuses the fresh one too, as stale.
    world.agents.link_lost(&web);
    let gated = world.agents.gate(&[SessionId::new(1)]);
    assert_eq!(gated.skipped[0].refusal, Refusal::Stale);
}

#[tokio::test]
async fn an_agent_pane_with_no_record_is_refused_as_unknown() {
    let world = world();
    let (agent_pane, _keep_agent) = open_gate_stream(&world, true);
    let (plain, _keep_plain) = open_gate_stream(&world, false);

    let gated = world.agents.gate(&[agent_pane, plain]);

    assert_eq!(gated.allowed, [plain]);
    assert_eq!(
        gated.skipped,
        [GateSkip {
            id: agent_pane,
            key: None,
            refusal: Refusal::Unknown,
        }]
    );
}

#[tokio::test]
async fn an_automatic_interrupt_never_waits_for_queue_space() {
    let world = world();
    let (id, _keep, mut receiver) = gate_stream_with_input(&world, false);
    world
        .sessions
        .write_text(id, "in flight".into())
        .await
        .unwrap();
    let active = receiver.recv().await.unwrap().at_writer().unwrap();
    assert_eq!(
        world
            .agents
            .write_input(id, "\u{3}".into(), None, Vec::new())
            .await
            .unwrap()
            .unwrap_err()
            .skip
            .refusal,
        Refusal::Busy
    );
    world
        .sessions
        .write_text(id, "queued".into())
        .await
        .unwrap();
    drop(active);
    assert_eq!(
        world
            .agents
            .write_input(id, "\u{3}".into(), None, Vec::new())
            .await
            .unwrap()
            .unwrap_err()
            .skip
            .refusal,
        Refusal::Busy
    );
    drop(receiver.recv().await.unwrap().at_writer().unwrap());
    for _ in 0..receiver.capacity() {
        world
            .sessions
            .write_text(id, "manual".into())
            .await
            .unwrap();
    }
    let skipped = world
        .agents
        .write_input(id, "\u{3}".into(), None, Vec::new())
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(skipped.skip.refusal, Refusal::Busy);
    while let Ok(input) = receiver.try_recv() {
        assert!(
            matches!(input.at_writer().unwrap().0, crate::ports::TerminalInput::Text(s) if s == "manual")
        );
    }
    let (result, input) = tokio::join!(
        world
            .agents
            .write_input(id, "\u{3}".into(), None, Vec::new()),
        async { receiver.recv().await.unwrap().at_writer().unwrap().0 }
    );
    assert_eq!(result.unwrap(), Ok(()));
    assert!(matches!(input, crate::ports::TerminalInput::Text(s) if s == "\u{3}"));
}

#[tokio::test]
async fn a_fresh_same_kind_prompt_after_a_gap_refuses_the_old_confirmation() {
    let world = world();
    let web = host("web");
    let (id, _stream, mut input) = gate_stream_with_input(&world, true);
    idle_agent(&world, &web, 1).await;
    let prompt = HookReport::NeedsInput(Some(InputKind::Permission));
    world.agents.journal(&web, hook(1, 2, prompt));
    let old = world
        .agents
        .gate_input(id, None)
        .unwrap_err()
        .confirmation
        .unwrap();
    world.agents.journal(
        &web,
        JournalItem::Gap {
            agent: token(1),
            last: 2,
            next: 4,
        },
    );
    world.agents.journal(&web, hook(1, 4, prompt));
    let refused = world.agents.gate_input(id, Some(&old)).unwrap_err();
    assert_eq!(refused.skip.refusal, Refusal::Changed);
    assert_ne!(refused.confirmation.unwrap(), old);
    assert!(input.try_recv().is_err());
}

#[tokio::test]
async fn a_confirmed_answer_refuses_a_new_prompt_at_the_writer() {
    let world = world();
    let web = host("web");
    let (id, _stream, mut input) = gate_stream_with_input(&world, true);
    idle_agent(&world, &web, 1).await;
    let prompt = HookReport::NeedsInput(Some(InputKind::Permission));
    world.agents.journal(&web, hook(1, 2, prompt));
    let offer = offered(&world, id);
    let writing = world
        .agents
        .write_input(id, "old answer".into(), Some(&offer), Vec::new());
    tokio::pin!(writing);
    let answer = tokio::select! {
        biased;
        result = &mut writing => panic!("returned before handoff: {result:?}"),
        message = input.recv() => message.unwrap(),
    };
    let (_, delivery) = answer.split_delivery();
    let delivery = delivery.unwrap();
    // The prompt changes after admission and before the writer's handoff,
    // which decides under the record lock.
    world.agents.journal(&web, hook(1, 3, HookReport::Working));
    world.agents.journal(&web, hook(1, 4, prompt));
    assert_eq!(
        delivery.poll_start::<()>(|| panic!("old answer reached the writer"), |()| true),
        std::task::Poll::Ready(None)
    );
    assert_eq!(
        writing.await.unwrap().unwrap_err().skip.refusal,
        Refusal::Changed
    );
    assert!(input.try_recv().is_err());
}

#[tokio::test]
async fn a_write_its_transport_cannot_take_at_once_is_busy_and_never_sent_later() {
    let world = world();
    let (id, _keep, mut receiver) = gate_stream_with_input(&world, false);
    let writing = world
        .agents
        .write_input(id, "make deploy\r".into(), None, Vec::new());
    tokio::pin!(writing);
    let message = tokio::select! {
        biased;
        result = &mut writing => panic!("returned before handoff: {result:?}"),
        message = receiver.recv() => message.unwrap(),
    };
    let (_, delivery) = message.split_delivery();
    let delivery = delivery.unwrap();
    assert_eq!(
        delivery.poll_start(|| std::task::Poll::<()>::Pending, |()| false),
        std::task::Poll::Ready(None)
    );
    assert_eq!(
        writing.await.unwrap().unwrap_err().skip.refusal,
        Refusal::Busy
    );
    // The transport becomes ready: the write was refused and stays so.
    assert_eq!(
        delivery.poll_start::<()>(|| panic!("a busy write reached the writer"), |()| true),
        std::task::Poll::Ready(None)
    );
    assert!(!delivery.begin());
}

/// Waits until the session's kept output ends with `text`.
async fn shown(world: &World, id: SessionId, text: &[u8]) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !world.sessions.tail(id).unwrap().0.ends_with(text) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the output reached the session tail");
}

/// A write admitted while `prompt` comes in on its way to the writer.
async fn write_while_shown(prompt: &'static [u8]) -> (Result<(), Refusal>, bool) {
    let world = world();
    let (id, output, mut receiver) = gate_stream_with_input(&world, false);
    let (result, written) = tokio::join!(
        world
            .agents
            .write_input(id, "ls\r".into(), None, Vec::new()),
        async {
            let message = receiver.recv().await.unwrap();
            output
                .send(TerminalEvent::Output(prompt.to_vec()))
                .await
                .unwrap();
            shown(&world, id, prompt).await;
            // Dropped after the first write when it is let out: reported sent.
            message.at_writer().is_some()
        }
    );
    (
        result.unwrap().map_err(|refused| refused.skip.refusal),
        written,
    )
}

#[tokio::test]
async fn a_secret_prompt_that_arrives_before_the_writer_decides_refuses_the_write() {
    for prompt in [
        &b"$ sudo -v\r\n[sudo] password for ops: "[..],
        b"$ su -\r\nPassword: ",
        b"login: ops\r\nPassword:",
        b"$ mysql -u root -p\r\nEnter password: ",
        b"Enter passphrase for key '/home/ops/.ssh/id_ed25519': ",
    ] {
        assert_eq!(
            write_while_shown(prompt).await,
            (Err(Refusal::SecretPrompt), false),
            "{}",
            String::from_utf8_lossy(prompt)
        );
    }
}

#[tokio::test]
async fn an_active_file_offer_reports_why_an_automatic_interrupt_was_skipped() {
    #[derive(Debug, Default)]
    struct Offers(tokio::sync::Notify);

    impl crate::ports::TransferHost for Offers {
        fn offered(
            &self,
            _: SessionId,
            _: u64,
            _: tauminus_domain::Wants,
            _: crate::ports::TransferKind,
        ) {
            self.0.notify_one();
        }
        fn event(&self, _: SessionId, _: crate::ports::TransferEvent) {}
    }

    let world = world();
    let offers = Arc::new(Offers::default());
    world.sessions.set_transfer_host(offers.clone());
    let (id, output, mut input) = gate_stream_of(
        &world,
        SessionMeta {
            transfers: true,
            ..SessionMeta::of(SessionKind::Ssh)
        },
    );
    output
        .send(TerminalEvent::Output(
            b"rz\r**\x18B00000000000000\r\x8a\x11".to_vec(),
        ))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), offers.0.notified())
        .await
        .unwrap();
    let offer = world.sessions.waiting_offer(id).unwrap().unwrap();
    let refused = world
        .agents
        .write_input(id, "\u{3}".into(), None, vec![])
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(refused.skip.refusal, Refusal::Transferring);
    assert!(input.try_recv().is_err());
    assert_eq!(world.sessions.waiting_offer(id).unwrap(), Some(offer));
}

#[tokio::test]
async fn a_serial_line_under_xon_xoff_takes_no_automatic_input() {
    // The device can send XOFF with nothing queued and show a sign-in
    // prompt before XON: a write taken then would land there.
    let world = world();
    let (paced, _keep, mut input) = gate_stream_of(
        &world,
        SessionMeta {
            software_flow: true,
            ..SessionMeta::of(SessionKind::Serial)
        },
    );
    let (plain, _plain_keep, _plain_input) =
        gate_stream_of(&world, SessionMeta::of(SessionKind::Serial));
    let gated = world.agents.gate(&[paced, plain]);
    assert_eq!(gated.allowed, [plain]);
    assert_eq!(
        gated.skipped.iter().map(|s| s.refusal).collect::<Vec<_>>(),
        [Refusal::SoftwareFlow]
    );
    let refused = world
        .agents
        .write_input(paced, "ls\r".into(), None, Vec::new())
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(refused.skip.refusal, Refusal::SoftwareFlow);
    assert!(input.try_recv().is_err(), "nothing reached the writer");
}

fn guard(session: SessionId, epoch: u64, seen: Option<u64>) -> InputGuard {
    InputGuard {
        session,
        epoch,
        seen,
    }
}

/// A broadcast write to `peer`, decided at the epochs given and at the
/// source output `seen`, whose writer becomes ready after `change` runs.
async fn write_after(
    world: &World,
    peer: SessionId,
    receiver: &mut mpsc::Receiver<crate::ports::TerminalInput>,
    guards: Vec<InputGuard>,
    change: impl AsyncFnOnce(),
) -> (Result<(), Refusal>, bool) {
    let writing = world
        .agents
        .write_input(peer, "eckout ".into(), None, guards);
    tokio::pin!(writing);
    let message = tokio::select! {
        biased;
        result = &mut writing => panic!("returned before handoff: {result:?}"),
        message = receiver.recv() => message.unwrap(),
    };
    change().await;
    let (_, delivery) = message.split_delivery();
    let sent = delivery
        .unwrap()
        .poll_start::<()>(|| std::task::Poll::Ready(()), |()| true)
        == std::task::Poll::Ready(Some(()));
    (
        writing
            .await
            .unwrap()
            .map_err(|refused| refused.skip.refusal),
        sent,
    )
}

#[tokio::test]
async fn a_pane_that_leaves_the_broadcast_before_its_writer_is_ready_takes_nothing() {
    let world = world();
    let (source, _source_output, _source_input) = gate_stream_with_input(&world, false);
    let (peer, _peer_output, mut receiver) = gate_stream_with_input(&world, false);
    world.agents.input_changed(peer, 1);
    world.agents.input_changed(source, 4);
    let guards = vec![guard(peer, 1, None), guard(source, 4, None)];
    // The peer leaves after the view asked and before its writer is ready.
    let left = write_after(&world, peer, &mut receiver, guards.clone(), async || {
        world.agents.input_changed(peer, 2);
    })
    .await;
    assert_eq!(left, (Err(Refusal::Retargeted), false));
    // So does the source's own change.
    let guards = vec![guard(peer, 2, None), guard(source, 4, None)];
    let source_changed = write_after(&world, peer, &mut receiver, guards, async || {
        world.agents.input_changed(source, 5);
    })
    .await;
    assert_eq!(source_changed, (Err(Refusal::Retargeted), false));
    // A late report of an older epoch changes nothing.
    world.agents.input_changed(peer, 1);
    let guards = vec![guard(peer, 2, None), guard(source, 5, None)];
    assert_eq!(
        write_after(&world, peer, &mut receiver, guards, async || {}).await,
        (Ok(()), true)
    );
}

#[tokio::test]
async fn a_write_carries_its_epoch_ahead_of_the_view_report() {
    let world = world();
    let (peer, _keep, mut receiver) = gate_stream_with_input(&world, false);
    // The view changed to epoch 3 and decided there; its report is late.
    assert_eq!(
        write_after(
            &world,
            peer,
            &mut receiver,
            vec![guard(peer, 3, None)],
            async || {}
        )
        .await,
        (Ok(()), true)
    );
    // A write decided before that change now finds it.
    let refused = world
        .agents
        .write_input(peer, "ls\r".into(), None, vec![guard(peer, 2, None)])
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(refused.skip.refusal, Refusal::Retargeted);
    assert!(receiver.try_recv().is_err(), "nothing reached the writer");
}

#[tokio::test]
async fn a_sign_in_prompt_on_the_broadcast_source_refuses_the_peer_write_before_the_view_catches_up()
 {
    let world = world();
    let (source, output, _source_input) = gate_stream_with_input(&world, false);
    let (peer, _peer_output, mut receiver) = gate_stream_with_input(&world, false);
    let result = write_after(
        &world,
        peer,
        &mut receiver,
        vec![guard(peer, 1, None), guard(source, 1, None)],
        async || {
            output
                .send(TerminalEvent::Output(b"Password: ".to_vec()))
                .await
                .unwrap();
            shown(&world, source, b"Password: ").await;
        },
    )
    .await;
    assert_eq!(result, (Err(Refusal::SecretPrompt), false));
}

#[tokio::test]
async fn editing_the_completion_prefix_after_admission_refuses_the_suffix() {
    for on_source in [true, false] {
        let world = world();
        let (source, output, mut source_input) = gate_stream_with_input(&world, false);
        let (peer, _peer_output, mut peer_input) = gate_stream_with_input(&world, false);
        output
            .send(TerminalEvent::Output(b"$ git ch".to_vec()))
            .await
            .unwrap();
        shown(&world, source, b"$ git ch").await;
        let seen = world.sessions.received(source).unwrap();
        let (target, input) = if on_source {
            (source, &mut source_input)
        } else {
            (peer, &mut peer_input)
        };
        let result = write_after(
            &world,
            target,
            input,
            vec![guard(source, 0, Some(seen))],
            async || {
                output
                    .send(TerminalEvent::Output(b"x".to_vec()))
                    .await
                    .unwrap();
                shown(&world, source, b"x").await;
            },
        )
        .await;
        assert_eq!(
            result,
            (Err(Refusal::PromptMoved), false),
            "source write: {on_source}"
        );
    }
}

#[tokio::test]
async fn a_source_prompt_that_moves_on_before_the_writer_is_ready_refuses_the_write() {
    let world = world();
    let (source, output, _source_input) = gate_stream_with_input(&world, false);
    let (peer, _peer_output, mut receiver) = gate_stream_with_input(&world, false);
    output
        .send(TerminalEvent::Output(b"$ git ch".to_vec()))
        .await
        .unwrap();
    shown(&world, source, b"$ git ch").await;
    let seen = world.sessions.received(source).unwrap();
    // The echo of the accepted suffix keeps the prompt.
    let echoed = write_after(
        &world,
        peer,
        &mut receiver,
        vec![guard(source, 0, Some(seen))],
        async || {
            output
                .send(TerminalEvent::Output(b"eckout ".to_vec()))
                .await
                .unwrap();
            shown(&world, source, b"eckout ").await;
        },
    )
    .await;
    assert_eq!(echoed, (Ok(()), true));
    // Cursor visibility and color after the host echoed the suffix leave
    // the accepted line alone.
    assert_eq!(
        write_after(
            &world,
            peer,
            &mut receiver,
            vec![guard(source, 0, Some(seen))],
            async || {
                let cursor = b"\x1b[?25l\x1b[0m\x1b[?25h";
                output
                    .send(TerminalEvent::Output(cursor.to_vec()))
                    .await
                    .unwrap();
                shown(&world, source, cursor).await;
            }
        )
        .await,
        (Ok(()), true)
    );
    // A new prompt after the view asked.
    let moved = write_after(
        &world,
        peer,
        &mut receiver,
        vec![guard(source, 0, Some(seen))],
        async || {
            output
                .send(TerminalEvent::Output(b"\r\n$ ".to_vec()))
                .await
                .unwrap();
            shown(&world, source, b"\r\n$ ").await;
        },
    )
    .await;
    assert_eq!(moved, (Err(Refusal::PromptMoved), false));
}

#[tokio::test]
async fn output_that_asks_for_no_secret_lets_the_write_out() {
    assert_eq!(
        write_while_shown(b"$ echo password for ops:\r\npassword for ops:\r\n$ ").await,
        (Ok(()), true)
    );
}

#[tokio::test]
async fn a_write_that_reaches_its_writer_late_is_busy() {
    tokio::time::pause();
    let world = world();
    let (id, _keep, mut receiver) = gate_stream_with_input(&world, false);
    let (result, ()) = tokio::join!(
        world
            .agents
            .write_input(id, "ls\r".into(), None, Vec::new()),
        async {
            let message = receiver.recv().await.unwrap();
            tokio::time::advance(HANDOFF + Duration::from_millis(1)).await;
            assert!(message.at_writer().is_none(), "refused at the writer");
        }
    );
    assert_eq!(result.unwrap().unwrap_err().skip.refusal, Refusal::Busy);
}

#[tokio::test]
async fn a_busy_confirmed_answer_keeps_its_confirmation_for_one_retry() {
    let world = world();
    let web = host("web");
    let (id, _stream, mut input) = gate_stream_with_input(&world, true);
    idle_agent(&world, &web, 1).await;
    world.agents.journal(
        &web,
        hook(1, 2, HookReport::NeedsInput(Some(InputKind::Permission))),
    );
    let offer = offered(&world, id);
    // A manual key is still being written: the answer does not queue
    // behind it.
    world
        .sessions
        .write_text(id, "manual".into())
        .await
        .unwrap();
    let prior = input.recv().await.unwrap().at_writer().unwrap();
    let busy = world
        .agents
        .write_input(id, "yes\r".into(), Some(&offer), Vec::new())
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(busy.skip.refusal, Refusal::Busy);
    drop(prior);
    // Nor at a transport that cannot take it now.
    let (result, ()) = tokio::join!(
        world
            .agents
            .write_input(id, "yes\r".into(), Some(&offer), Vec::new()),
        async {
            let (_, delivery) = input.recv().await.unwrap().split_delivery();
            let refused = delivery
                .unwrap()
                .poll_start(|| std::task::Poll::<()>::Pending, |()| false);
            assert_eq!(refused, std::task::Poll::Ready(None));
        }
    );
    assert_eq!(result.unwrap().unwrap_err().skip.refusal, Refusal::Busy);
    assert_eq!(world.agents.gate_input(id, Some(&offer)), Ok(()));
    // A writer can be ready without sending a byte. Its error still
    // reaches the adapter and the same live prompt can be retried.
    for attempt in [Ok(0usize), Err(())] {
        let (result, first) = tokio::join!(
            world
                .agents
                .write_input(id, "yes\r".into(), Some(&offer), Vec::new()),
            async {
                let (_, delivery) = input.recv().await.unwrap().split_delivery();
                delivery.unwrap().poll_start(
                    || std::task::Poll::Ready(attempt),
                    |n| matches!(n, Ok(n) if *n > 0),
                )
            }
        );
        assert_eq!(first, std::task::Poll::Ready(Some(attempt)));
        assert_eq!(result.unwrap().unwrap_err().skip.refusal, Refusal::Failed);
        assert_eq!(world.agents.gate_input(id, Some(&offer)), Ok(()));
    }
    let (result, sent) = tokio::join!(
        world
            .agents
            .write_input(id, "yes\r".into(), Some(&offer), Vec::new()),
        async { input.recv().await.unwrap().at_writer().unwrap().0 }
    );
    assert_eq!(result.unwrap(), Ok(()));
    assert!(matches!(sent, crate::ports::TerminalInput::Text(s) if s == "yes\r"));
    assert_eq!(refusal_with(&world, id, &offer), Refusal::Changed);
}

/// The confirmation offered for `id`'s current prompt.
fn offered(world: &World, id: SessionId) -> InputConfirmation {
    world
        .agents
        .gate_input(id, None)
        .unwrap_err()
        .confirmation
        .unwrap()
}

/// Why `id` refuses input confirmed with `offer`.
fn refusal_with(world: &World, id: SessionId, offer: &InputConfirmation) -> Refusal {
    world
        .agents
        .gate_input(id, Some(offer))
        .unwrap_err()
        .skip
        .refusal
}

#[tokio::test]
async fn a_confirmation_allows_exactly_one_send_to_that_session() {
    let world = world();
    let web = host("web");
    let (first, _one, mut receiver) = gate_stream_with_input(&world, true);
    let (second, _two) = open_gate_stream(&world, true);
    let waiting = idle_agent(&world, &web, 1).await;
    let _other = idle_agent(&world, &web, 2).await;
    assert!(
        world
            .agents
            .gate_input(first, None)
            .unwrap_err()
            .confirmation
            .is_none()
    );
    world.agents.journal(
        &web,
        hook(1, 2, HookReport::NeedsInput(Some(InputKind::Permission))),
    );
    let offer = offered(&world, first);
    assert_eq!(offer.key, waiting);
    let blocked = world
        .agents
        .write_input(first, "unexpected".into(), None, Vec::new())
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(blocked.skip.refusal, Refusal::NeedsInput);
    assert!(receiver.try_recv().is_err());
    assert_eq!(refusal_with(&world, second, &offer), Refusal::Changed);
    assert_eq!(world.agents.gate_input(first, Some(&offer)), Ok(()));
    // Concurrent callers race the same offer; only one may enqueue.
    let (left, right, input) = tokio::join!(
        world
            .agents
            .write_input(first, "one".into(), Some(&offer), Vec::new()),
        world
            .agents
            .write_input(first, "two".into(), Some(&offer), Vec::new()),
        async { receiver.recv().await.unwrap().at_writer().unwrap().0 }
    );
    assert_ne!(left.unwrap().is_ok(), right.unwrap().is_ok());
    assert!(matches!(input, crate::ports::TerminalInput::Text(_)));
    assert!(receiver.try_recv().is_err());
    assert_eq!(refusal_with(&world, first, &offer), Refusal::Changed);
    let next = offered(&world, first);
    world.agents.journal(&web, hook(1, 3, HookReport::Working));
    let changed = world.agents.gate_input(first, Some(&next)).unwrap_err();
    assert_eq!(changed.skip.refusal, Refusal::Changed);
    assert!(changed.confirmation.is_none());
    world
        .agents
        .journal(&web, hook(1, 4, HookReport::NeedsInput(None)));
    let question = offered(&world, first);
    world.agents.journal(
        &web,
        hook(1, 5, HookReport::NeedsInput(Some(InputKind::Permission))),
    );
    let changed = world
        .agents
        .write_input(first, "outdated".into(), Some(&question), Vec::new())
        .await
        .unwrap()
        .unwrap_err();
    assert!(receiver.try_recv().is_err());
    assert_eq!(changed.skip.refusal, Refusal::Changed);
    let latest = changed.confirmation.unwrap();
    world.agents.mark_stale(&waiting);
    let stale = world.agents.gate_input(first, Some(&latest)).unwrap_err();
    assert_eq!(stale.skip.refusal, Refusal::Changed);
    assert!(stale.confirmation.is_none());
    world.sessions.close(first).unwrap();
    assert_eq!(refusal_with(&world, first, &latest), Refusal::Gone);
}

#[tokio::test]
async fn the_65th_attached_stream_is_refused_with_the_cap_while_detached_records_are_unlimited() {
    let world = world();
    let web = host("web");
    let keys: Vec<SessionKey> = (1..=100)
        .map(|n| {
            let key = key_on(&web, n);
            world
                .agents
                .discovered(key.clone(), Some(token(n)), Some(AgentCli::Codex), None)
                .unwrap();
            key
        })
        .collect();
    assert_eq!(world.agents.rows().len(), 100);

    for (id, key) in (1..).zip(&keys[..MAX_ATTACHED]) {
        attach(&world.agents, key, id);
    }
    let refused = world.agents.reserve(&keys[MAX_ATTACHED]).unwrap_err();
    assert!(matches!(refused, AgentError::Cap));
    assert!(refused.to_string().contains("at most 64"));
    // An attached session attaches again in its own slot.
    attach(&world.agents, &keys[0], 500);

    // A reservation counts until it is used or dropped.
    world.agents.detach(&keys[1]).unwrap();
    let slot = world.agents.reserve(&keys[MAX_ATTACHED]).unwrap();
    assert!(matches!(
        world.agents.reserve(&keys[MAX_ATTACHED + 1]),
        Err(AgentError::Cap)
    ));
    drop(slot);
    attach(&world.agents, &keys[MAX_ATTACHED + 1], 501);
    assert_eq!(world.agents.rows().len(), 100);

    // The slot of a held stream does not outlive a detach while every
    // stream is taken.
    let held = world.agents.reserve(&keys[0]).unwrap();
    world.agents.detach(&keys[0]).unwrap();
    attach(&world.agents, &keys[MAX_ATTACHED + 2], 502);
    assert!(matches!(
        world.agents.attach(held, SessionId::new(503)),
        Err(AgentError::Cap)
    ));
}

/// A hook line that shows nothing new publishes nothing: a program that holds
/// the launch key can write lines as fast as it likes, and each would otherwise
/// reach every subscriber of the list. Only a line that changes what the list
/// shows is a change.
#[tokio::test]
async fn evidence_that_changes_nothing_the_list_shows_is_not_published() {
    let world = world();
    let web = host("web");
    let first = idle_agent(&world, &web, 1).await;
    let mut list = world.agents.subscribe();
    let Some(ListEvent::Rows(_)) = list.next().await else {
        panic!("rows first");
    };
    world.agents.journal(&web, hook(1, 2, HookReport::Working));
    let Some(ListEvent::Change(AgentChange::Row(row))) = list.next().await else {
        panic!("a change");
    };
    assert_eq!(row.state.activity(), Activity::Working);
    // The same report again, many times, and numbers that are repeats or past
    // the helper's counting: nothing changes, nothing is published.
    for seq in 3..40 {
        world
            .agents
            .journal(&web, hook(1, seq, HookReport::Working));
    }
    world.agents.journal(&web, hook(1, 2, HookReport::Working));
    world
        .agents
        .journal(&web, hook(1, u64::MAX, HookReport::Idle));
    world.agents.journal(
        &web,
        JournalItem::Gap {
            agent: token(1),
            last: 39,
            next: 41,
        },
    );
    world.agents.journal(
        &web,
        JournalItem::Gap {
            agent: token(1),
            last: 39,
            next: 41,
        },
    );
    // The first gap marks the row stale, which is a change; the second is not.
    let Some(ListEvent::Change(AgentChange::Row(stale))) = list.next().await else {
        panic!("the gap");
    };
    assert!(stale.state.is_stale());
    // A change that follows is the next event: nothing was queued before it.
    world.agents.journal(&web, hook(1, 41, HookReport::Idle));
    let Some(ListEvent::Change(AgentChange::Row(idle))) = list.next().await else {
        panic!("idle");
    };
    assert_eq!(idle.key, first);
    assert_eq!(idle.state.activity(), Activity::Idle);
    assert!(!idle.state.is_stale());
}

#[tokio::test]
async fn the_list_streams_every_row_then_one_change_per_update() {
    let world = world();
    let web = host("web");
    let first = idle_agent(&world, &web, 1).await;
    let mut list = world.agents.subscribe();
    let Some(ListEvent::Rows(rows)) = list.next().await else {
        panic!("rows first");
    };
    assert_eq!(rows.len(), 1);

    world.agents.journal(&web, hook(1, 2, HookReport::Working));
    let Some(ListEvent::Change(AgentChange::Row(row))) = list.next().await else {
        panic!("a change");
    };
    assert_eq!(row.key, first);
    assert_eq!(row.state.activity(), Activity::Working);

    world.agents.remove(&first).unwrap();
    assert_eq!(
        list.next().await,
        Some(ListEvent::Change(AgentChange::Removed(first)))
    );

    // A subscriber far behind gets every row again.
    let second = world.agents.start(request(&web)).await.unwrap();
    for _ in 0..=CHANGES {
        world.agents.seen(&second).unwrap();
    }
    let Some(ListEvent::Rows(rows)) = list.next().await else {
        panic!("rows again");
    };
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].key, second);
}

#[tokio::test]
async fn a_finished_turn_is_unseen_until_this_device_shows_it() {
    let world = world();
    let web = host("web");
    let key = idle_agent(&world, &web, 1).await;
    world.agents.journal(&web, hook(1, 2, HookReport::Working));
    world.agents.journal(
        &web,
        hook(
            1,
            3,
            HookReport::TurnEnded(tauminus_domain::agent_status::Outcome::Completed),
        ),
    );
    assert!(row(&world.agents, &key).unseen);
    world.agents.seen(&key).unwrap();
    assert!(!row(&world.agents, &key).unseen);
}

#[tokio::test]
async fn journal_items_reach_only_the_launch_they_name_on_its_own_host() {
    let world = world();
    let (web, db) = (host("web"), host("db"));
    let on_web = idle_agent(&world, &web, 1).await;
    let on_db = idle_agent(&world, &db, 2).await;

    // A launch of another host, and one with no record, change nothing.
    world.agents.journal(&db, hook(1, 2, HookReport::Working));
    world.agents.journal(&web, hook(9, 2, HookReport::Working));
    assert_eq!(row(&world.agents, &on_web).state.activity(), Activity::Idle);

    // A restart makes every session of that host stale, none elsewhere.
    world
        .agents
        .journal(&web, JournalItem::Restarted { restart: 1 });
    assert!(row(&world.agents, &on_web).state.is_stale());
    assert!(!row(&world.agents, &on_db).state.is_stale());

    // The screen of a pane feeds the same record; a gap there is stale.
    world
        .agents
        .pane(SessionId::new(2), &PaneSignal::Gap)
        .unwrap();
    assert!(row(&world.agents, &on_db).state.is_stale());
}

#[tokio::test]
async fn resume_starts_the_conversation_in_a_new_session_and_keeps_the_old_record() {
    let world = world();
    let web = host("web");
    world.agents.set_tracking(&web, HOOKS);
    // The runtime gave the new Claude Code conversation its id at the start,
    // so the record can name it: no evidence is needed first.
    let old = world.agents.start(request(&web)).await.unwrap();
    let conversation = AgentRef::parse("00000000-0000-4000-8000-000000000001").unwrap();
    assert_eq!(
        row(&world.agents, &old).conversation,
        Some(conversation.clone())
    );

    let new = world.agents.resume(&old).await.unwrap();

    // A resume is another session with its own key and row, and the first
    // row stays as it was, with its conversation.
    assert_ne!(new, old);
    assert_eq!(world.agents.rows().len(), 2);
    assert_eq!(
        row(&world.agents, &old).conversation,
        Some(conversation.clone())
    );
    let starts = world.runtime.starts.lock().unwrap().clone();
    assert_eq!(starts[1].resume, Some(conversation.clone()));
    assert_eq!(starts[1].folder.as_deref(), Some("/srv/web"));
    let row = row(&world.agents, &new);
    assert_eq!(row.conversation, Some(conversation));
    assert_eq!(row.project, Some(project()));
}

#[tokio::test]
async fn an_agent_whose_reference_is_not_known_at_launch_cannot_resume_until_one_is_stored() {
    let world = world();
    let web = host("web");
    // Codex gives no id at launch: the record has none, and a resume says so.
    let mut codex = request(&web);
    codex.cli = AgentCli::Codex;
    let old = world.agents.start(codex).await.unwrap();
    assert_eq!(row(&world.agents, &old).conversation, None);
    assert!(matches!(
        world.agents.resume(&old).await,
        Err(AgentError::NoConversation)
    ));
    assert_eq!(world.agents.rows().len(), 1);
    assert_eq!(world.runtime.starts.lock().unwrap().len(), 1);
    // A reference that evidence stores later makes it resumable.
    let conversation = AgentRef::parse("c0ffee").unwrap();
    world
        .agents
        .set_conversation(&old, conversation.clone())
        .unwrap();
    let new = world.agents.resume(&old).await.unwrap();
    assert_eq!(row(&world.agents, &new).conversation, Some(conversation));
}

#[tokio::test]
async fn cancel_goes_to_the_runtime_for_a_known_session_only() {
    let world = world();
    let web = host("web");
    let key = world.agents.start(request(&web)).await.unwrap();
    world.agents.cancel(&key).await.unwrap();
    assert!(matches!(
        world.agents.cancel(&key_on(&web, 42)).await,
        Err(AgentError::NotFound)
    ));
    // A session found without a launch of ours has no known agent.
    let found = key_on(&web, 50);
    world
        .agents
        .discovered(found.clone(), None, None, None)
        .unwrap();
    world.agents.cancel(&found).await.unwrap();
    assert!(world.runtime.located.lock().unwrap().is_empty());
    assert_eq!(
        *world.runtime.launches.lock().unwrap(),
        [Some(token(1)), None],
        "the launch key goes with each cancel"
    );
    assert_eq!(
        *world.runtime.cancels.lock().unwrap(),
        [
            (key, Some(AgentCli::ClaudeCode), Some(launch_pane(10))),
            // A session found without a launch has no launch key, so no pane
            // can be proven the agent's: none is asked for and none is sent to.
            (found, None, None)
        ]
    );
}

#[tokio::test]
async fn a_key_with_a_record_is_an_agent_session_and_one_without_is_not() {
    let world = world();
    let web = host("web");
    let key = world.agents.start(request(&web)).await.unwrap();
    assert!(world.agents.is_agent(&key));
    assert!(!world.agents.is_agent(&key_on(&web, 42)));
    world.agents.remove(&key).unwrap();
    assert!(!world.agents.is_agent(&key));
}

/// A launch key that a record has already is no reason to end the session a
/// start made: nothing proves it unused, since the user may have attached it.
/// It is listed without the key, so the hook lines of the first launch stay
/// with the first. A session key that has a record is that same session.
#[tokio::test]
async fn a_launch_key_that_is_known_lists_the_new_session_without_it_and_ends_nothing() {
    let world = world();
    let web = host("web");
    let first = world.agents.start(request(&web)).await.unwrap();

    *world.runtime.same_agent.lock().unwrap() = Some(token(1));
    let second = world.agents.start(request(&web)).await.unwrap();
    assert_ne!(first, second);
    assert_eq!(world.agents.rows().len(), 2);
    // The hook line of the key reaches the first launch and not the second.
    world.agents.journal(&web, hook(1, 1, HookReport::Working));
    assert_eq!(
        row(&world.agents, &first).state.activity(),
        Activity::Working
    );
    assert_ne!(
        row(&world.agents, &second).state.activity(),
        Activity::Working
    );

    // The runtime answers with a key that has a record: that is the same
    // session, which stays, and the start is a duplicate.
    let runtime = Arc::new(FakeRuntimeAnswer {
        key: Some(first.clone()),
        ..FakeRuntimeAnswer::default()
    });
    let agents = AgentSessions::new(
        Arc::clone(&runtime) as Arc<dyn AgentRuntime>,
        Arc::new(SessionManager::new(SessionConfig::default())),
        || HostTime(1),
    );
    agents.start(request(&web)).await.unwrap();
    let duplicate = agents.start(request(&web)).await;
    assert!(matches!(duplicate, Err(AgentError::Duplicate)));
    assert_eq!(agents.rows().len(), 1);
}

/// A runtime that always answers with one session key and a fresh launch key.
#[derive(Default)]
struct FakeRuntimeAnswer {
    key: Option<SessionKey>,
    next: AtomicU8,
}

impl AgentRuntime for FakeRuntimeAnswer {
    fn start<'a>(
        &'a self,
        _start: &'a AgentStart,
    ) -> BoxFuture<'a, Result<crate::ports::AgentStarted, AgentRuntimeError>> {
        let n = self.next.fetch_add(1, Ordering::Relaxed) + 1;
        let key = self.key.clone().unwrap();
        Box::pin(async move {
            Ok(crate::ports::AgentStarted {
                key,
                agent: token(n),
                conversation: None,
                pane: None,
            })
        })
    }

    fn cancel<'a>(
        &'a self,
        _key: &'a SessionKey,
        _cli: Option<AgentCli>,
        _pane: Option<LaunchPane>,
        _launch: Option<&'a LaunchToken>,
    ) -> BoxFuture<'a, Result<(), AgentRuntimeError>> {
        Box::pin(async { Ok(()) })
    }

    fn locate_pane<'a>(
        &'a self,
        _key: &'a SessionKey,
        _launch: Option<&'a LaunchToken>,
    ) -> BoxFuture<'a, Result<Option<LaunchPane>, AgentRuntimeError>> {
        Box::pin(async { Ok(None) })
    }

    fn reconcile_one<'a>(
        &'a self,
        _host: &'a HostRef,
    ) -> BoxFuture<'a, Result<Option<crate::ports::Reconciled>, AgentRuntimeError>> {
        Box::pin(async { Ok(None) })
    }

    fn host_removed(&self, _host: &HostRef) {}
}

/// A start that could not say the agent's pane leaves it unknown; each cancel
/// asks the host for it and sends to that pane. The answer is the session's
/// only pane, which nothing says is the agent's, so it is not kept.
#[tokio::test]
async fn a_cancel_finds_the_pane_a_start_could_not_say_and_does_not_keep_it() {
    let world = world();
    let web = host("web");
    world.runtime.no_pane.store(true, Ordering::Relaxed);
    let key = world.agents.start(request(&web)).await.unwrap();
    assert_eq!(world.runtime.located.lock().unwrap().len(), 0);

    world.agents.cancel(&key).await.unwrap();
    world.agents.cancel(&key).await.unwrap();

    // Asked each time, with the launch key the pane must carry, and both
    // cancels went to the pane that was found.
    assert_eq!(
        *world.runtime.located.lock().unwrap(),
        [key.clone(), key.clone()]
    );
    assert_eq!(
        *world.runtime.located_for.lock().unwrap(),
        [Some(token(1)), Some(token(1))]
    );
    let cancels = world.runtime.cancels.lock().unwrap();
    assert_eq!(cancels.len(), 2);
    assert!(
        cancels
            .iter()
            .all(|(_, _, pane)| *pane == Some(launch_pane(77)))
    );
}

/// A pane the start named is used as it is, and not asked for again.
#[tokio::test]
async fn a_cancel_of_a_known_pane_asks_the_host_nothing() {
    let world = world();
    let web = host("web");
    let key = world.agents.start(request(&web)).await.unwrap();
    world.agents.cancel(&key).await.unwrap();
    assert_eq!(*world.runtime.located.lock().unwrap(), []);
}

// The staleness of a row. The invariant: a row is stale if its host's link
// was down when the row was made or has been down since, and it stays so
// until evidence says otherwise; a row made while the link is up and never
// followed by a loss is fresh. These tests run every ordering of a row being
// made, a loss and a regain, up to six events.

#[derive(Clone, Copy, Debug)]
enum LinkEvent {
    /// A session is started and its row made.
    Row,
    Lost,
    Regained,
}

#[tokio::test]
async fn every_ordering_of_rows_losses_and_regains_leaves_each_row_as_stale_as_its_history() {
    const EVENTS: [LinkEvent; 3] = [LinkEvent::Row, LinkEvent::Lost, LinkEvent::Regained];
    let mut sequences: Vec<Vec<LinkEvent>> = vec![Vec::new()];
    let mut layer: Vec<Vec<LinkEvent>> = vec![Vec::new()];
    for _ in 0..6 {
        let mut next = Vec::new();
        for sequence in &layer {
            for event in EVENTS {
                let mut longer = sequence.clone();
                longer.push(event);
                next.push(longer);
            }
        }
        sequences.extend(next.iter().cloned());
        layer = next;
    }
    assert_eq!(sequences.len(), 1 + 3 + 9 + 27 + 81 + 243 + 729);
    let web = host("web");
    for sequence in sequences {
        let world = world();
        let mut down = false;
        // For each row, whether it should be stale.
        let mut expected: Vec<(SessionKey, bool)> = Vec::new();
        for (at, event) in sequence.iter().enumerate() {
            match event {
                LinkEvent::Row => {
                    let key = world.agents.start(request(&web)).await.unwrap();
                    expected.push((key, down));
                }
                LinkEvent::Lost => {
                    world.agents.link_lost(&web);
                    down = true;
                    for (_, stale) in &mut expected {
                        *stale = true;
                    }
                }
                LinkEvent::Regained => {
                    world.agents.link_regained(&web);
                    down = false;
                }
            }
            for (key, stale) in &expected {
                assert_eq!(
                    row(&world.agents, key).state.is_stale(),
                    *stale,
                    "{sequence:?} at {at}"
                );
            }
            assert_eq!(world.agents.rows().len(), expected.len());
        }
    }
}

mod streams {
    use std::sync::Mutex;

    use tauminus_domain::TerminalSize;
    use tauminus_domain::agent_status::{ScreenReport, Stamp};

    use super::*;
    use crate::ports::{OutputTap, PaneSignal, ScreenModel};

    struct Quiet;

    impl OutputSink for Quiet {
        fn send_output(&self, _batch: Vec<u8>) -> Result<(), SinkClosed> {
            Ok(())
        }
        fn send_exit(&self, _code: Option<u32>) {}
    }

    impl Terminator for Quiet {
        fn terminate(&self) {}
    }

    /// A screen model that keeps what it was asked and the way to its signals.
    #[derive(Default)]
    struct Screens {
        watched: Mutex<Vec<(HostRef, String)>>,
        signals: Mutex<Vec<mpsc::Sender<PaneSignal>>>,
    }

    struct NoTap;

    impl OutputTap for NoTap {
        fn output(&self, _: &[u8]) {}
        fn resize(&self, _: TerminalSize) {}
        fn end(&self) {}
    }

    impl ScreenModel for Screens {
        fn watch(
            &self,
            host: &HostRef,
            agent: &str,
            _size: TerminalSize,
            signals: mpsc::Sender<PaneSignal>,
        ) -> Arc<dyn OutputTap> {
            self.watched
                .lock()
                .unwrap()
                .push((host.clone(), agent.to_owned()));
            self.signals.lock().unwrap().push(signals);
            Arc::new(NoTap)
        }
    }

    fn size() -> TerminalSize {
        TerminalSize::new(100, 30).unwrap()
    }

    /// A made-up session of the manager, flagged as an agent's.
    fn open(world: &World) -> SessionId {
        let (events_tx, events) = mpsc::channel(8);
        let (input, input_rx) = mpsc::channel(8);
        let stream = TerminalStream {
            input,
            events,
            terminator: Box::new(Quiet),
        };
        let meta = SessionMeta {
            agent: true,
            ..SessionMeta::local()
        };
        // The stream stays open for the whole test: its ends are not dropped.
        std::mem::forget(events_tx);
        std::mem::forget(input_rx);
        world
            .sessions
            .attach(world.sessions.reserve().unwrap(), stream, Quiet, meta)
    }

    async fn until(what: &str, mut done: impl FnMut() -> bool) {
        for _ in 0..400 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("{what}");
    }

    #[tokio::test]
    async fn a_plain_agent_starts_attached_and_leaves_when_its_pty_ends() {
        let world = world();
        let host = HostRef::Local;
        let screens = Screens::default();
        let (token, key, slot) = world.agents.reserve_plain(&host).unwrap();
        world
            .agents
            .record_plain(request(&host), key.clone(), token)
            .unwrap();
        assert_eq!(
            row(&world.agents, &key).state.activity(),
            Activity::Starting
        );
        let session = open(&world);
        world
            .agents
            .stream_started(slot, session, &StreamHandle::default(), &screens, size())
            .unwrap();
        assert_eq!(row(&world.agents, &key).attached, Some(session));
        world.agents.stream_ended(session);
        assert_eq!(world.agents.rows().len(), 0);
    }

    /// A saved host's connection drops under a plain agent: the process may
    /// still run there, so its row stays with its last activity, marked
    /// stale. Only the end of the process removes the row.
    #[tokio::test]
    async fn a_plain_agent_whose_connection_is_lost_keeps_its_row_stale() {
        let world = world();
        let web = host("web");
        let screens = Screens::default();
        let (token, key, slot) = world.agents.reserve_plain(&web).unwrap();
        world
            .agents
            .record_plain(request(&web), key.clone(), token)
            .unwrap();
        let session = open(&world);
        let (sink, id) = world.agents.sink(Quiet);
        id.set(session).unwrap();
        world
            .agents
            .stream_started(slot, session, &id, &screens, size())
            .unwrap();
        let signals = screens.signals.lock().unwrap()[0].clone();
        signals
            .send(PaneSignal::Evidence {
                evidence: Evidence::Screen(
                    Stamp {
                        seq: 1,
                        at: HostTime(100),
                    },
                    ScreenReport::Working,
                ),
                rule: None,
            })
            .await
            .unwrap();
        until("the status", || {
            row(&world.agents, &key).state.activity() == Activity::Working
        })
        .await;

        sink.send_lost();

        let lost = row(&world.agents, &key);
        assert_eq!(lost.attached, None);
        assert!(lost.state.is_stale());
        assert_eq!(lost.state.activity(), Activity::Working);
        assert_eq!(world.agents.rows().len(), 1, "the row is retained");

        // A plain agent whose process exits leaves the list.
        let (token, ended, slot) = world.agents.reserve_plain(&web).unwrap();
        world
            .agents
            .record_plain(request(&web), ended.clone(), token)
            .unwrap();
        let session = open(&world);
        let (sink, id) = world.agents.sink(Quiet);
        id.set(session).unwrap();
        world
            .agents
            .stream_started(slot, session, &id, &screens, size())
            .unwrap();
        sink.send_exit(Some(0));
        assert_eq!(
            world
                .agents
                .rows()
                .into_iter()
                .map(|row| row.key)
                .collect::<Vec<_>>(),
            [key]
        );
    }

    #[tokio::test]
    async fn an_attached_agent_shows_attached_and_its_screen_sets_its_status() {
        let world = world();
        let web = host("web");
        let screens = Screens::default();
        let key = world.agents.start(request(&web)).await.unwrap();
        assert_eq!(row(&world.agents, &key).attached, None);
        assert_eq!(row(&world.agents, &key).state.activity(), Activity::Unknown);

        let session = open(&world);
        let slot = world.agents.reserve(&key).unwrap();
        world
            .agents
            .stream_started(slot, session, &StreamHandle::default(), &screens, size())
            .unwrap();
        // The row is attached, and the model watches the pane of that agent on
        // that host.
        assert_eq!(row(&world.agents, &key).attached, Some(session));
        assert_eq!(
            *screens.watched.lock().unwrap(),
            [(web.clone(), "claude-code".to_owned())]
        );

        // What the screen shows reaches the row: the status is not Unknown.
        let signals = screens.signals.lock().unwrap()[0].clone();
        signals
            .send(PaneSignal::Evidence {
                evidence: Evidence::Screen(
                    Stamp {
                        seq: 1,
                        at: HostTime(100),
                    },
                    ScreenReport::Working,
                ),
                rule: None,
            })
            .await
            .unwrap();
        until("the status", || {
            row(&world.agents, &key).state.activity() == Activity::Working
        })
        .await;
    }

    #[tokio::test]
    async fn the_end_of_the_stream_keeps_the_row_detached_and_stale() {
        let world = world();
        let web = host("web");
        let screens = Screens::default();
        let key = world.agents.start(request(&web)).await.unwrap();
        let session = open(&world);
        let (sink, id) = world.agents.sink(Quiet);
        let slot = world.agents.reserve(&key).unwrap();
        id.set(session).unwrap();
        world
            .agents
            .stream_started(slot, session, &id, &screens, size())
            .unwrap();
        assert!(!row(&world.agents, &key).state.is_stale());

        sink.send_exit(Some(0));

        let ended = row(&world.agents, &key);
        assert_eq!(ended.attached, None);
        assert!(ended.state.is_stale());
        assert_eq!(world.agents.rows().len(), 1, "the row is retained");
        // The cap's count went with it: the stream can be attached again.
        let again = open(&world);
        let slot = world.agents.reserve(&key).unwrap();
        world
            .agents
            .stream_started(slot, again, &StreamHandle::default(), &screens, size())
            .unwrap();
        // The old stream's late end does not detach the new one.
        sink.send_lost();
        assert_eq!(row(&world.agents, &key).attached, Some(again));
    }

    /// The end of a stream that is not the record's current one changes
    /// nothing, and one that is detaches it, whichever way it ends.
    #[tokio::test]
    async fn only_the_current_stream_s_end_detaches_the_row() {
        let world = world();
        let web = host("web");
        let screens = Screens::default();
        let key = world.agents.start(request(&web)).await.unwrap();
        let (first, second) = (open(&world), open(&world));
        for session in [first, second] {
            let slot = world.agents.reserve(&key).unwrap();
            world
                .agents
                .stream_started(slot, session, &StreamHandle::default(), &screens, size())
                .unwrap();
        }
        world.agents.stream_ended(first);
        assert_eq!(row(&world.agents, &key).attached, Some(second));
        world.agents.stream_ended(second);
        assert_eq!(row(&world.agents, &key).attached, None);
        world.agents.stream_ended(SessionId::new(999));
    }

    /// A sink whose view is gone: every output is refused.
    struct Closed;

    impl OutputSink for Closed {
        fn send_output(&self, _batch: Vec<u8>) -> Result<(), SinkClosed> {
            Err(SinkClosed)
        }
        fn send_exit(&self, _code: Option<u32>) {}
    }

    /// Attaches a stream to `key` through a sink, as the attach command does.
    fn attach_through<S: OutputSink>(
        world: &World,
        key: &SessionKey,
        screens: &Screens,
        inner: S,
    ) -> (SessionId, StreamSink<S>) {
        let session = open(world);
        let (sink, id) = world.agents.sink(inner);
        let slot = world.agents.reserve(key).unwrap();
        id.set(session).unwrap();
        world
            .agents
            .stream_started(slot, session, &id, screens, size())
            .unwrap();
        (session, sink)
    }

    /// The stream can end before the record shows it: after the session was
    /// made and before its id is known, or after the id and before the
    /// attach registered it. Either way the row is not left attached to a
    /// stream that is gone, and its slot is free.
    #[tokio::test]
    async fn a_stream_that_ends_before_it_is_registered_does_not_leave_the_row_attached() {
        for id_first in [false, true] {
            let world = world();
            let web = host("web");
            let screens = Screens::default();
            let key = world.agents.start(request(&web)).await.unwrap();
            let session = open(&world);
            let (sink, id) = world.agents.sink(Quiet);
            let slot = world.agents.reserve(&key).unwrap();
            if id_first {
                id.set(session).unwrap();
            }
            sink.send_exit(Some(0));
            if !id_first {
                id.set(session).unwrap();
            }
            let started = world
                .agents
                .stream_started(slot, session, &id, &screens, size());
            assert!(
                matches!(started, Err(AgentError::NotFound)),
                "{id_first}: {started:?}"
            );
            let shown = row(&world.agents, &key);
            assert_eq!(shown.attached, None, "{id_first}");
            assert!(shown.state.is_stale(), "{id_first}");
            // The cap's count did not keep it: the whole cap can be attached.
            assert!(screens.watched.lock().unwrap().is_empty());
            let (again, _sink) = attach_through(&world, &key, &screens, Quiet);
            assert_eq!(row(&world.agents, &key).attached, Some(again));
        }
    }

    /// `Pump::deliver` ends a session whose view refuses output without any
    /// word to the sink, so a refused output is the end.
    #[tokio::test]
    async fn an_output_the_view_refuses_detaches_the_row() {
        let world = world();
        let web = host("web");
        let screens = Screens::default();
        let key = world.agents.start(request(&web)).await.unwrap();
        let (session, sink) = attach_through(&world, &key, &screens, Closed);
        assert_eq!(row(&world.agents, &key).attached, Some(session));
        assert!(sink.send_output(vec![b'x']).is_err());
        let shown = row(&world.agents, &key);
        assert_eq!(shown.attached, None);
        assert!(shown.state.is_stale());
    }

    /// A lost connection ends the current stream the same way.
    #[tokio::test]
    async fn a_lost_stream_detaches_the_row_and_marks_it_stale() {
        let world = world();
        let web = host("web");
        let screens = Screens::default();
        let key = world.agents.start(request(&web)).await.unwrap();
        let (session, sink) = attach_through(&world, &key, &screens, Quiet);
        assert_eq!(row(&world.agents, &key).attached, Some(session));
        sink.send_lost();
        let shown = row(&world.agents, &key);
        assert_eq!(shown.attached, None);
        assert!(shown.state.is_stale());
    }

    /// The record shows one stream. Attaching the same session again ends
    /// the one before it, so a client that attaches over and over keeps one
    /// real stream and not as many as it likes.
    #[tokio::test]
    async fn attaching_the_same_key_again_closes_the_stream_before_it() {
        let world = world();
        let web = host("web");
        let screens = Screens::default();
        let key = world.agents.start(request(&web)).await.unwrap();
        let (first, first_sink) = attach_through(&world, &key, &screens, Quiet);
        assert!(world.sessions.meta(first).is_ok());
        let mut last = first;
        for _ in 0..10 {
            let (next, _sink) = attach_through(&world, &key, &screens, Quiet);
            assert!(
                world.sessions.meta(last).is_err(),
                "the one before is closed"
            );
            last = next;
        }
        assert_eq!(world.sessions.open_count(), 1);
        assert_eq!(row(&world.agents, &key).attached, Some(last));
        // The first stream's late end does not detach the current one.
        first_sink.send_lost();
        assert_eq!(row(&world.agents, &key).attached, Some(last));
        // One stream is counted, so every other key can still attach.
        let mut others = Vec::new();
        for _ in 0..(MAX_ATTACHED - 1) {
            others.push(world.agents.start(request(&web)).await.unwrap());
        }
        for other in &others {
            assert!(world.agents.reserve(other).is_ok());
        }
    }

    /// Attaching the stream the record already shows closes nothing.
    #[tokio::test]
    async fn attaching_the_stream_the_row_already_shows_does_not_close_it() {
        let world = world();
        let web = host("web");
        let screens = Screens::default();
        let key = world.agents.start(request(&web)).await.unwrap();
        let (session, _sink) = attach_through(&world, &key, &screens, Quiet);
        let slot = world.agents.reserve(&key).unwrap();
        world
            .agents
            .stream_started(slot, session, &StreamHandle::default(), &screens, size())
            .unwrap();
        assert!(world.sessions.meta(session).is_ok());
        assert_eq!(row(&world.agents, &key).attached, Some(session));
    }

    /// One thing that can happen to a record's streams and its host's link.
    #[derive(Debug, Clone, Copy)]
    enum Step {
        Attach(usize),
        End(usize),
        Report(usize),
        Gap(usize),
        Lost,
        Regained,
    }

    /// The streams a record can have, by the id each is attached as.
    const A: usize = 0;
    const B: usize = 1;
    const IDS: [u64; 2] = [10, 11];

    /// What the record must show after each step, from the steps alone:
    ///
    /// - it shows the stream last attached, until that one ends;
    /// - a stream's end detaches and stales the record only when that stream
    ///   is the one shown, so an old stream's end after a replacement or a
    ///   second end changes nothing;
    /// - a link loss stales it;
    /// - stale ends only by a report of the stream shown while the link is
    ///   up, and a report of any other stream, or while the link is down,
    ///   changes nothing at all.
    #[derive(Debug, Default)]
    struct Model {
        shown: Option<usize>,
        registered: [bool; 2],
        stale: bool,
        lost: bool,
    }

    impl Model {
        /// Whether `step` can be taken now: a stream is attached once.
        fn allows(&self, step: Step) -> bool {
            !matches!(step, Step::Attach(n) if self.registered[n])
        }

        fn take(&mut self, step: Step) {
            match step {
                Step::Attach(n) => {
                    self.registered[n] = true;
                    self.shown = Some(n);
                }
                Step::End(n) => {
                    if self.shown == Some(n) {
                        self.shown = None;
                        self.stale = true;
                    }
                }
                Step::Report(n) => {
                    if self.shown == Some(n) && !self.lost {
                        self.stale = false;
                    }
                }
                Step::Gap(n) => {
                    if self.shown == Some(n) && !self.lost {
                        self.stale = true;
                    }
                }
                Step::Lost => {
                    self.lost = true;
                    self.stale = true;
                }
                Step::Regained => self.lost = false,
            }
        }
    }

    fn screen(seq: &mut u64) -> PaneSignal {
        *seq += 1;
        PaneSignal::Evidence {
            evidence: Evidence::Screen(
                Stamp {
                    seq: *seq,
                    at: HostTime(*seq),
                },
                ScreenReport::Working,
            ),
            rule: None,
        }
    }

    /// Runs `steps` against the real use case and the model, and compares
    /// them after each.
    async fn check_order(steps: &[Step]) {
        let world = world();
        let web = host("web");
        let key = world.agents.start(request(&web)).await.unwrap();
        let mut model = Model::default();
        let mut seq = 0;
        for &step in steps {
            if !model.allows(step) {
                continue;
            }
            match step {
                Step::Attach(n) => {
                    let slot = world.agents.reserve(&key).unwrap();
                    world.agents.attach(slot, SessionId::new(IDS[n])).unwrap();
                }
                Step::End(n) => world.agents.stream_ended(SessionId::new(IDS[n])),
                Step::Report(n) => {
                    let _ = world.agents.pane(SessionId::new(IDS[n]), &screen(&mut seq));
                }
                Step::Gap(n) => {
                    let _ = world.agents.pane(SessionId::new(IDS[n]), &PaneSignal::Gap);
                }
                Step::Lost => world.agents.link_lost(&web),
                Step::Regained => world.agents.link_regained(&web),
            }
            model.take(step);
            let shown = row(&world.agents, &key);
            assert_eq!(
                shown.attached,
                model.shown.map(|n| SessionId::new(IDS[n])),
                "{steps:?} at {step:?}"
            );
            assert_eq!(shown.state.is_stale(), model.stale, "{steps:?} at {step:?}");
        }
    }

    fn every_step() -> Vec<Step> {
        let mut all = Vec::new();
        for n in [A, B] {
            all.extend([Step::Attach(n), Step::End(n), Step::Report(n), Step::Gap(n)]);
        }
        all.extend([Step::Lost, Step::Regained]);
        all
    }

    /// Every order of four steps, then 3 000 seeded orders of twelve.
    #[tokio::test]
    async fn no_order_of_attaches_ends_reports_and_link_changes_lets_an_old_stream_speak_for_the_record()
     {
        let steps = every_step();
        for n in 0..steps.len().pow(4) {
            let mut rest = n;
            let mut order = Vec::with_capacity(4);
            for _ in 0..4 {
                order.push(steps[rest % steps.len()]);
                rest /= steps.len();
            }
            check_order(&order).await;
        }
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        for _ in 0..3000 {
            let mut order = Vec::with_capacity(12);
            for _ in 0..12 {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                order.push(steps[usize::try_from(state % steps.len() as u64).unwrap()]);
            }
            check_order(&order).await;
        }
    }

    /// The named interleavings, spelled out.
    #[tokio::test]
    async fn the_orders_the_review_names_hold() {
        use Step::{Attach, End, Gap, Lost, Regained, Report};
        for order in [
            // A replaced by B, then A ends: the live B stays attached.
            [Attach(A), Attach(B), End(A)].as_slice(),
            // A late report from A after B replaced it changes nothing.
            &[Attach(A), Attach(B), End(B), Report(A)],
            // A's report queued, then A detaches: it cannot clear the stale.
            &[Attach(A), End(A), Report(A)],
            // The link is lost, then the shown stream reports: stays stale.
            &[Attach(A), Lost, Report(A)],
            // Lost, regained, then the stream reports: stale ends.
            &[Attach(A), Lost, Regained, Report(A)],
            // A gap of an old stream does not stale the new one.
            &[Attach(A), Attach(B), Report(B), Gap(A)],
            // An exit crossing a replacement, with the link lost between.
            &[Attach(A), Lost, Attach(B), End(A), Regained, Report(B)],
        ] {
            check_order(order).await;
        }
    }

    #[tokio::test]
    async fn the_cap_holds_for_streams_started_through_the_lifecycle() {
        let world = world();
        let web = host("web");
        let screens = Screens::default();
        let mut keys = Vec::new();
        for _ in 0..=MAX_ATTACHED {
            keys.push(world.agents.start(request(&web)).await.unwrap());
        }
        for key in &keys[..MAX_ATTACHED] {
            let session = open(&world);
            let slot = world.agents.reserve(key).unwrap();
            world
                .agents
                .stream_started(slot, session, &StreamHandle::default(), &screens, size())
                .unwrap();
        }
        assert!(matches!(
            world.agents.reserve(&keys[MAX_ATTACHED]),
            Err(AgentError::Cap)
        ));
    }
}

/// A row made after the loss was processed, and before the watcher saw the
/// link back, is stale: the watcher's loss and the insert are ordered by the
/// one lock.
#[tokio::test]
async fn a_row_made_while_the_link_is_down_is_stale_and_one_made_after_it_returns_is_fresh() {
    let world = world();
    let web = host("web");
    let first = world.agents.start(request(&web)).await.unwrap();
    world.agents.link_lost(&web);
    let second = world.agents.start(request(&web)).await.unwrap();
    assert!(row(&world.agents, &first).state.is_stale());
    assert!(row(&world.agents, &second).state.is_stale());
    world.agents.link_regained(&web);
    let third = world.agents.start(request(&web)).await.unwrap();
    assert!(!row(&world.agents, &third).state.is_stale());
    assert!(row(&world.agents, &second).state.is_stale());
}

/// What a hook wrote between the runtime's start (the reader already watches
/// the key) and the record being made is kept and applied at the record's
/// creation, in order, under the insert's lock (the invariant of
/// [`AgentSessions::journal`]).
mod pending {
    use super::*;

    const PERMISSION: HookReport = HookReport::NeedsInput(Some(InputKind::Permission));

    fn held_lines(world: &World, on: &HostRef) -> usize {
        world.agents.book().held.get(on).map_or(0, |held| {
            held.launches.values().map(|l| l.items.len()).sum()
        })
    }

    fn held_launches(world: &World, on: &HostRef) -> usize {
        world
            .agents
            .book()
            .held
            .get(on)
            .map_or(0, |held| held.launches.len())
    }

    #[tokio::test]
    async fn a_permission_event_before_the_row_exists_shows_on_the_row_and_the_gate_refuses() {
        let world = world();
        let web = host("web");
        world.agents.set_tracking(&web, HOOKS);
        // The hook of the launch the runtime is about to answer for (token 1)
        // wrote before the record was made.
        world.agents.journal(&web, hook(1, 1, HookReport::Working));
        world.agents.journal(&web, hook(1, 2, PERMISSION));
        assert_eq!(world.agents.rows().len(), 0);
        assert_eq!(held_lines(&world, &web), 2);

        let (_stream, _keep) = open_gate_stream(&world, true);
        let key = world.agents.start(request(&web)).await.unwrap();

        let shown = row(&world.agents, &key);
        assert_eq!(shown.state.activity(), Activity::NeedsInput);
        assert_eq!(shown.state.input_kind(), Some(InputKind::Permission));
        // What was kept is gone: it was applied once.
        assert_eq!(held_lines(&world, &web), 0);
        attach(&world.agents, &key, 1);
        let gated = world.agents.gate(&[SessionId::new(1)]);
        assert_eq!(gated.skipped.len(), 1);
        assert_eq!(gated.skipped[0].refusal, Refusal::NeedsInput);
    }

    /// A restart between two lines is applied between them: the second line
    /// carries a number the bound refuses unless the restart came first.
    #[tokio::test]
    async fn the_kept_items_are_applied_in_the_order_they_came() {
        let world = world();
        let web = host("web");
        world.agents.set_tracking(&web, HOOKS);
        world.agents.journal(&web, hook(1, 1, HookReport::Working));
        world
            .agents
            .journal(&web, JournalItem::Restarted { restart: 1 });
        world.agents.journal(&web, hook(1, 5001, PERMISSION));

        let key = world.agents.start(request(&web)).await.unwrap();

        assert_eq!(
            row(&world.agents, &key).state.activity(),
            Activity::NeedsInput
        );
    }

    /// A start that fills a bare row (the session was listed before the start
    /// answered) takes the kept lines as a new record does.
    #[tokio::test]
    async fn a_start_that_fills_a_bare_row_takes_the_kept_lines() {
        let world = world();
        let web = host("web");
        world.agents.set_tracking(&web, HOOKS);
        let bare = key_on(&web, 1);
        world
            .agents
            .discovered(bare.clone(), None, None, None)
            .unwrap();
        world.agents.journal(&web, hook(1, 1, PERMISSION));

        let key = world.agents.start(request(&web)).await.unwrap();

        assert_eq!(key, bare);
        assert_eq!(
            row(&world.agents, &key).state.activity(),
            Activity::NeedsInput
        );
        assert_eq!(held_lines(&world, &web), 0);
    }

    /// A restart that came while no record or kept line existed for the launch:
    /// the decoder takes the launch's first line after it at any number, and
    /// the record made later must take it too.
    #[tokio::test]
    async fn a_record_made_after_a_restart_takes_its_first_line_at_any_number() {
        let world = world();
        let web = host("web");
        world.agents.set_tracking(&web, HOOKS);
        world
            .agents
            .journal(&web, JournalItem::Restarted { restart: 1 });
        let key = world.agents.start(request(&web)).await.unwrap();
        world.agents.journal(&web, hook(1, 5001, PERMISSION));
        assert_eq!(
            row(&world.agents, &key).state.activity(),
            Activity::NeedsInput
        );
        // The baseline is taken once: a second jump is refused.
        world
            .agents
            .journal(&web, hook(1, 20_000, HookReport::Idle));
        assert_eq!(
            row(&world.agents, &key).state.activity(),
            Activity::NeedsInput
        );
    }

    #[tokio::test]
    async fn a_gap_kept_for_a_launch_marks_the_row_until_its_next_line() {
        let world = world();
        let web = host("web");
        world.agents.set_tracking(&web, HOOKS);
        world.agents.journal(&web, hook(1, 1, HookReport::Working));
        world.agents.journal(
            &web,
            JournalItem::Gap {
                agent: token(1),
                last: 1,
                next: 4,
            },
        );

        let key = world.agents.start(request(&web)).await.unwrap();

        assert!(row(&world.agents, &key).state.is_stale());
        world.agents.journal(&web, hook(1, 4, PERMISSION));
        assert!(!row(&world.agents, &key).state.is_stale());
    }

    #[tokio::test]
    async fn two_launches_interleaved_each_get_their_own_lines() {
        let world = world();
        let web = host("web");
        world.agents.set_tracking(&web, HOOKS);
        for n in 1..=2 {
            world.agents.journal(&web, hook(n, 1, HookReport::Working));
        }
        world.agents.journal(&web, hook(2, 2, PERMISSION));
        world.agents.journal(&web, hook(1, 2, HookReport::Idle));

        let first = world.agents.start(request(&web)).await.unwrap();
        // The first is made; the second's lines stay for its own record.
        assert_eq!(held_launches(&world, &web), 1);
        let second = world.agents.start(request(&web)).await.unwrap();

        assert_eq!(row(&world.agents, &first).state.activity(), Activity::Idle);
        assert_eq!(
            row(&world.agents, &second).state.activity(),
            Activity::NeedsInput
        );
        assert_eq!(held_launches(&world, &web), 0);
    }

    #[tokio::test]
    async fn a_launch_keeps_at_most_the_cap_and_the_newest_lines_apply() {
        let world = world();
        let web = host("web");
        world.agents.set_tracking(&web, HOOKS);
        let total = HELD_LINES as u64 + 36;
        for seq in 1..=total {
            let report = if seq == total {
                PERMISSION
            } else {
                HookReport::Working
            };
            world.agents.journal(&web, hook(1, seq, report));
        }
        assert_eq!(held_lines(&world, &web), HELD_LINES);
        assert_eq!(world.agents.held_dropped(), 36);

        let key = world.agents.start(request(&web)).await.unwrap();

        // The newest lines were applied: the prompt shows. The lines dropped
        // came before them, and they end the gap the drop marks.
        let shown = row(&world.agents, &key);
        assert_eq!(shown.state.activity(), Activity::NeedsInput);
        assert_eq!(held_lines(&world, &web), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_host_keeps_at_most_the_launch_cap_and_drops_the_one_held_longest() {
        let world = world();
        let web = host("web");
        world.agents.set_tracking(&web, HOOKS);
        for n in 1..=u8::try_from(HELD_LAUNCHES).unwrap() + 1 {
            world.agents.journal(&web, hook(n, 1, HookReport::Working));
            tokio::time::advance(Duration::from_millis(1)).await;
        }
        assert_eq!(held_launches(&world, &web), HELD_LAUNCHES);
        assert_eq!(world.agents.held_dropped(), 1);

        // Launch 1 was held longest: its record gets nothing, and says so.
        let first = world.agents.start(request(&web)).await.unwrap();
        assert!(row(&world.agents, &first).state.is_stale());
        // Launch 2 kept its line.
        let second = world.agents.start(request(&web)).await.unwrap();
        assert_eq!(
            row(&world.agents, &second).state.activity(),
            Activity::Working
        );
        assert!(!row(&world.agents, &second).state.is_stale());
    }

    #[tokio::test(start_paused = true)]
    async fn a_launch_older_than_the_age_is_dropped_and_its_row_shows_the_gap() {
        let world = world();
        let web = host("web");
        world.agents.set_tracking(&web, HOOKS);
        world.agents.journal(&web, hook(1, 1, PERMISSION));
        tokio::time::advance(HELD_FOR.checked_sub(Duration::from_secs(1)).unwrap()).await;
        // Within the age the line is still kept, and a new line of another
        // launch does not age it.
        world.agents.journal(&web, hook(9, 1, HookReport::Working));
        assert_eq!(held_launches(&world, &web), 2);
        tokio::time::advance(Duration::from_secs(2)).await;
        // A line of any launch of the host sweeps the expired.
        world.agents.journal(&web, hook(9, 2, HookReport::Working));
        assert_eq!(held_launches(&world, &web), 1);
        assert_eq!(world.agents.held_dropped(), 1);

        let key = world.agents.start(request(&web)).await.unwrap();

        let shown = row(&world.agents, &key);
        assert_ne!(shown.state.activity(), Activity::NeedsInput);
        assert!(shown.state.is_stale());
    }

    #[tokio::test(start_paused = true)]
    async fn a_launch_that_aged_out_before_the_sweep_is_dropped_at_its_record() {
        let world = world();
        let web = host("web");
        world.agents.set_tracking(&web, HOOKS);
        world.agents.journal(&web, hook(1, 1, PERMISSION));
        tokio::time::advance(HELD_FOR + Duration::from_secs(1)).await;

        let key = world.agents.start(request(&web)).await.unwrap();

        assert_ne!(
            row(&world.agents, &key).state.activity(),
            Activity::NeedsInput
        );
        assert_eq!(world.agents.held_dropped(), 1);
        assert_eq!(held_launches(&world, &web), 0);
    }

    /// 10 000 lines over 100 launches: the store holds at most
    /// `HELD_LAUNCHES * HELD_LINES` items, and every item it does not hold is
    /// counted.
    #[tokio::test(start_paused = true)]
    async fn memory_is_bounded_whatever_the_reader_passes() {
        let world = world();
        let web = host("web");
        let mut sent = 0_u64;
        for round in 0..100_u64 {
            for n in 1..=100_u8 {
                world
                    .agents
                    .journal(&web, hook(n, round + 1, HookReport::Working));
                sent += 1;
            }
            tokio::time::advance(Duration::from_millis(1)).await;
            assert!(held_launches(&world, &web) <= HELD_LAUNCHES);
            assert!(held_lines(&world, &web) <= HELD_LAUNCHES * HELD_LINES);
        }
        assert_eq!(
            world.agents.held_dropped() + held_lines(&world, &web) as u64,
            sent
        );
        let dropped = world.agents.book().held.get(&web).unwrap().dropped.len();
        assert!(dropped <= HELD_LAUNCHES);
    }

    #[tokio::test]
    async fn a_line_kept_for_one_host_does_not_reach_a_record_of_another() {
        let world = world();
        let (web, db) = (host("web"), host("db"));
        world.agents.set_tracking(&web, HOOKS);
        world.agents.journal(&db, hook(1, 1, PERMISSION));

        let key = world.agents.start(request(&web)).await.unwrap();

        assert_ne!(
            row(&world.agents, &key).state.activity(),
            Activity::NeedsInput
        );
        assert_eq!(held_lines(&world, &db), 1);
    }

    #[tokio::test]
    async fn a_record_made_while_the_link_is_down_takes_the_lines_and_stays_stale() {
        let world = world();
        let web = host("web");
        world.agents.set_tracking(&web, HOOKS);
        world.agents.link_lost(&web);
        world.agents.journal(&web, hook(1, 1, PERMISSION));

        let key = world.agents.start(request(&web)).await.unwrap();

        let shown = row(&world.agents, &key);
        assert_eq!(shown.state.activity(), Activity::NeedsInput);
        assert!(shown.state.is_stale());
        // The link is back and the next line makes the row fresh.
        world.agents.link_regained(&web);
        world.agents.journal(&web, hook(1, 2, HookReport::Working));
        assert!(!row(&world.agents, &key).state.is_stale());
    }

    /// A stream that ended may have missed lines: a launch that has items kept
    /// and is made after it shows the gap.
    #[tokio::test]
    async fn a_stream_that_ended_marks_what_was_kept() {
        let world = world();
        let web = host("web");
        world.agents.set_tracking(&web, HOOKS);
        let (to, feed) = mpsc::channel(8);
        let follower = world.agents.follow_journal(web.clone(), feed);
        to.send(hook(1, 1, HookReport::Working)).await.unwrap();
        drop(to);
        follower.await.unwrap();

        let key = world.agents.start(request(&web)).await.unwrap();

        assert!(row(&world.agents, &key).state.is_stale());
    }
}

/// The invariant of the journal, against a model: an evidence line that the
/// reader has consumed is applied to a record, or kept for a launch that will
/// get a record, and is never silently dropped. Lines, the start of the
/// launch's record, a lost and a regained link, the end of the stream and a
/// verified restart come in every order of five and in 3 000 seeded orders of
/// twelve, and after each step the row of the launch (once there is one) shows
/// the last line's activity and the staleness the model says.
mod invariant {
    use super::*;

    #[derive(Debug, Clone, Copy)]
    enum Step {
        Line,
        Make,
        Lost,
        Regained,
        End,
        Restart,
    }

    const STEPS: [Step; 6] = [
        Step::Line,
        Step::Make,
        Step::Lost,
        Step::Regained,
        Step::End,
        Step::Restart,
    ];

    #[derive(Clone, Copy)]
    enum Kept {
        Line,
        Break,
    }

    #[derive(Default)]
    #[expect(
        clippy::struct_excessive_bools,
        reason = "one flag per fact of the model, each read on its own"
    )]
    struct Model {
        made: bool,
        lost: bool,
        stale: bool,
        /// Lines passed so far, and the activity of the last: odd is Working.
        lines: u32,
        /// What is kept for the launch, until its record is made.
        kept: Vec<Kept>,
        /// A restart came and no line has since: that line carries a number far
        /// past the last, and is the baseline.
        jump: bool,
    }

    impl Model {
        fn activity(&self) -> Option<Activity> {
            let activity = if self.lines % 2 == 1 {
                Activity::Working
            } else {
                Activity::Idle
            };
            (self.lines > 0).then_some(activity)
        }
    }

    async fn run(order: &[Step]) {
        let world = world();
        let web = host("web");
        world.agents.set_tracking(&web, HOOKS);
        let mut model = Model::default();
        let mut seq = 0_u64;
        let mut restarts = 0_u64;
        let mut key = None;
        for &step in order {
            match step {
                Step::Make if model.made => continue,
                Step::Line => {
                    model.lines += 1;
                    seq += if std::mem::take(&mut model.jump) {
                        5000
                    } else {
                        1
                    };
                    let report = if model.lines % 2 == 1 {
                        HookReport::Working
                    } else {
                        HookReport::Idle
                    };
                    world
                        .agents
                        .journal(&web, hook_after(1, seq, report, restarts));
                    if model.made {
                        model.stale = model.lost;
                    } else {
                        model.kept.push(Kept::Line);
                    }
                }
                Step::Make => {
                    key = Some(world.agents.start(request(&web)).await.unwrap());
                    model.made = true;
                    model.stale = false;
                    for kept in std::mem::take(&mut model.kept) {
                        model.stale = matches!(kept, Kept::Break);
                    }
                    model.stale |= model.lost;
                }
                Step::Lost => {
                    world.agents.link_lost(&web);
                    model.lost = true;
                    model.stale |= model.made;
                }
                Step::Regained => {
                    world.agents.link_regained(&web);
                    model.lost = false;
                }
                Step::End => {
                    let (to, feed) = mpsc::channel(1);
                    let follower = world.agents.follow_journal(web.clone(), feed);
                    drop(to);
                    follower.await.unwrap();
                    if model.made {
                        model.stale = true;
                    } else if !model.kept.is_empty() {
                        model.kept.push(Kept::Break);
                    }
                }
                Step::Restart => {
                    restarts += 1;
                    world
                        .agents
                        .journal(&web, JournalItem::Restarted { restart: restarts });
                    model.jump = true;
                    if model.made {
                        model.stale = true;
                    } else if !model.kept.is_empty() {
                        model.kept.push(Kept::Break);
                    }
                }
            }
            if let Some(key) = &key {
                let shown = row(&world.agents, key);
                if let Some(activity) = model.activity() {
                    assert_eq!(shown.state.activity(), activity, "{order:?} at {step:?}");
                }
                assert_eq!(shown.state.is_stale(), model.stale, "{order:?} at {step:?}");
            } else {
                assert_eq!(world.agents.rows().len(), 0);
            }
        }
        // Nothing is left behind once the record is there.
        if model.made {
            assert!(world.agents.book().held.is_empty(), "{order:?}");
        }
    }

    #[tokio::test]
    async fn no_order_of_lines_the_record_the_link_and_the_stream_drops_a_consumed_line() {
        for n in 0..STEPS.len().pow(5) {
            let mut rest = n;
            let mut order = Vec::with_capacity(5);
            for _ in 0..5 {
                order.push(STEPS[rest % STEPS.len()]);
                rest /= STEPS.len();
            }
            run(&order).await;
        }
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        for _ in 0..3000 {
            let mut order = Vec::with_capacity(12);
            for _ in 0..12 {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                order.push(STEPS[usize::try_from(state % STEPS.len() as u64).unwrap()]);
            }
            run(&order).await;
        }
    }
}

/// The tap an enrolment waits on: it keeps what the pump hands it, in order and
/// within a cap, and gives it to the model's tap in order, or drops it.
mod held_tap {
    use std::sync::Mutex as StdMutex;

    use super::*;
    use crate::ports::OutputTap;

    #[derive(Default)]
    struct Model {
        heard: StdMutex<Vec<u8>>,
        sizes: StdMutex<Vec<TerminalSize>>,
    }

    impl OutputTap for Model {
        fn output(&self, bytes: &[u8]) {
            self.heard.lock().unwrap().extend_from_slice(bytes);
        }
        fn resize(&self, size: TerminalSize) {
            self.sizes.lock().unwrap().push(size);
        }
        fn end(&self) {}
    }

    #[test]
    fn what_is_kept_goes_to_the_model_in_order_and_what_follows_goes_after_it() {
        let held = HeldTap::new();
        held.output(b"capture ");
        held.resize(TerminalSize::new(90, 20).unwrap());
        held.output(b"screen ");
        let model = Arc::new(Model::default());
        let tap: Arc<dyn OutputTap> = Arc::clone(&model) as Arc<dyn OutputTap>;
        held.release(&tap);
        held.output(b"live");
        assert_eq!(*model.heard.lock().unwrap(), b"capture screen live");
        assert_eq!(model.sizes.lock().unwrap().len(), 1);
        assert_eq!(held.kept(), 0);
    }

    #[test]
    fn what_is_kept_is_bounded_and_the_newest_stays() {
        let held = HeldTap::new();
        let chunk = vec![b'x'; HELD_TAP_BYTES / 4 + 1];
        for n in 0..10_u8 {
            let mut one = chunk.clone();
            one[0] = n;
            held.output(&one);
            assert!(held.kept() <= HELD_TAP_BYTES);
        }
        // One chunk larger than the cap keeps its end.
        let mut big = vec![b'y'; HELD_TAP_BYTES * 3];
        *big.last_mut().unwrap() = b'!';
        held.output(&big);
        assert!(held.kept() <= HELD_TAP_BYTES);
        let model = Arc::new(Model::default());
        let tap: Arc<dyn OutputTap> = Arc::clone(&model) as Arc<dyn OutputTap>;
        held.release(&tap);
        let heard = model.heard.lock().unwrap();
        assert!(heard.len() <= HELD_TAP_BYTES);
        assert_eq!(heard.last(), Some(&b'!'));
    }

    #[test]
    fn what_is_discarded_is_gone_and_nothing_more_is_kept() {
        let held = HeldTap::new();
        held.output(b"screen");
        held.discard();
        assert_eq!(held.kept(), 0);
        held.output(b"later");
        assert_eq!(held.kept(), 0);
    }
}

/// A Start whose create reply was lost: the restart discovery made the row from the
/// session's marker and its pane's tag (it has the launch key and no CLI), and the
/// same Start is retried and finds the session. The row is enriched, not refused
/// and not replaced.
mod discovered_then_started {
    use super::*;

    #[tokio::test]
    async fn the_start_that_finds_the_same_launch_enriches_the_row_and_keeps_its_stream_and_status()
    {
        let world = world();
        let web = host("web");
        world.agents.set_tracking(&web, HOOKS);
        // The first start of the fake runtime makes session $1 with launch key 1.
        let key = key_on(&web, 1);
        world
            .agents
            .discovered(key.clone(), Some(token(1)), None, None)
            .unwrap();
        attach(&world.agents, &key, 7);
        world.agents.journal(&web, hook(1, 1, HookReport::Working));
        let before = row(&world.agents, &key);
        assert_eq!(before.cli, None);
        assert_eq!(before.state.activity(), Activity::Working);

        let started = world.agents.start(request(&web)).await.unwrap();

        assert_eq!(started, key);
        let after = row(&world.agents, &key);
        assert_eq!(after.cli, Some(AgentCli::ClaudeCode));
        assert_eq!(after.project, Some(project()));
        assert!(after.conversation.is_some());
        assert_eq!(after.attached, Some(SessionId::new(7)), "its stream stays");
        assert_eq!(after.state.activity(), Activity::Working, "and its status");
        assert_eq!(world.agents.rows().len(), 1);
    }

    #[tokio::test]
    async fn a_row_with_another_launch_key_is_still_a_duplicate() {
        let world = world();
        let web = host("web");
        let key = key_on(&web, 1);
        world
            .agents
            .discovered(key.clone(), Some(token(9)), None, None)
            .unwrap();
        let refused = world.agents.start(request(&web)).await;
        assert!(matches!(refused, Err(AgentError::Duplicate)), "{refused:?}");
        let after = row(&world.agents, &key);
        assert_eq!(after.cli, None, "the other launch's row is left alone");
        assert_eq!(world.agents.rows().len(), 1);
    }
}

/// The loss that something marked (a restore did, before it left the host's loss to the watcher), when the link is back
/// before the link watcher has run its first pass: the watcher sets the host's
/// state from the link as it is, so the loss ends and the next hook line makes
/// the row fresh.
mod restore_and_link {
    use super::*;

    /// A restore marks the row it made while the link is down, and nothing else:
    /// the host's own loss is the watcher's, so a row made after it is fresh and
    /// the order of a read and a pass of the watcher cannot leave a loss behind.
    #[test]
    fn marking_one_row_stale_leaves_the_hosts_loss_to_the_watcher() {
        let world = world();
        let web = host("web");
        let (first, second) = (key_on(&web, 1), key_on(&web, 2));
        world
            .agents
            .restored(first.clone(), token(1), launch_pane(10), None)
            .unwrap();
        world.agents.mark_stale(&first);
        assert!(row(&world.agents, &first).state.is_stale());
        world
            .agents
            .restored(second.clone(), token(2), launch_pane(20), None)
            .unwrap();
        assert!(
            !row(&world.agents, &second).state.is_stale(),
            "the host is not marked lost by it"
        );
    }

    #[tokio::test]
    async fn a_loss_the_restore_marks_is_ended_when_the_link_is_back_before_the_watcher_runs() {
        use crate::host_links::{IncompleteState, LinkStatus};
        let world = world();
        let web = host("web");
        let id = HostId::parse("web").unwrap();
        let (tx, rx) = watch::channel(LinkStatus::Reconnecting {
            attempt: 1,
            retry_at_ms: 0,
            reason: "the link stopped answering".into(),
            class: tauminus_domain::ConnectionErrorClass::Timeout,
        });
        // watch_host registers the watcher; its first poll has not happened.
        let watcher = world.agents.watch_link(id, rx);
        // restore: the row, then the explicit loss it reads from the status.
        let key = key_on(&web, 1);
        world
            .agents
            .restored(key.clone(), token(1), launch_pane(10), None)
            .unwrap();
        world.agents.link_lost(&web);
        assert!(row(&world.agents, &key).state.is_stale());
        // The link is back before the watcher ever ran.
        tx.send_replace(LinkStatus::StateUnavailable(IncompleteState {
            reason: "state is being read".into(),
            tmux: None,
        }));
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        // Evidence after the link is back: the next line makes the row fresh.
        world.agents.journal(&web, hook(1, 1, HookReport::Working));
        assert_eq!(row(&world.agents, &key).state.activity(), Activity::Working);
        assert!(
            !row(&world.agents, &key).state.is_stale(),
            "the link is up and a hook line arrived: the row must be fresh"
        );
        watcher.abort();
    }
}

/// The retained history of a key (what the journal reader kept before the key was
/// watched) goes to the use case first, and every live line of the key after it:
/// the row, when it is made, takes them as one list in arrival order. A restart
/// marker in the history must not reset the baseline after a newer line was
/// applied, and the restart item the follower delivers (it is host wide, and
/// comes whenever the follower gets to it) marks only the rows that no line
/// decoded after that restart has reached.
mod retained_then_live {
    use super::*;

    const PERMISSION: HookReport = HookReport::NeedsInput(Some(InputKind::Permission));

    /// A line decoded after `restart` restarts of the journal.
    fn evidence(seq: u64, report: HookReport, restart: u64) -> Replay {
        Replay::Evidence(
            Evidence::Hook(
                Stamp {
                    seq,
                    at: HostTime(seq),
                },
                report,
            ),
            restart,
        )
    }

    fn live(seq: u64, report: HookReport, restart: u64) -> JournalItem {
        JournalItem::Evidence {
            agent: token(1),
            evidence: Evidence::Hook(
                Stamp {
                    seq,
                    at: HostTime(seq),
                },
                report,
            ),
            position: Position {
                generation: 1,
                offset: seq,
            },
            restart,
        }
    }

    fn restarted(restart: u64) -> JournalItem {
        JournalItem::Restarted { restart }
    }

    /// The retained history, then the items that reach the use case before the row
    /// is made, then the row, then the items that reach it after: its activity and
    /// whether it is stale.
    fn row_after(
        retained: Vec<Replay>,
        before_row: Vec<JournalItem>,
        after_row: Vec<JournalItem>,
    ) -> (Activity, bool) {
        let world = world();
        let web = host("web");
        let key = key_on(&web, 1);
        world.agents.replay(&web, &token(1), retained);
        for item in before_row {
            world.agents.journal(&web, item);
        }
        world
            .agents
            .restored(key.clone(), token(1), launch_pane(10), None)
            .unwrap();
        for item in after_row {
            world.agents.journal(&web, item);
        }
        let row = row(&world.agents, &key);
        (row.state.activity(), row.state.is_stale())
    }

    /// The case of the first review: [restart, older Working], and a permission
    /// request that comes while the restore is between taking the history and
    /// making the row.
    #[test]
    fn a_live_permission_after_a_retained_restart_and_an_older_working_line_wins() {
        let (activity, _) = row_after(
            vec![Replay::Restarted(1), evidence(5, HookReport::Working, 1)],
            vec![live(6, PERMISSION, 1)],
            Vec::new(),
        );
        assert_eq!(activity, Activity::NeedsInput);
    }

    #[test]
    fn the_newest_of_the_retained_and_the_live_lines_is_what_the_row_says() {
        // Two live lines: the newer one wins, whichever it says.
        let (activity, _) = row_after(
            vec![evidence(3000, HookReport::Working, 0), Replay::Restarted(1)],
            vec![live(2, PERMISSION, 1), live(3, HookReport::Working, 1)],
            Vec::new(),
        );
        assert_eq!(activity, Activity::Working);
        let (activity, _) = row_after(
            vec![evidence(3000, HookReport::Working, 0)],
            vec![
                live(3001, HookReport::Working, 0),
                live(3002, PERMISSION, 0),
            ],
            Vec::new(),
        );
        assert_eq!(activity, Activity::NeedsInput);
        // A restart that comes live while the row is not made yet: the line after
        // it is a baseline of its own, and it is newer than the history.
        let (activity, _) = row_after(
            vec![evidence(3000, HookReport::Working, 0)],
            vec![restarted(1), live(2, PERMISSION, 1)],
            Vec::new(),
        );
        assert_eq!(activity, Activity::NeedsInput);
        // Nothing retained: the live lines alone.
        let (activity, _) = row_after(Vec::new(), vec![live(1, PERMISSION, 0)], Vec::new());
        assert_eq!(activity, Activity::NeedsInput);
        // The history alone, with a restart in it that no line follows: the row
        // keeps what the line before it said, and says the break lost events.
        let (activity, stale) = row_after(
            vec![evidence(7, PERMISSION, 0), Replay::Restarted(1)],
            Vec::new(),
            Vec::new(),
        );
        assert_eq!((activity, stale), (Activity::NeedsInput, true));
    }

    /// The restart item the follower delivers after the row was made from history
    /// that holds a line decoded after that restart: the row is past it, and is not
    /// marked stale. B had no kept event before the restart, so its history has
    /// no marker: only the generation of its line says so.
    #[test]
    fn a_restart_delivered_after_the_row_has_a_line_that_followed_it_marks_nothing() {
        let (activity, stale) = row_after(
            vec![evidence(2, PERMISSION, 1)],
            Vec::new(),
            vec![restarted(1)],
        );
        assert_eq!((activity, stale), (Activity::NeedsInput, false));
        // With the marker in the history too (B had events before it).
        let (activity, stale) = row_after(
            vec![
                evidence(900, HookReport::Working, 0),
                Replay::Restarted(1),
                evidence(2, PERMISSION, 1),
            ],
            Vec::new(),
            vec![restarted(1)],
        );
        assert_eq!((activity, stale), (Activity::NeedsInput, false));
        // The restart was applied before the row was made: the row is not stale.
        let (activity, stale) = row_after(
            vec![evidence(2, PERMISSION, 1)],
            vec![restarted(1)],
            Vec::new(),
        );
        assert_eq!((activity, stale), (Activity::NeedsInput, false));
    }

    #[test]
    fn two_restarts_with_lines_between_are_each_ignored_once_the_row_is_past_them() {
        let history = vec![
            evidence(900, HookReport::Working, 0),
            Replay::Restarted(1),
            evidence(5, HookReport::Working, 1),
            Replay::Restarted(2),
            evidence(2, PERMISSION, 2),
        ];
        let (activity, stale) = row_after(history, Vec::new(), vec![restarted(1), restarted(2)]);
        assert_eq!((activity, stale), (Activity::NeedsInput, false));
        // Past the first, behind the second: the second marks it.
        let (activity, stale) = row_after(
            vec![evidence(5, HookReport::Working, 1)],
            Vec::new(),
            vec![restarted(1), restarted(2)],
        );
        assert_eq!((activity, stale), (Activity::Working, true));
    }

    /// A restart with no line for the row after it: the row's state is from before
    /// the break, so it goes stale, as it did.
    #[test]
    fn a_restart_no_line_of_the_row_followed_marks_it_stale() {
        let (activity, stale) = row_after(
            vec![evidence(7, PERMISSION, 0)],
            Vec::new(),
            vec![restarted(1)],
        );
        assert_eq!((activity, stale), (Activity::NeedsInput, true));
        let (_, stale) = row_after(Vec::new(), Vec::new(), vec![restarted(1)]);
        assert!(stale);
    }
}

/// Everything a follower delivers carries the follower's identity, and the use case
/// applies it only while that follower is the host's current one. A follower that a
/// newer one replaced (its reader aborted, the host removed and added again) and that
/// still drains what was buffered changes nothing.
mod follower_identity {
    use super::*;
    use crate::ports::JournalItem;

    const PERMISSION: HookReport = HookReport::NeedsInput(Some(InputKind::Permission));

    fn gap() -> JournalItem {
        JournalItem::Gap {
            agent: token(1),
            last: 3,
            next: 9,
        }
    }

    fn caught_up() -> JournalItem {
        JournalItem::CaughtUp {
            position: Position {
                generation: 1,
                offset: 100,
            },
        }
    }

    /// Waits, by the use case's own change stream, for the row to be what `wanted`
    /// says. The limit is only a guard.
    async fn until(agents: &AgentSessions, key: &SessionKey, wanted: impl Fn(&AgentRow) -> bool) {
        let mut list = agents.subscribe();
        loop {
            if agents
                .rows()
                .iter()
                .any(|row| &row.key == key && wanted(row))
            {
                return;
            }
            tokio::time::timeout(Duration::from_secs(20), list.next())
                .await
                .expect("the row never became what was waited for")
                .expect("the use case is gone");
        }
    }

    #[tokio::test]
    async fn an_old_follower_that_drains_after_a_new_one_applied_a_line_changes_nothing() {
        let world = world();
        let web = host("web");
        let key = key_on(&web, 1);
        world
            .agents
            .restored(key.clone(), token(1), launch_pane(10), None)
            .unwrap();
        // The only follower: what it delivers is applied.
        let (old_tx, old_rx) = mpsc::channel(16);
        let old = world.agents.follow_journal(web.clone(), old_rx);
        old_tx.send(hook(1, 1, HookReport::Working)).await.unwrap();
        until(&world.agents, &key, |row| {
            row.state.activity() == Activity::Working
        })
        .await;
        // A new follower replaces it and applies a permission request.
        let (new_tx, new_rx) = mpsc::channel(16);
        let new = world.agents.follow_journal(web.clone(), new_rx);
        new_tx.send(hook(1, 2, PERMISSION)).await.unwrap();
        until(&world.agents, &key, |row| {
            row.state.activity() == Activity::NeedsInput
        })
        .await;
        assert!(!row(&world.agents, &key).state.is_stale());
        // The old one still drains: a queued gap, a caught-up mark, a line, a
        // restart. It ends, and its end is no news either.
        for item in [
            gap(),
            caught_up(),
            hook(1, 3, HookReport::Working),
            JournalItem::Restarted { restart: 7 },
        ] {
            old_tx.send(item).await.unwrap();
        }
        drop(old_tx);
        old.await.unwrap();
        let shown = row(&world.agents, &key);
        assert_eq!(shown.state.activity(), Activity::NeedsInput);
        assert!(!shown.state.is_stale(), "a late gap marked the fresh row");
        assert!(
            shown.tracking.hooks,
            "the old follower's end changed nothing"
        );
        // The new one is still the current follower.
        new_tx.send(gap()).await.unwrap();
        until(&world.agents, &key, |row| row.state.is_stale()).await;
        drop(new_tx);
        new.await.unwrap();
    }

    #[tokio::test]
    async fn an_old_follower_makes_no_row_and_holds_nothing_for_a_launch_without_one() {
        let world = world();
        let web = host("web");
        let (old_tx, old_rx) = mpsc::channel(16);
        let old = world.agents.follow_journal(web.clone(), old_rx);
        let (new_tx, new_rx) = mpsc::channel(16);
        let new = world.agents.follow_journal(web.clone(), new_rx);
        // The host was removed and added again: no row of the old one is left, and
        // the old follower delivers a line of a launch nobody has a row for.
        old_tx.send(hook(2, 1, PERMISSION)).await.unwrap();
        old_tx.send(gap()).await.unwrap();
        drop(old_tx);
        old.await.unwrap();
        assert!(
            world.agents.book().held.is_empty(),
            "nothing is held for it"
        );
        // A row made afterwards starts from nothing, not from what the old one held.
        let key = key_on(&web, 2);
        world
            .agents
            .restored(key.clone(), token(2), launch_pane(20), None)
            .unwrap();
        let shown = row(&world.agents, &key);
        assert_eq!(shown.state.activity(), Activity::Unknown);
        assert!(!shown.state.is_stale());
        drop(new_tx);
        new.await.unwrap();
    }

    #[tokio::test]
    async fn two_followers_that_overlap_apply_only_the_current_ones_items() {
        let world = world();
        let web = host("web");
        let key = key_on(&web, 1);
        world
            .agents
            .restored(key.clone(), token(1), launch_pane(10), None)
            .unwrap();
        let (old_tx, old_rx) = mpsc::channel(16);
        let old = world.agents.follow_journal(web.clone(), old_rx);
        let (new_tx, new_rx) = mpsc::channel(16);
        let new = world.agents.follow_journal(web.clone(), new_rx);
        // Interleaved: each channel's items are in order, the two are not.
        old_tx.send(hook(1, 1, HookReport::Working)).await.unwrap();
        new_tx.send(hook(1, 2, PERMISSION)).await.unwrap();
        old_tx.send(gap()).await.unwrap();
        until(&world.agents, &key, |row| {
            row.state.activity() == Activity::NeedsInput
        })
        .await;
        old_tx.send(hook(1, 3, HookReport::Working)).await.unwrap();
        drop(old_tx);
        old.await.unwrap();
        let shown = row(&world.agents, &key);
        assert_eq!(shown.state.activity(), Activity::NeedsInput);
        assert!(!shown.state.is_stale());
        drop(new_tx);
        new.await.unwrap();
    }

    /// A poller that replaces another (its host was removed and added again) numbers
    /// its reports from the same source: the numbers the rows took from the old one
    /// do not make the new one's reports repeats.
    #[tokio::test]
    async fn a_process_poller_that_replaces_another_is_not_judged_by_the_old_ones_numbers() {
        let world = world();
        let web = host("web");
        let key = world.agents.start(request(&web)).await.unwrap();
        let check = Arc::new(FakeCheck::default());
        // The first poller reports the process running: report number one.
        let first = world
            .agents
            .follow_processes(web.clone(), Arc::clone(&check) as _, EVERY);
        until(&world.agents, &key, |row| row.tracking.process).await;
        first.abort();
        let _ = first.await;
        // The second starts from nothing (it has told nobody anything) and finds the
        // process ended: its report is number two, not number one again.
        check.answers.lock().unwrap().insert(
            key.clone(),
            ProcessVerdict::Ended {
                code: Some(0),
                signal: None,
            },
        );
        let second = world
            .agents
            .follow_processes(web.clone(), Arc::clone(&check) as _, EVERY);
        until(&world.agents, &key, |row| row.state.has_exited()).await;
        second.abort();
    }

    /// A link watcher that a removed and re-added host replaced sees its channel
    /// close after the new one marked the host lost: its end does not end the loss.
    #[tokio::test]
    async fn a_replaced_link_watcher_does_not_end_the_loss_the_new_one_marked() {
        use crate::host_links::LinkStatus;
        let world = world();
        let web = host("web");
        let id = HostId::parse("web").unwrap();
        let key = key_on(&web, 1);
        world
            .agents
            .restored(key.clone(), token(1), launch_pane(10), None)
            .unwrap();
        let (old_link, old_status) = watch::channel(LinkStatus::Idle);
        let old = world.agents.watch_link(id.clone(), old_status);
        let (_link, status) = watch::channel(LinkStatus::Reconnecting {
            attempt: 1,
            retry_at_ms: 0,
            reason: "the link stopped answering".into(),
            class: tauminus_domain::ConnectionErrorClass::Timeout,
        });
        let new = world.agents.watch_link(id, status);
        until(&world.agents, &key, |row| row.state.is_stale()).await;
        assert!(world.agents.book().lost.contains(&web));
        // The old watcher's channel closes: it ends, and the loss stands.
        drop(old_link);
        old.await.unwrap();
        assert!(world.agents.book().lost.contains(&web));
        new.abort();
    }

    /// A watcher that replaced another does not tell the runtime the host was
    /// removed, and the old watcher's end, which is not the current one's, does
    /// not either: what the restored host's own starts recorded before the
    /// replacement stays.
    #[tokio::test]
    async fn a_replaced_link_watcher_leaves_the_restored_hosts_starts_alone() {
        use crate::host_links::LinkStatus;
        let world = world();
        let web = host("web");
        let id = HostId::parse("web").unwrap();
        let (old_link, old_status) = watch::channel(LinkStatus::Idle);
        let old = world.agents.watch_link(id.clone(), old_status);
        // The restored host starts an agent before its link is registered again.
        world.agents.start(request(&web)).await.unwrap();
        let (_link, status) = watch::channel(LinkStatus::Idle);
        let new = world.agents.watch_link(id, status);
        drop(old_link);
        old.await.unwrap();
        assert!(
            world.runtime.removed.lock().unwrap().is_empty(),
            "the runtime was told the restored host was removed"
        );
        assert_eq!(world.agents.book().watchers.len(), 1);
        new.abort();
    }

    /// The channel of the current watcher closes (the host was removed and not
    /// restored): the runtime is told once, the loss is ended and the registration
    /// is gone.
    #[tokio::test]
    async fn the_end_of_the_current_link_watcher_tells_the_runtime_and_ends_the_loss() {
        use crate::host_links::LinkStatus;
        let world = world();
        let web = host("web");
        let id = HostId::parse("web").unwrap();
        let (link, status) = watch::channel(LinkStatus::Reconnecting {
            attempt: 1,
            retry_at_ms: 0,
            reason: "the link stopped answering".into(),
            class: tauminus_domain::ConnectionErrorClass::Timeout,
        });
        let key = key_on(&web, 1);
        world
            .agents
            .restored(key.clone(), token(1), launch_pane(10), None)
            .unwrap();
        let watcher = world.agents.watch_link(id, status);
        until(&world.agents, &key, |row| row.state.is_stale()).await;
        assert!(world.agents.book().lost.contains(&web));
        drop(link);
        watcher.await.unwrap();
        assert_eq!(
            *world.runtime.removed.lock().unwrap(),
            std::slice::from_ref(&web)
        );
        assert!(!world.agents.book().lost.contains(&web));
        assert!(world.agents.book().watchers.is_empty());
    }

    /// A watcher that is cancelled (before it ran, or later) takes its
    /// registration with it when it is the current one, and one that a newer
    /// watcher replaced takes nothing.
    #[tokio::test]
    async fn a_cancelled_link_watcher_ends_its_own_registration_only() {
        use crate::host_links::LinkStatus;
        let world = world();
        let id = HostId::parse("web").unwrap();
        let (_a, status_a) = watch::channel(LinkStatus::Idle);
        let never = world.agents.watch_link(id.clone(), status_a);
        never.abort();
        let _ = never.await;
        assert!(world.agents.book().watchers.is_empty());
        let (_b, status_b) = watch::channel(LinkStatus::Idle);
        let old = world.agents.watch_link(id.clone(), status_b);
        let (_c, status_c) = watch::channel(LinkStatus::Idle);
        let new = world.agents.watch_link(id, status_c);
        old.abort();
        let _ = old.await;
        assert_eq!(
            world.agents.book().watchers.len(),
            1,
            "the new one's is gone"
        );
        new.abort();
        let _ = new.await;
        assert!(world.agents.book().watchers.is_empty());
    }

    /// The host is removed while its verified reader waits for data: the reader's
    /// task is aborted, and the follower's end runs all the same. The row stays
    /// listed, hooks are not tracked, and it is stale; a row made for the host
    /// afterwards, with no helper, does not say hooks are read.
    #[tokio::test]
    async fn aborting_a_waiting_follower_ends_it_all_the_same() {
        let world = world();
        let web = host("web");
        let key = key_on(&web, 1);
        world
            .agents
            .restored(key.clone(), token(1), launch_pane(10), None)
            .unwrap();
        let (tx, rx) = mpsc::channel(16);
        let follower = world.agents.follow_journal(web.clone(), rx);
        until(&world.agents, &key, |row| row.tracking.hooks).await;
        assert!(!row(&world.agents, &key).state.is_stale());
        follower.abort();
        assert!(follower.await.unwrap_err().is_cancelled());
        let shown = row(&world.agents, &key);
        assert!(!shown.tracking.hooks, "hooks are still said to be read");
        assert!(shown.state.is_stale());
        let again = key_on(&web, 2);
        world
            .agents
            .restored(again.clone(), token(2), launch_pane(20), None)
            .unwrap();
        assert!(!row(&world.agents, &again).tracking.hooks);
        drop(tx);
    }

    /// A follower aborted before it ever ran ends the same way, and one that a newer
    /// follower replaced ends as a no-op: the newer one's tracking stands.
    #[tokio::test]
    async fn a_follower_never_started_or_replaced_ends_by_its_identity() {
        let world = world();
        let web = host("web");
        let key = key_on(&web, 1);
        world
            .agents
            .restored(key.clone(), token(1), launch_pane(10), None)
            .unwrap();
        let (_tx, rx) = mpsc::channel(16);
        let never = world.agents.follow_journal(web.clone(), rx);
        never.abort();
        let _ = never.await;
        assert!(!row(&world.agents, &key).tracking.hooks);
        assert!(row(&world.agents, &key).state.is_stale());
        // A fresh row for a replaced follower's end.
        let other = key_on(&web, 2);
        world
            .agents
            .restored(other.clone(), token(2), launch_pane(20), None)
            .unwrap();
        let (_old_tx, old_rx) = mpsc::channel(16);
        let old = world.agents.follow_journal(web.clone(), old_rx);
        let (_new_tx, new_rx) = mpsc::channel(16);
        let new = world.agents.follow_journal(web.clone(), new_rx);
        old.abort();
        let _ = old.await;
        let shown = row(&world.agents, &other);
        assert!(shown.tracking.hooks, "the old end did not undo the new one");
        assert!(!shown.state.is_stale());
        new.abort();
        let _ = new.await;
        assert!(!row(&world.agents, &other).tracking.hooks);
    }

    /// An aborted process poller stops the rows saying process exits are checked,
    /// unless a newer poller of the host is the current one.
    #[tokio::test]
    async fn an_aborted_process_poller_stops_the_rows_saying_exits_are_checked() {
        let world = world();
        let web = host("web");
        let key = world.agents.start(request(&web)).await.unwrap();
        let check = Arc::new(FakeCheck::default());
        let old = world
            .agents
            .follow_processes(web.clone(), Arc::clone(&check) as _, EVERY);
        until(&world.agents, &key, |row| row.tracking.process).await;
        let new = world
            .agents
            .follow_processes(web.clone(), Arc::clone(&check) as _, EVERY);
        old.abort();
        let _ = old.await;
        assert!(
            row(&world.agents, &key).tracking.process,
            "the replaced poller's end undid the current one"
        );
        new.abort();
        let _ = new.await;
        assert!(!row(&world.agents, &key).tracking.process);
    }
}

#[tokio::test]
async fn a_first_write_that_fails_or_takes_nothing_is_reported_as_failed() {
    for first in [Err(()), Ok(0_usize)] {
        let world = world();
        let (id, _keep, mut receiver) = gate_stream_with_input(&world, false);
        let (result, ()) = tokio::join!(
            world
                .agents
                .write_input(id, "ls\r".into(), None, Vec::new()),
            async {
                let (_, delivery) = receiver.recv().await.unwrap().split_delivery();
                let delivery = delivery.unwrap();
                let handed = delivery.poll_start(
                    || std::task::Poll::Ready(first),
                    |written| matches!(written, Ok(n) if *n > 0),
                );
                assert_eq!(handed, std::task::Poll::Ready(Some(first)));
            }
        );
        assert_eq!(
            result.unwrap().unwrap_err().skip.refusal,
            Refusal::Failed,
            "{first:?}"
        );
    }
}

#[tokio::test]
async fn a_blocking_writer_that_fails_reports_failed_and_one_that_writes_reports_sent() {
    for fails in [true, false] {
        let world = world();
        let (id, _keep, mut receiver) = gate_stream_with_input(&world, false);
        let (result, ()) = tokio::join!(
            world
                .agents
                .write_input(id, "ls\r".into(), None, Vec::new()),
            async {
                let (_, delivery) = receiver.recv().await.unwrap().at_writer().unwrap();
                if fails {
                    delivery.unwrap().failed();
                }
            }
        );
        let result = result.unwrap();
        if fails {
            assert_eq!(result.unwrap_err().skip.refusal, Refusal::Failed);
        } else {
            assert_eq!(result, Ok(()));
        }
    }
}

// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;

#[test]
fn the_matrix_serialises_to_the_ipc_type_the_launcher_and_settings_read() {
    let json = serde_json::to_value(agent_capabilities(Some(HostFamilyView::Posix))).unwrap();
    let rows = json.as_array().unwrap();
    let ids: Vec<&str> = rows.iter().map(|row| row["id"].as_str().unwrap()).collect();
    assert_eq!(
        ids,
        ["claude-code", "codex", "opencode", "gemini-cli", "custom"]
    );

    let claude = &rows[0];
    assert_eq!(claude["name"], "Claude Code");
    assert_eq!(
        claude["launch"],
        serde_json::json!({ "state": "available" })
    );
    assert_eq!(claude["status"], "hook");
    assert!(claude["statusNote"].as_str().is_some());
    assert_eq!(claude["preToolHook"]["state"], "available");

    let codex = &rows[1];
    assert_eq!(codex["status"], "osc7501");
    assert_eq!(codex["preToolHook"]["state"], "needsConsent");
    assert_ne!(codex["preToolHook"]["reason"].as_str().unwrap(), "");

    let custom = &rows[4];
    assert_eq!(custom["status"], "process");
    assert!(custom["statusNote"].as_str().is_some());
    for key in ["structured", "resume", "preToolHook"] {
        assert_eq!(custom[key]["state"], "unavailable", "{key}");
        assert_ne!(custom[key]["reason"].as_str().unwrap(), "", "{key}");
    }
}

#[test]
fn the_matrix_follows_the_host_family_it_is_asked_for() {
    let windows = serde_json::to_value(agent_capabilities(Some(HostFamilyView::Windows))).unwrap();
    let claude = &windows[0];
    assert_eq!(claude["status"], "osc7501");
    assert_eq!(claude["preToolHook"]["state"], "unavailable");
    assert_ne!(claude["preToolHook"]["reason"].as_str().unwrap(), "");

    // Before the host's OS is known, the hook is limited to POSIX hosts.
    let unknown = serde_json::to_value(agent_capabilities(None)).unwrap();
    let claude = &unknown[0];
    assert_eq!(claude["preToolHook"]["state"], "limited");
    assert!(
        claude["preToolHook"]["reason"]
            .as_str()
            .unwrap()
            .contains("POSIX")
    );

    let family: HostFamilyView = serde_json::from_str("\"windows\"").unwrap();
    assert_eq!(family, HostFamilyView::Windows);
}

mod sessions {
    use std::sync::Arc;

    use tauminus_app::agents::{AgentSessions, MAX_ATTACHED, Tracking};
    use tauminus_app::{SessionConfig, SessionManager};
    use tauminus_domain::agent_launch::LaunchToken;
    use tauminus_domain::agent_status::{Evidence, HookReport, HostTime, InputKind, Stamp};

    use super::super::*;

    fn agents() -> AgentSessions {
        AgentSessions::new(
            Arc::new(Offline("hosts are not readable".into())),
            Arc::new(SessionManager::new(SessionConfig::default())),
            || HostTime(1_700_000_000_000),
        )
    }

    fn key(host: Option<&str>, id: &str) -> AgentKeyView {
        AgentKeyView {
            host_id: host.map(str::to_owned),
            instance: "tmux:4242:1700000000".into(),
            runtime_id: id.into(),
        }
    }

    #[test]
    fn a_key_goes_over_ipc_and_back_whole_and_a_bad_one_is_refused() {
        for view in [key(Some("web"), "$1"), key(None, "$2")] {
            let session = SessionKey::try_from(view.clone()).unwrap();
            assert_eq!(AgentKeyView::from(&session), view);
        }
        for bad in [
            AgentKeyView {
                instance: "screen:1".into(),
                ..key(None, "$1")
            },
            key(None, "has space"),
            key(Some(""), "$1"),
        ] {
            assert_eq!(
                SessionKey::try_from(bad).unwrap_err().code,
                ErrorCode::InvalidArgument
            );
        }
    }

    #[test]
    fn a_row_serialises_with_its_status_its_staleness_and_what_is_tracked() {
        let agents = agents();
        let session = SessionKey::try_from(key(Some("web"), "$1")).unwrap();
        let web = session.host.clone();
        agents.set_tracking(
            &web,
            Tracking {
                hooks: true,
                ..Tracking::default()
            },
        );
        agents
            .discovered(
                session.clone(),
                Some(LaunchToken::from_bytes([1; 16])),
                Some(AgentCli::ClaudeCode),
                None,
            )
            .unwrap();
        agents.journal(
            &web,
            tauminus_app::ports::JournalItem::Evidence {
                agent: LaunchToken::from_bytes([1; 16]),
                evidence: Evidence::Hook(
                    Stamp {
                        seq: 1,
                        at: HostTime(1_700_000_000_500),
                    },
                    HookReport::NeedsInput(Some(InputKind::Permission)),
                ),
                position: tauminus_domain::agent_journal::Position {
                    generation: 1,
                    offset: 1,
                },
                restart: 0,
            },
        );
        agents.link_lost(&web);

        let json =
            serde_json::to_value(AgentListEventView::from(ListEvent::Rows(agents.rows()))).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "kind": "rows",
                "rows": [{
                    "key": { "hostId": "web", "instance": "tmux:4242:1700000000", "runtimeId": "$1" },
                    "cli": "claude-code",
                    "projectId": null,
                    "activity": "needsInput",
                    "inputKind": "permission",
                    "result": null,
                    "source": "hook",
                    "stale": true,
                    "changedMs": 1_700_000_000_500.0,
                    "attached": false,
                    "unseen": false,
                    "conversation": null,
                    "tracked": "Hook events are read; its screen is read only through a pane stream (a full tmux view shows whichever window is selected); process exits are not checked now",
                }]
            })
        );
    }

    #[test]
    fn each_failure_has_its_own_code() {
        let cases = [
            (AgentError::Cap, ErrorCode::LimitReached),
            (AgentError::NotFound, ErrorCode::NotFound),
            (AgentError::NoConversation, ErrorCode::NotAllowed),
            (
                AgentError::Runtime(AgentRuntimeError::Unavailable("no host".into())),
                ErrorCode::Unsupported,
            ),
            (
                AgentError::Runtime(AgentRuntimeError::MayExist("sent".into())),
                ErrorCode::Unconfirmed,
            ),
            (
                AgentError::Runtime(AgentRuntimeError::Failed("no tmux".into())),
                ErrorCode::LaunchFailed,
            ),
        ];
        for (error, code) in cases {
            assert_eq!(CommandError::from(error).code, code);
        }
        assert!(
            CommandError::from(AgentError::Cap)
                .message
                .contains(&MAX_ATTACHED.to_string())
        );
    }

    #[tokio::test]
    async fn a_build_without_readable_hosts_starts_nothing_and_says_why() {
        let error = agents()
            .start(
                AgentStartView {
                    host_id: Some("web".into()),
                    cli: "codex".into(),
                    args: vec![],
                    project_id: None,
                    folder: None,
                    executable: None,
                }
                .try_into()
                .unwrap(),
            )
            .await
            .unwrap_err();
        let error = CommandError::from(error);
        assert_eq!(error.code, ErrorCode::Unsupported);
        assert!(error.message.contains("hosts are not readable"));
        let unknown = AgentStartView {
            host_id: None,
            cli: "aider".into(),
            args: vec![],
            project_id: None,
            folder: None,
            executable: None,
        };
        assert_eq!(
            StartRequest::try_from(unknown).unwrap_err().code,
            ErrorCode::InvalidArgument
        );
    }
}

/// A start through the commands, with the real use case and the real
/// runtime, over a fake of the host's tmux and of its inventory.
mod runtime {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU8, Ordering};

    use serde_json::{Value, json};
    use tauminus_app::agents::MAX_ATTACHED;
    use tauminus_app::ports::Reconciled;
    use tauminus_app::ports::{
        AgentInventory, AgentTmux, AgentTmuxCreated, AgentTmuxStart, CancelKey, FoundAgent,
        InventoryError,
    };
    use tauminus_app::{SessionConfig, SessionManager};
    use tauminus_domain::agent_launch::LaunchToken;
    use tauminus_domain::preflight::{CheckStatus, Discovery, HostInventory, ProbeResult, SignIn};
    use tauminus_domain::{Host, HostName, Label, PaneId, SessionId, SessionKey, Tag};
    use tauri::ipc::{CallbackFn, InvokeResponseBody};
    use tauri::test::mock_builder;

    use super::super::*;
    use crate::ipc_tests::{app_with_builder, call};
    /// The pane an agent was launched in, with a pid that follows its id.
    fn launch_pane(id: u32) -> LaunchPane {
        LaunchPane {
            id: PaneId(id),
            pid: 5000 + id,
        }
    }

    /// The agents a host has: Claude Code, Codex and a custom command's
    /// absent from the check.
    struct Inventory;

    impl AgentInventory for Inventory {
        fn find<'a>(
            &'a self,
            _host: &'a HostRef,
            cli: AgentCli,
        ) -> BoxFuture<'a, Result<Option<FoundAgent>, InventoryError>> {
            let path = match cli {
                AgentCli::ClaudeCode => Some("/usr/bin/claude"),
                AgentCli::Codex => Some("/usr/bin/codex"),
                _ => None,
            };
            Box::pin(async move {
                Ok(path.map(|path| FoundAgent {
                    executable: path.into(),
                    version: None,
                }))
            })
        }

        fn refresh<'a>(
            &'a self,
            host: &'a HostRef,
            cli: AgentCli,
        ) -> BoxFuture<'a, Result<Option<FoundAgent>, InventoryError>> {
            self.find(host, cli)
        }
    }

    /// The tmux of a host that gives each session the next id.
    #[derive(Default)]
    struct Tmux {
        next: AtomicU8,
        starts: Mutex<Vec<(HostRef, AgentTmuxStart)>>,
        keys: Mutex<Vec<(SessionKey, Option<LaunchPane>, CancelKey)>>,
        /// The session is made and the reply is lost.
        lose_replies: std::sync::atomic::AtomicBool,
        /// The reply of a start does not name the pane.
        no_pane: std::sync::atomic::AtomicBool,
        /// The pane that carries the launch tag, as the host reads it: `None`
        /// when the agent's pane ended and only a shell is left.
        tagged: Mutex<Option<LaunchPane>>,
        /// The launch keys the host was asked a pane or a key for.
        asked: Mutex<Vec<LaunchToken>>,
    }

    impl AgentTmux for Tmux {
        fn start<'a>(
            &'a self,
            host: &'a HostRef,
            _link: Option<&'a tauminus_app::ports::AgentLink>,
            start: &'a AgentTmuxStart,
        ) -> BoxFuture<'a, Result<AgentTmuxCreated, AgentRuntimeError>> {
            self.starts
                .lock()
                .unwrap()
                .push((host.clone(), start.clone()));
            let id = self.next.fetch_add(1, Ordering::Relaxed) + 1;
            let lost = self.lose_replies.load(Ordering::Relaxed);
            Box::pin(async move {
                if lost {
                    return Err(AgentRuntimeError::MayExist("the reply was lost".into()));
                }
                Ok(AgentTmuxCreated {
                    key: SessionKey::new(
                        host.clone(),
                        RuntimeInstance::tmux(4242, 1_700_000_000),
                        RuntimeId::parse(&format!("${id}")).unwrap(),
                    ),
                    witness: 1_700_000_100,
                    // Each session has a pane of its own: `%10`, `%20`, ...
                    pane: (!self.no_pane.load(Ordering::Relaxed))
                        .then_some(launch_pane(u32::from(id) * 10)),
                })
            })
        }

        fn send_key<'a>(
            &'a self,
            session: &'a SessionKey,
            pane: Option<LaunchPane>,
            key: CancelKey,
            launch: &'a LaunchToken,
        ) -> BoxFuture<'a, Result<(), AgentRuntimeError>> {
            // As the host does: no pane, no key.
            if pane.is_none() {
                return Box::pin(async {
                    Err(AgentRuntimeError::Unavailable(
                        "the pane of this agent is not known, so no key is sent".into(),
                    ))
                });
            }
            self.asked.lock().unwrap().push(launch.clone());
            self.keys.lock().unwrap().push((session.clone(), pane, key));
            Box::pin(async { Ok(()) })
        }

        fn find<'a>(
            &'a self,
            _host: &'a HostRef,
            _link: Option<&'a tauminus_app::ports::AgentLink>,
            _session: &'a LaunchToken,
            _agent: &'a LaunchToken,
        ) -> BoxFuture<'a, Result<Option<AgentTmuxCreated>, AgentRuntimeError>> {
            // The host cannot be asked: what a lost reply leaves in doubt.
            Box::pin(async { Err(AgentRuntimeError::Unavailable("not connected".into())) })
        }

        fn pane_of<'a>(
            &'a self,
            _session: &'a SessionKey,
            launch: &'a LaunchToken,
        ) -> BoxFuture<'a, Result<Option<LaunchPane>, AgentRuntimeError>> {
            self.asked.lock().unwrap().push(launch.clone());
            let tagged = *self.tagged.lock().unwrap();
            Box::pin(async move { Ok(tagged) })
        }
    }

    /// The saved hosts of the tests: `web` is open, `prod` carries the prod
    /// tag and so is guarded.
    fn seed_hosts(config: &std::path::Path) {
        use tauminus_app::ports::HostStore;
        let mut hosts = tauminus_domain::Inventory::default();
        for (id, prod) in [("web", false), ("prod", true)] {
            let mut host = Host::new(
                HostId::parse(id).unwrap(),
                Label::parse(id).unwrap(),
                HostName::parse("test.invalid").unwrap(),
            );
            if prod {
                host.set_tags(vec![Tag::parse("prod").unwrap()]).unwrap();
            }
            hosts.put_host(host).unwrap();
        }
        std::fs::create_dir_all(config).unwrap();
        let store = tauminus_store::JsonHostStore::new(config.join("hosts.json"));
        tauri::async_runtime::block_on(async {
            let (_, version) = store.load().await.unwrap();
            store.save(&hosts, version).await.unwrap();
        });
    }

    type Events = Arc<Mutex<Vec<Value>>>;

    fn app(
        name: &str,
    ) -> (
        tauri::App<tauri::test::MockRuntime>,
        crate::ipc_tests::Scratch,
        Arc<Tmux>,
        Events,
    ) {
        app_with(name, |builder| builder)
    }

    /// As [`app`], with more managed on the builder: the sources of status the
    /// build would otherwise take from its own parts.
    fn app_with(
        name: &str,
        more: impl FnOnce(
            tauri::Builder<tauri::test::MockRuntime>,
        ) -> tauri::Builder<tauri::test::MockRuntime>,
    ) -> (
        tauri::App<tauri::test::MockRuntime>,
        crate::ipc_tests::Scratch,
        Arc<Tmux>,
        Events,
    ) {
        let tmux = Arc::new(Tmux::default());
        let events: Events = Arc::default();
        let seen = Arc::clone(&events);
        let builder = more(
            mock_builder()
                .manage(Arc::clone(&tmux) as Arc<dyn AgentTmux>)
                .manage(Arc::new(Inventory) as Arc<dyn AgentInventory>),
        )
        .channel_interceptor(move |_, CallbackFn(_), _, body| {
            let InvokeResponseBody::Json(text) = body else {
                panic!("the list sends JSON");
            };
            seen.lock()
                .unwrap()
                .push(serde_json::from_str(text).unwrap());
            true
        });
        let (app, scratch) = app_with_builder(name, seed_hosts, builder);
        (app, scratch, tmux, events)
    }

    fn start_request(cli: &str, project: &str) -> Value {
        json!({ "request": {
            "hostId": "web",
            "cli": cli,
            "args": [],
            "projectId": project,
            "folder": "/srv/web",
            "executable": null,
        } })
    }

    /// Waits for the list stream to have sent what `done` wants.
    fn wait_for(events: &Events, done: impl Fn(&[Value]) -> bool) -> Vec<Value> {
        for _ in 0..200 {
            let seen = events.lock().unwrap().clone();
            if done(&seen) {
                return seen;
            }
            // `sleep` is not allowed here; a park with a timeout waits the same.
            std::thread::park_timeout(std::time::Duration::from_millis(25));
        }
        panic!("the list did not send it: {:?}", events.lock().unwrap());
    }

    #[test]
    fn a_valid_start_succeeds_and_the_session_appears_in_the_list_with_its_key() {
        let (app, _scratch, tmux, events) = app("agent-start-list");

        let first = call(&app, "agent_start", start_request("claude-code", "web-app")).unwrap();
        // A second start of the same agent in the same project is another
        // session with its own key, and nothing merges them.
        let second = call(&app, "agent_start", start_request("claude-code", "web-app")).unwrap();
        assert_ne!(first, second);
        assert_eq!(first["hostId"], "web");
        assert_eq!(first["instance"], "tmux:4242:1700000000");
        assert_eq!(first["runtimeId"], "$1");
        assert_eq!(second["runtimeId"], "$2");

        // The host's records follow its link from the first start on.
        let state = tauri::Manager::state::<AgentsState>(&app);
        assert!(state.watching.contains(&HostId::parse("web").unwrap()));

        call(&app, "agent_list", json!({ "onEvent": "__CHANNEL__:1" })).unwrap();
        let seen = wait_for(&events, |seen| !seen.is_empty());
        assert_eq!(seen[0]["kind"], "rows");
        let rows = seen[0]["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        for key in [&first, &second] {
            let listed = rows.iter().find(|row| &row["key"] == key).unwrap();
            assert_eq!(listed["cli"], "claude-code");
            assert_eq!(listed["projectId"], "web-app");
            assert_eq!(listed["attached"], false);
        }

        // A start after the subscription arrives as one change.
        let third = call(&app, "agent_start", start_request("codex", "web-app")).unwrap();
        // (The host cannot be reached here, so its link reports loss and rows
        // of the host also change to stale; the new one is among the changes.)
        let seen = wait_for(&events, |seen| {
            seen.iter()
                .any(|event| event["kind"] == "row" && event["row"]["key"] == third)
        });
        let changed = seen
            .iter()
            .find(|event| event["kind"] == "row" && event["row"]["key"] == third)
            .unwrap();
        assert_eq!(changed["row"]["cli"], "codex");

        // The host saw the plan as words, with the two launch tokens, and
        // each session its own.
        let starts = tmux.starts.lock().unwrap();
        assert_eq!(starts.len(), 3);
        // The real UUID the launch chose is the row's conversation.
        assert_eq!(
            starts[0].1.argv[..4],
            [
                "/usr/bin/claude",
                "--permission-mode",
                "default",
                "--session-id"
            ]
        );
        assert_eq!(starts[0].1.argv.len(), 5);
        assert_ne!(starts[0].1.argv[4], starts[1].1.argv[4]);
        assert_ne!(starts[0].1.session, starts[1].1.session);
        assert_ne!(starts[0].1.agent, starts[1].1.agent);
        assert_eq!(starts[0].1.folder.as_deref(), Some("/srv/web"));
    }

    #[test]
    fn a_start_the_runtime_cannot_make_has_a_code_and_leaves_no_record() {
        let (app, _scratch, tmux, events) = app("agent-start-refused");
        // An agent the host check did not find.
        let absent = call(&app, "agent_start", start_request("gemini-cli", "web-app")).unwrap_err();
        assert_eq!(absent["code"], "unsupported");
        // An argument that turns approvals off.
        let mut flag = start_request("claude-code", "web-app");
        flag["request"]["args"] = json!(["--dangerously-skip-permissions"]);
        let refused = call(&app, "agent_start", flag).unwrap_err();
        assert_eq!(refused["code"], "launch_failed");
        assert!(tmux.starts.lock().unwrap().is_empty());

        call(&app, "agent_list", json!({ "onEvent": "__CHANNEL__:1" })).unwrap();
        let seen = wait_for(&events, |seen| !seen.is_empty());
        assert_eq!(seen[0]["rows"], json!([]));
    }

    #[test]
    fn the_app_plans_from_the_host_check_so_an_unchecked_host_starts_nothing() {
        // The app as it installs itself, with no fake: the runtime reads the
        // host check's inventory, which this host has none of.
        let (app, _scratch) = app_with_builder("agent-unchecked-host", seed_hosts, mock_builder());
        let error = call(&app, "agent_start", start_request("codex", "web-app")).unwrap_err();
        assert_eq!(error["code"], "unsupported");
        let message = error["message"].as_str().unwrap();
        assert!(message.contains("not been checked"), "{message}");
        let list = tauri::Manager::state::<AgentsState>(&app);
        assert_eq!(list.sessions.rows(), []);
    }

    /// The saved hosts' own decision, as the start uses it: the guard is read
    /// for each start, and an edit of the hosts after it, a guard turned on
    /// among them, makes that decision stale before the start is sent.
    #[test]
    fn the_saved_hosts_decide_at_each_start_and_a_guard_edit_makes_a_decision_stale() {
        use tauminus_app::ports::AgentAdmission as _;
        let (app, _scratch, _tmux, _events) = app("agent-admission");
        let hosts = tauri::Manager::state::<crate::hosts::Hosts>(&app);
        let book = hosts.book().unwrap();
        let web = HostId::parse("web").unwrap();
        tauri::async_runtime::block_on(async {
            let fence = book
                .admit(&web)
                .await
                .expect("an unguarded host takes agents");
            // Nothing changed: the decision holds.
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(50), fence.stale())
                    .await
                    .is_err()
            );

            // The user turns the guard on while a start is under way.
            let fence = book.admit(&web).await.unwrap();
            book.edit(|inventory| {
                let mut host = inventory.host(&web).unwrap().clone();
                host.set_tags(vec![Tag::parse("prod").unwrap()]).unwrap();
                inventory.put_host(host)
            })
            .await
            .unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(1), fence.stale())
                .await
                .expect("the guard edit makes the decision stale");
            // The next decision refuses, with the reason.
            let refused = book.admit(&web).await.unwrap_err();
            assert_eq!(
                refused,
                AgentRuntimeError::Unavailable("agents wait for the guard on guarded hosts".into())
            );
            // A host the list does not hold is refused too.
            assert!(
                book.admit(&HostId::parse("nowhere").unwrap())
                    .await
                    .is_err()
            );
        });
    }

    #[test]
    fn a_guarded_host_or_one_that_cannot_be_read_starts_nothing_and_sends_nothing() {
        let (app, _scratch, tmux, events) = app("agent-guarded-host");
        let on = |host: &str, cli: &str| {
            let mut request = start_request(cli, "web-app");
            request["request"]["hostId"] = json!(host);
            if cli == "custom" {
                request["request"]["executable"] = json!("/opt/agent/run");
            }
            call(&app, "agent_start", request)
        };
        // The guarded host, every agent, the custom command included, and a
        // host the book does not hold: refused with a reason and a code.
        for (host, cli) in [
            ("prod", "claude-code"),
            ("prod", "codex"),
            ("prod", "custom"),
            ("nowhere", "claude-code"),
        ] {
            let error = on(host, cli).unwrap_err();
            assert_eq!(error["code"], "unsupported", "{host} {cli}");
            assert_eq!(
                error["message"],
                "agent sessions cannot be started here: agents wait for the guard on guarded hosts"
            );
        }
        assert!(tmux.starts.lock().unwrap().is_empty());
        call(&app, "agent_list", json!({ "onEvent": "__CHANNEL__:1" })).unwrap();
        let seen = wait_for(&events, |seen| !seen.is_empty());
        assert_eq!(seen[0]["rows"], json!([]));

        // The unguarded host still starts.
        let key = on("web", "claude-code").unwrap();
        assert_eq!(key["hostId"], "web");
        assert_eq!(tmux.starts.lock().unwrap().len(), 1);
        // A refused start put no host on watch: only the one that started.
        let state = tauri::Manager::state::<AgentsState>(&app);
        let watching = &state.watching;
        assert!(watching.contains(&HostId::parse("web").unwrap()));
        assert!(!watching.contains(&HostId::parse("prod").unwrap()));
    }

    /// Through the production wrapper: 16 unconfirmed starts on a host fill
    /// that host's own share and no other's, and when the host is removed
    /// (the link watcher tells the use case, which tells the wrapper, which
    /// tells the runtime) its share is free again.
    #[tokio::test]
    async fn the_unconfirmed_starts_of_a_removed_host_are_forgotten_through_the_wrapper() {
        struct Open;
        impl HostGuards for Open {
            fn guarded<'a>(&'a self, _: &'a HostId) -> BoxFuture<'a, Result<bool, String>> {
                Box::pin(async { Ok(false) })
            }
        }
        let tmux = Arc::new(Tmux::default());
        let runtime: Arc<dyn AgentRuntime> = Arc::new(tauminus_agents::TmuxAgentRuntime::new(
            Arc::new(Inventory),
            Arc::clone(&tmux) as Arc<dyn AgentTmux>,
        ));
        let sessions = Arc::new(AgentSessions::new(
            Arc::new(GuardedHostGate::new(runtime, Arc::new(Open))),
            Arc::new(SessionManager::new(SessionConfig::default())),
            || HostTime(1_700_000_000_000),
        ));
        let request = |host: &str, n: usize| StartRequest {
            host: HostRef::Saved(HostId::parse(host).unwrap()),
            cli: AgentCli::Codex,
            args: vec![format!("--n{n}")],
            project: None,
            folder: None,
            executable: None,
        };
        tmux.lose_replies.store(true, Ordering::Relaxed);
        for n in 0..16 {
            let lost = sessions.start(request("web", n)).await;
            assert!(matches!(
                lost,
                Err(AgentError::Runtime(AgentRuntimeError::MayExist(_)))
            ));
        }
        // The host's share is full, another host's is not.
        tmux.lose_replies.store(false, Ordering::Relaxed);
        assert!(sessions.start(request("web", 99)).await.is_err());
        sessions.start(request("db", 0)).await.unwrap();

        // The host is removed: its link's status channel closes.
        let (gone, status) =
            tokio::sync::watch::channel(tauminus_app::host_links::LinkStatus::Idle);
        let watch = sessions.watch_link(HostId::parse("web").unwrap(), status);
        drop(gone);
        tokio::time::timeout(std::time::Duration::from_secs(1), watch)
            .await
            .unwrap()
            .unwrap();
        sessions.start(request("web", 100)).await.unwrap();
    }

    /// Every method of the runtime reaches the runtime behind the wrapper the
    /// app installs: the guard decides a start and nothing else, so a cancel,
    /// a pane lookup, a reconcile and a host's removal all pass,
    /// guarded host or not. The trait has no default bodies, so a method added
    /// to it does not compile until the wrapper forwards it, and this test is
    /// where it is shown to.
    #[tokio::test]
    async fn the_wrapper_forwards_every_method_of_the_runtime() {
        #[derive(Default)]
        struct Recorder(Mutex<Vec<&'static str>>);
        impl AgentRuntime for Recorder {
            fn start<'a>(
                &'a self,
                _: &'a AgentStart,
            ) -> BoxFuture<'a, Result<AgentStarted, AgentRuntimeError>> {
                self.0.lock().unwrap().push("start");
                Box::pin(async { Err(AgentRuntimeError::Failed("recorded".into())) })
            }
            fn cancel<'a>(
                &'a self,
                _: &'a SessionKey,
                _: Option<AgentCli>,
                _: Option<LaunchPane>,
                launch: Option<&'a LaunchToken>,
            ) -> BoxFuture<'a, Result<(), AgentRuntimeError>> {
                self.0.lock().unwrap().push(if launch.is_some() {
                    "cancel+launch"
                } else {
                    "cancel"
                });
                Box::pin(async { Ok(()) })
            }
            fn reconcile_one<'a>(
                &'a self,
                _: &'a HostRef,
            ) -> BoxFuture<'a, Result<Option<Reconciled>, AgentRuntimeError>> {
                self.0.lock().unwrap().push("reconcile_one");
                Box::pin(async { Ok(None) })
            }
            fn host_removed(&self, _: &HostRef) {
                self.0.lock().unwrap().push("host_removed");
            }
            fn locate_pane<'a>(
                &'a self,
                _: &'a SessionKey,
                launch: Option<&'a LaunchToken>,
            ) -> BoxFuture<'a, Result<Option<LaunchPane>, AgentRuntimeError>> {
                self.0.lock().unwrap().push(if launch.is_some() {
                    "locate_pane+launch"
                } else {
                    "locate_pane"
                });
                Box::pin(async { Ok(Some(launch_pane(5))) })
            }
        }
        struct Gate(bool);
        impl HostGuards for Gate {
            fn guarded<'a>(&'a self, _: &'a HostId) -> BoxFuture<'a, Result<bool, String>> {
                let guarded = self.0;
                Box::pin(async move { Ok(guarded) })
            }
        }
        for guarded in [false, true] {
            let inner = Arc::new(Recorder::default());
            let wrapper = GuardedHostGate::new(
                Arc::clone(&inner) as Arc<dyn AgentRuntime>,
                Arc::new(Gate(guarded)),
            );
            let host = HostRef::Saved(HostId::parse("web").unwrap());
            let key = SessionKey::new(
                host.clone(),
                RuntimeInstance::tmux(1, 1_700_000_000),
                RuntimeId::parse("$1").unwrap(),
            );
            let launch = LaunchToken::from_bytes([3; 16]);
            let start = AgentStart {
                link: None,
                host: host.clone(),
                cli: AgentCli::Codex,
                args: Vec::new(),
                folder: None,
                executable: None,
                resume: None,
                project: None,
            };
            let _ = wrapper.start(&start).await;
            wrapper
                .cancel(&key, None, None, Some(&launch))
                .await
                .unwrap();
            assert_eq!(wrapper.reconcile_one(&host).await, Ok(None));
            assert_eq!(
                wrapper.locate_pane(&key, Some(&launch)).await,
                Ok(Some(launch_pane(5)))
            );
            wrapper.host_removed(&host);
            let seen = inner.0.lock().unwrap().clone();
            // A guarded host's start stops at the wrapper, and nothing else does.
            let mut expected = vec![
                "cancel+launch",
                "reconcile_one",
                "locate_pane+launch",
                "host_removed",
            ];
            if !guarded {
                expected.insert(0, "start");
            }
            assert_eq!(seen, expected, "guarded: {guarded}");
        }
    }

    #[tokio::test]
    async fn a_resume_on_a_guarded_host_is_refused_like_a_start() {
        struct Guarded;
        impl HostGuards for Guarded {
            fn guarded<'a>(&'a self, _: &'a HostId) -> BoxFuture<'a, Result<bool, String>> {
                Box::pin(async { Ok(true) })
            }
        }
        let tmux = Arc::new(Tmux::default());
        let inner: Arc<dyn AgentRuntime> = Arc::new(tauminus_agents::TmuxAgentRuntime::new(
            Arc::new(Inventory),
            Arc::clone(&tmux) as Arc<dyn AgentTmux>,
        ));
        let sessions = AgentSessions::new(
            Arc::new(GuardedHostGate::new(Arc::clone(&inner), Arc::new(Guarded))),
            Arc::new(SessionManager::new(SessionConfig::default())),
            || HostTime(1_700_000_000_000),
        );
        // A record found on the host with a conversation to resume.
        let host = HostRef::Saved(HostId::parse("prod").unwrap());
        let key = SessionKey::new(
            host,
            RuntimeInstance::tmux(1, 1_700_000_000),
            RuntimeId::parse("$9").unwrap(),
        );
        sessions
            .discovered(key.clone(), None, Some(AgentCli::ClaudeCode), None)
            .unwrap();
        sessions
            .set_conversation(&key, tauminus_domain::AgentRef::parse("abc").unwrap())
            .unwrap();
        let error = sessions.resume(&key).await.unwrap_err();
        assert!(matches!(
            error,
            AgentError::Runtime(AgentRuntimeError::Unavailable(_))
        ));
        assert!(tmux.starts.lock().unwrap().is_empty());
        assert_eq!(sessions.rows().len(), 1);
    }

    /// The request `runtime_attach` makes for a key a start gave: flagged as
    /// an agent's, by the backend's records and not by anything the view sent.
    #[test]
    fn the_attach_of_a_started_session_is_flagged_as_an_agent_s() {
        let (app, _scratch, _tmux, _events) = app("agent-attach-flag");
        let started = call(&app, "agent_start", start_request("claude-code", "web-app")).unwrap();
        let state = tauri::Manager::state::<AgentsState>(&app);
        let key =
            SessionKey::try_from(serde_json::from_value::<AgentKeyView>(started.clone()).unwrap())
                .unwrap();
        let size = TerminalSize::new(80, 24).unwrap();

        let request =
            crate::runtime_sessions::attach_request(&state.sessions, key.clone(), None, size);
        assert!(request.agent);
        assert_eq!(request.key, key);
        // A key the backend holds no record of is a plain session's here:
        // after a restart the marker the session carries decides on the host.
        let other = SessionKey::new(
            key.host.clone(),
            key.instance.clone(),
            RuntimeId::parse("$77").unwrap(),
        );
        let request = crate::runtime_sessions::attach_request(&state.sessions, other, None, size);
        assert!(!request.agent);
    }

    /// A resume through the commands: the Claude Code record has its
    /// conversation from the start, the resume launches the CLI's resume
    /// words with that exact id, and the first row stays as it was.
    #[test]
    fn a_started_claude_code_agent_can_be_resumed_and_its_record_is_retained() {
        let (app, _scratch, tmux, events) = app("agent-resume");
        let first = call(&app, "agent_start", start_request("claude-code", "web-app")).unwrap();
        let conversation = {
            let starts = tmux.starts.lock().unwrap();
            let argv = &starts[0].1.argv;
            let at = argv.iter().position(|w| w == "--session-id").unwrap();
            argv[at + 1].clone()
        };
        assert!(tauminus_agents::is_conversation_uuid(&conversation));

        let second = call(&app, "agent_resume", json!({ "key": first })).unwrap();
        assert_ne!(second, first);
        {
            let starts = tmux.starts.lock().unwrap();
            let argv = &starts[1].1.argv;
            assert_eq!(argv[argv.len() - 2..], ["--resume", conversation.as_str()]);
            assert!(!argv.iter().any(|w| w == "--session-id"));
        }

        call(&app, "agent_list", json!({ "onEvent": "__CHANNEL__:1" })).unwrap();
        let seen = wait_for(&events, |seen| !seen.is_empty());
        let rows = seen[0]["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 2, "the first row is retained, not replaced");
        for key in [&first, &second] {
            let row = rows.iter().find(|row| &row["key"] == key).unwrap();
            assert_eq!(row["conversation"], conversation);
            assert_eq!(row["cli"], "claude-code");
        }
    }

    /// Codex gives no reference at launch, and nothing verified captures one,
    /// so its resume is refused with a reason and starts nothing.
    #[test]
    fn a_codex_agent_has_no_reference_to_resume_and_says_so() {
        let (app, _scratch, tmux, _events) = app("agent-resume-codex");
        let codex = call(&app, "agent_start", start_request("codex", "web-app")).unwrap();
        let error = call(&app, "agent_resume", json!({ "key": codex })).unwrap_err();
        assert_eq!(error["code"], "not_allowed");
        assert!(
            error["message"]
                .as_str()
                .unwrap()
                .contains("no conversation"),
            "{error}"
        );
        assert_eq!(tmux.starts.lock().unwrap().len(), 1);
    }

    struct Quiet;

    impl tauminus_app::ports::OutputSink for Quiet {
        fn send_output(&self, _batch: Vec<u8>) -> Result<(), tauminus_app::ports::SinkClosed> {
            Ok(())
        }
        fn send_exit(&self, _code: Option<u32>) {}
    }

    struct Nothing;

    impl tauminus_app::ports::Terminator for Nothing {
        fn terminate(&self) {}
    }

    /// The test host has no real link, so the host monitor reports it
    /// unreachable a moment after a start and stales its rows, and a report
    /// from a stream is dropped while the link is down. These tests are about
    /// what a stream's reports do with the link up: wait for that one loss to
    /// be processed, then say the link is back.
    fn link_is_up(app: &tauri::App<tauri::test::MockRuntime>) {
        let state = tauri::Manager::state::<AgentsState>(app);
        for _ in 0..200 {
            if state.sessions.rows().iter().any(|row| row.state.is_stale()) {
                break;
            }
            std::thread::park_timeout(std::time::Duration::from_millis(25));
        }
        state
            .sessions
            .link_regained(&HostRef::Saved(HostId::parse("web").unwrap()));
    }

    /// A process check of the tests: answers from a table, counts what it is
    /// asked, and says nothing is wrong until told.
    #[derive(Default)]
    struct Check {
        ended: Mutex<std::collections::HashSet<SessionKey>>,
        asks: std::sync::atomic::AtomicUsize,
    }

    impl ProcessCheck for Check {
        fn check<'a>(
            &'a self,
            _host: &'a HostRef,
            targets: &'a [tauminus_app::ports::ProcessTarget],
        ) -> BoxFuture<
            'a,
            Result<Vec<(SessionKey, tauminus_app::ports::ProcessVerdict)>, AgentRuntimeError>,
        > {
            use tauminus_app::ports::ProcessVerdict;
            self.asks.fetch_add(1, Ordering::Relaxed);
            let ended = self.ended.lock().unwrap().clone();
            let found = targets
                .iter()
                .map(|target| {
                    let verdict = if ended.contains(&target.key) {
                        ProcessVerdict::Ended {
                            code: None,
                            signal: None,
                        }
                    } else {
                        ProcessVerdict::Running
                    };
                    (target.key.clone(), verdict)
                })
                .collect();
            Box::pin(async move { Ok(found) })
        }
    }

    /// The row of `key` as the last event of the list says it.
    fn last_row(events: &Events, key: &Value) -> Option<Value> {
        events
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find_map(|event| match event["kind"].as_str() {
                Some("row") if &event["row"]["key"] == key => Some(event["row"].clone()),
                Some("rows") => event["rows"]
                    .as_array()?
                    .iter()
                    .find(|row| &row["key"] == key)
                    .cloned(),
                _ => None,
            })
    }

    /// A detached agent's process that ends reaches its row: the poller of the
    /// host asks the host for the pane the start gave, and an end it finds is
    /// evidence from the process source, with no status made up. Before that
    /// the row says the process is checked.
    #[test]
    fn a_detached_agent_s_process_ending_updates_its_row_through_the_list() {
        let check = Arc::new(Check::default());
        let managed = Arc::clone(&check);
        let (app, _scratch, _tmux, events) = app_with("agent-process-list", move |builder| {
            builder.manage(managed as Arc<dyn ProcessCheck>)
        });
        let _inside = tauri::async_runtime::handle().inner().enter();
        let started = call(&app, "agent_start", start_request("claude-code", "web-app")).unwrap();
        link_is_up(&app);
        call(&app, "agent_list", json!({ "onEvent": "__CHANNEL__:1" })).unwrap();
        wait_for(&events, |seen| !seen.is_empty());
        // The poller runs: the row says so, and the host was asked.
        wait_for(&events, |_| {
            last_row(&events, &started).is_some_and(|row| {
                row["tracked"]
                    .as_str()
                    .is_some_and(|text| text.contains("process exits are checked"))
            })
        });
        assert!(check.asks.load(Ordering::Relaxed) > 0);
        assert_eq!(last_row(&events, &started).unwrap()["attached"], false);

        // The agent's process is gone.
        let key =
            SessionKey::try_from(serde_json::from_value::<AgentKeyView>(started.clone()).unwrap())
                .unwrap();
        check.ended.lock().unwrap().insert(key);
        wait_for(&events, |_| {
            last_row(&events, &started).is_some_and(|row| row["source"] == "process")
        });
        let ended = last_row(&events, &started).unwrap();
        assert_eq!(ended["activity"], "unknown");
        assert_eq!(ended["attached"], false);
    }

    /// While the link is down the host is not asked and the row says the
    /// process is not checked; when it is back the poller asks again.
    #[test]
    fn the_process_check_stops_when_the_link_is_lost_and_starts_again_when_it_is_back() {
        let check = Arc::new(Check::default());
        let managed = Arc::clone(&check);
        let (app, _scratch, _tmux, events) = app_with("agent-process-link", move |builder| {
            builder.manage(managed as Arc<dyn ProcessCheck>)
        });
        let _inside = tauri::async_runtime::handle().inner().enter();
        let started = call(&app, "agent_start", start_request("claude-code", "web-app")).unwrap();
        link_is_up(&app);
        call(&app, "agent_list", json!({ "onEvent": "__CHANNEL__:1" })).unwrap();
        wait_for(&events, |_| {
            last_row(&events, &started).is_some_and(|row| {
                row["tracked"]
                    .as_str()
                    .is_some_and(|t| t.contains("process exits are checked"))
            })
        });

        let state = tauri::Manager::state::<AgentsState>(&app);
        let web = HostRef::Saved(HostId::parse("web").unwrap());
        state.sessions.link_lost(&web);
        wait_for(&events, |_| {
            last_row(&events, &started).is_some_and(|row| {
                row["tracked"]
                    .as_str()
                    .is_some_and(|t| t.contains("process exits are not checked now"))
            })
        });
        // A check that was in flight ends, and then the count stands still.
        std::thread::park_timeout(std::time::Duration::from_millis(100));
        let asks = check.asks.load(Ordering::Relaxed);
        std::thread::park_timeout(std::time::Duration::from_millis(200));
        assert_eq!(
            check.asks.load(Ordering::Relaxed),
            asks,
            "not asked while down"
        );

        state.sessions.link_regained(&web);
        wait_for(&events, |_| {
            check.asks.load(Ordering::Relaxed) > asks
                && last_row(&events, &started).is_some_and(|row| {
                    row["tracked"]
                        .as_str()
                        .is_some_and(|t| t.contains("process exits are checked"))
                })
        });
    }

    /// The app over the production saved hosts, with a fake connection to host
    /// `web` that may have a guard helper on it. The locator, the stream and the
    /// reader are the production ones.
    fn app_over(
        name: &str,
        hosts: &tauminus_app::helper_host::HelperHosts,
    ) -> (
        tauri::App<tauri::test::MockRuntime>,
        crate::ipc_tests::Scratch,
        Arc<Tmux>,
        Events,
    ) {
        let saved = Arc::clone(&hosts.hosts);
        app_with(name, move |builder| builder.manage(crate::TestHosts(saved)))
    }

    /// The `--settings` an agent was launched with, if it has a hook.
    fn hook_of(tmux: &Tmux) -> Option<String> {
        let launch = tmux.starts.lock().unwrap().last().cloned().unwrap().1;
        let at = launch.argv.iter().position(|w| w == "--settings")?;
        Some(launch.argv[at + 1].clone())
    }

    /// Where the production locator verified a helper, the launch plans the hook
    /// by that path and the host's journal is read: a report for a detached
    /// agent reaches its row, the stream ends with the link and the next one
    /// starts from the cursor, and nothing is ever run from another path.
    #[test]
    fn a_verified_helper_plans_the_hook_and_its_journal_updates_a_detached_row() {
        use tauminus_app::ports::TerminalEvent;
        let hosts = tauri::async_runtime::block_on(tauminus_app::helper_host::helper_hosts("web"));
        hosts.host.install_helper();
        let path = hosts.host.helper_path();
        let first = hosts.host.next_journal();
        let (app, _scratch, tmux, events) = app_over("agent-journal-production", &hosts);
        let _inside = tauri::async_runtime::handle().inner().enter();
        let started = call(&app, "agent_start", start_request("claude-code", "web-app")).unwrap();
        link_is_up(&app);
        // The hook is the verified helper's `status`, by its absolute path.
        let settings = hook_of(&tmux).expect("a hook is planned");
        assert!(
            settings.contains(&format!("'{path}' 'status'")),
            "{settings}"
        );
        call(&app, "agent_list", json!({ "onEvent": "__CHANNEL__:1" })).unwrap();
        wait_for(&events, |seen| !seen.is_empty());
        let is_read = |row: &Value| {
            row["tracked"]
                .as_str()
                .is_some_and(|text| text.starts_with("Hook events are read"))
        };
        wait_for(&events, |_| {
            last_row(&events, &started).is_some_and(|r| is_read(&r))
        });

        // The journal says the agent works.
        let agent = tmux.starts.lock().unwrap().last().cloned().unwrap().1.agent;
        let header = "{\"generation\":1,\"created_ms\":1}\n";
        let working = format!(
            "{{\"agent\":\"{agent}\",\"seq\":1,\"ms\":5,\"event\":\"UserPromptSubmit\"}}\n"
        );
        for line in ["{\"start\":\"continue\"}\n", header, working.as_str()] {
            first
                .try_send(TerminalEvent::Output(line.as_bytes().to_vec()))
                .unwrap();
        }
        wait_for(&events, |_| {
            last_row(&events, &started).is_some_and(|row| row["activity"] == "working")
        });
        let row = last_row(&events, &started).unwrap();
        assert_eq!(row["source"], "hook");
        assert_eq!(row["attached"], false);

        // The stream ends, as it does with the link: hooks are not read until
        // the next one opens, and it starts from the position of the last line.
        let second = hosts.host.next_journal();
        first.try_send(TerminalEvent::Lost).unwrap();
        wait_for(&events, |_| {
            hosts.host.record(|state| state.journals.len() == 2)
        });
        let cursor = header.len() + working.len();
        let opened = hosts.host.record(|state| state.journals.clone());
        assert!(opened[0].contains(&path) && !opened[0].contains("--generation"));
        assert!(
            opened[1].contains(&format!("'--generation' '1' '--offset' '{cursor}'")),
            "{}",
            opened[1]
        );
        let stopped = format!("{{\"agent\":\"{agent}\",\"seq\":2,\"ms\":9,\"event\":\"Stop\"}}\n");
        for line in ["{\"start\":\"continue\"}\n", stopped.as_str()] {
            second
                .try_send(TerminalEvent::Output(line.as_bytes().to_vec()))
                .unwrap();
        }
        wait_for(&events, |_| {
            last_row(&events, &started)
                .is_some_and(|row| row["activity"] == "idle" && is_read(&row))
        });
        // Nothing of the helper was run from a path the host did not verify.
        let runs: Vec<String> = hosts.host.record(|state| {
            state
                .execs
                .iter()
                .chain(&state.journals)
                .filter(|c| c.contains("tauminus-guard"))
                .cloned()
                .collect()
        });
        assert!(
            !runs.is_empty() && runs.iter().all(|c| c.contains(&path)),
            "{runs:?}"
        );
    }

    /// A source whose streams open and then end: at once, or after a while.
    struct Ends {
        opens: std::sync::atomic::AtomicUsize,
        /// How long a stream stays open before it ends.
        lasts: std::time::Duration,
    }

    struct EndingStream(std::time::Duration);

    impl tauminus_app::ports::JournalStream for EndingStream {
        fn next(&mut self) -> BoxFuture<'_, Result<Option<Vec<u8>>, EventSourceError>> {
            let lasts = self.0;
            Box::pin(async move {
                tokio::time::sleep(lasts).await;
                Ok(None)
            })
        }
    }

    impl AgentEventSource for Ends {
        fn open<'a>(
            &'a self,
            _host: &'a HostRef,
            _from: Option<tauminus_domain::agent_journal::Position>,
        ) -> BoxFuture<'a, Result<Box<dyn tauminus_app::ports::JournalStream>, EventSourceError>>
        {
            self.opens.fetch_add(1, Ordering::SeqCst);
            let lasts = self.lasts;
            Box::pin(async move {
                Ok(Box::new(EndingStream(lasts)) as Box<dyn tauminus_app::ports::JournalStream>)
            })
        }
    }

    /// Waits for the row of `sessions` that `wanted` accepts, by the use case's own
    /// change stream: the rows now, then each change. No wait on the clock: the
    /// limit is only a guard that turns a hang into a failure.
    async fn row_where(sessions: &AgentSessions, wanted: impl Fn(&AgentRow) -> bool) -> AgentRow {
        let mut list = sessions.subscribe();
        loop {
            if let Some(row) = sessions.rows().into_iter().find(|row| wanted(row)) {
                return row;
            }
            tokio::time::timeout(std::time::Duration::from_secs(120), list.next())
                .await
                .expect("the row never became what the test waits for")
                .expect("the use case is gone");
        }
    }

    /// Waits for `signal`, which the code under test gives when it reaches the point
    /// the test needs. The limit is only a guard.
    async fn reached(signal: &tokio::sync::Notify) {
        tokio::time::timeout(std::time::Duration::from_secs(120), signal.notified())
            .await
            .expect("the code under test never got there");
    }

    /// Lets the tasks of a paused clock run, then moves it by `by`.
    async fn pass(by: std::time::Duration) {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        tokio::time::advance(by).await;
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    }

    /// A helper that ends its stream at once is not opened again every 5 s: the
    /// wait doubles (5, 10, 20 s, up to 5 min), and a stream that ran for 30 s
    /// starts it again from 5 s.
    #[tokio::test(start_paused = true)]
    async fn a_stream_that_ends_at_once_is_reopened_less_and_less_often() {
        let sessions = Arc::new(AgentSessions::new(
            Arc::new(Offline("hosts are not readable".into())),
            Arc::new(SessionManager::new(SessionConfig::default())),
            || HostTime(1),
        ));
        let source = Arc::new(Ends {
            opens: std::sync::atomic::AtomicUsize::new(0),
            lasts: std::time::Duration::ZERO,
        });
        let opens = || source.opens.load(Ordering::SeqCst);
        let task = tokio::spawn(read_journal(
            Arc::downgrade(&sessions),
            HostRef::Saved(HostId::parse("web").unwrap()),
            Arc::clone(&source) as Arc<dyn AgentEventSource>,
            Watched::default(),
            JOURNAL_RETRY,
            Arc::default(),
        ));
        pass(std::time::Duration::ZERO).await;
        assert_eq!(opens(), 1);
        // The waits are 5, 10, 20, 40 s: after each the count goes up by one, and
        // not before.
        let mut expected = 1;
        for wait in [5_u64, 10, 20, 40, 80, 160, 300, 300] {
            pass(std::time::Duration::from_secs(wait - 1)).await;
            assert_eq!(opens(), expected, "not yet after {wait} s");
            pass(std::time::Duration::from_secs(2)).await;
            expected += 1;
            assert_eq!(opens(), expected, "reopened after {wait} s");
        }
        task.abort();

        // A stream that lasts 40 s was a working one: the wait starts again.
        let source = Arc::new(Ends {
            opens: std::sync::atomic::AtomicUsize::new(0),
            lasts: std::time::Duration::from_secs(40),
        });
        let task = tokio::spawn(read_journal(
            Arc::downgrade(&sessions),
            HostRef::Saved(HostId::parse("web").unwrap()),
            Arc::clone(&source) as Arc<dyn AgentEventSource>,
            Watched::default(),
            JOURNAL_RETRY,
            Arc::default(),
        ));
        pass(std::time::Duration::ZERO).await;
        assert_eq!(source.opens.load(Ordering::SeqCst), 1);
        // It ends at 40 s; the wait after it is 5 s (not 10, 20, ...).
        for round in 2..=4 {
            pass(std::time::Duration::from_secs(40)).await;
            pass(std::time::Duration::from_secs(4)).await;
            assert_eq!(source.opens.load(Ordering::SeqCst), round - 1, "{round}");
            pass(std::time::Duration::from_secs(2)).await;
            assert_eq!(source.opens.load(Ordering::SeqCst), round, "{round}");
        }
        task.abort();
    }

    /// What one scripted stream does next.
    enum Act {
        /// Bytes, ready at once.
        Bytes(Vec<u8>),
        /// The next bytes come after the clock moved.
        Later,
        /// The stream ends.
        End,
    }

    /// Streams that do what a script says, one script per open, and the
    /// positions each open was asked for.
    #[derive(Default)]
    struct Scripted {
        scripts: Mutex<Vec<Vec<Act>>>,
        froms: Mutex<Vec<Option<tauminus_domain::agent_journal::Position>>>,
    }

    struct ScriptedStream(Vec<Act>);

    impl tauminus_app::ports::JournalStream for ScriptedStream {
        fn next(&mut self) -> BoxFuture<'_, Result<Option<Vec<u8>>, EventSourceError>> {
            Box::pin(async move {
                loop {
                    if self.0.is_empty() {
                        // A script that ran out leaves the stream open.
                        std::future::pending::<()>().await;
                    }
                    match self.0.remove(0) {
                        Act::Bytes(bytes) => return Ok(Some(bytes)),
                        Act::Later => {
                            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                        }
                        Act::End => return Ok(None),
                    }
                }
            })
        }
    }

    impl AgentEventSource for Scripted {
        fn open<'a>(
            &'a self,
            _host: &'a HostRef,
            from: Option<tauminus_domain::agent_journal::Position>,
        ) -> BoxFuture<'a, Result<Box<dyn tauminus_app::ports::JournalStream>, EventSourceError>>
        {
            self.froms.lock().unwrap().push(from);
            let mut scripts = self.scripts.lock().unwrap();
            let script = (!scripts.is_empty()).then(|| scripts.remove(0));
            Box::pin(async move {
                script
                    .map(|script| {
                        Box::new(ScriptedStream(script))
                            as Box<dyn tauminus_app::ports::JournalStream>
                    })
                    .ok_or_else(|| EventSourceError::Failed("the script is over".into()))
            })
        }
    }

    const START: &str = "{\"start\":\"continue\"}\n";
    const HEADER: &str = "{\"generation\":1,\"created_ms\":1}\n";

    fn event_line(agent: &LaunchToken, seq: u64, event: &str) -> String {
        format!("{{\"agent\":\"{agent}\",\"seq\":{seq},\"ms\":5,\"event\":\"{event}\"}}\n")
    }

    /// A reader of the journal of `web` over `source`, and the one record it
    /// feeds: the record of the launch `agent`, which the reader watches.
    fn journal_world(
        source: &Arc<Scripted>,
    ) -> (Arc<AgentSessions>, LaunchToken, tokio::task::JoinHandle<()>) {
        use tauminus_domain::{RuntimeId, RuntimeInstance};
        let sessions = Arc::new(AgentSessions::new(
            Arc::new(Offline("hosts are not readable".into())),
            Arc::new(SessionManager::new(SessionConfig::default())),
            || HostTime(1),
        ));
        let web = HostRef::Saved(HostId::parse("web").unwrap());
        let agent = LaunchToken::from_bytes([7; 16]);
        sessions
            .discovered(
                SessionKey::new(
                    web.clone(),
                    RuntimeInstance::tmux(1, 1_700_000_000),
                    RuntimeId::parse("$1").unwrap(),
                ),
                Some(agent.clone()),
                None,
                None,
            )
            .unwrap();
        let watched = Watched::default();
        watched.watch(agent.clone());
        let task = tokio::spawn(read_journal(
            Arc::downgrade(&sessions),
            web,
            Arc::clone(source) as Arc<dyn AgentEventSource>,
            watched,
            JOURNAL_RETRY,
            Arc::default(),
        ));
        (sessions, agent, task)
    }

    fn shown(sessions: &AgentSessions) -> (Activity, bool, bool) {
        let row = sessions.rows().remove(0);
        (
            row.state.activity(),
            row.state.is_stale(),
            row.tracking.hooks,
        )
    }

    /// The batch and the end of the stream come in the one poll that opened it:
    /// the lines are applied once, and the next stream is asked for the
    /// position after them. A consumer started by a task that notices the open
    /// would start after the end, and the lines would be lost with the
    /// position past them.
    #[tokio::test(start_paused = true)]
    async fn a_short_batch_and_the_end_of_the_stream_in_one_poll_are_applied_once() {
        use tauminus_domain::agent_journal::Position;
        use tauminus_domain::agent_status::Activity;
        let source = Arc::new(Scripted::default());
        let (sessions, agent, task) = journal_world(&source);
        let batch = [
            START.to_owned(),
            HEADER.to_owned(),
            event_line(&agent, 1, "SessionStart"),
            event_line(&agent, 2, "PermissionRequest"),
        ]
        .concat();
        let after = u64::try_from(
            HEADER.len()
                + event_line(&agent, 1, "SessionStart").len()
                + event_line(&agent, 2, "PermissionRequest").len(),
        )
        .unwrap();
        source.scripts.lock().unwrap().extend([
            vec![Act::Bytes(batch.into_bytes()), Act::End],
            vec![
                Act::Bytes(START.as_bytes().to_vec()),
                Act::Bytes(event_line(&agent, 3, "UserPromptSubmit").into_bytes()),
            ],
        ]);

        pass(std::time::Duration::ZERO).await;

        // Both lines were applied: the prompt shows, stale for the stream that
        // ended, which marks a gap that the next line ends.
        assert_eq!(shown(&sessions), (Activity::NeedsInput, true, false));
        assert_eq!(source.froms.lock().unwrap().len(), 1);
        pass(std::time::Duration::from_secs(6)).await;
        // The second stream was asked for the position after the applied lines,
        // and its line applies.
        assert_eq!(
            source.froms.lock().unwrap()[1],
            Some(Position {
                generation: 1,
                offset: after
            })
        );
        assert_eq!(shown(&sessions), (Activity::Working, false, true));
        task.abort();
    }

    /// A stream that ends before it passes anything: the consumer starts and
    /// ends with it, the rows say no hooks are read, and the next open starts
    /// from nowhere.
    #[tokio::test(start_paused = true)]
    async fn the_end_of_a_stream_before_any_batch_is_applied_as_an_end_and_reopens_from_the_start()
    {
        use tauminus_domain::agent_status::Activity;
        let source = Arc::new(Scripted::default());
        let (sessions, agent, task) = journal_world(&source);
        source.scripts.lock().unwrap().extend([
            vec![Act::End],
            vec![
                Act::Bytes(START.as_bytes().to_vec()),
                Act::Bytes(HEADER.as_bytes().to_vec()),
                Act::Bytes(event_line(&agent, 1, "UserPromptSubmit").into_bytes()),
            ],
        ]);

        pass(std::time::Duration::ZERO).await;
        let (_, stale, hooks) = shown(&sessions);
        assert!(stale && !hooks);
        pass(std::time::Duration::from_secs(6)).await;

        assert_eq!(source.froms.lock().unwrap().as_slice(), [None, None]);
        assert_eq!(shown(&sessions), (Activity::Working, false, true));
        task.abort();
    }

    /// A line split over two reads, with the clock moving between them, and
    /// the end right after the second.
    #[tokio::test(start_paused = true)]
    async fn a_batch_split_across_polls_is_applied_whole() {
        use tauminus_domain::agent_status::Activity;
        let source = Arc::new(Scripted::default());
        let (sessions, agent, task) = journal_world(&source);
        let line = event_line(&agent, 1, "PermissionRequest");
        let (head, tail) = line.split_at(20);
        source.scripts.lock().unwrap().push(vec![
            Act::Bytes(format!("{START}{HEADER}{head}").into_bytes()),
            Act::Later,
            Act::Bytes(tail.as_bytes().to_vec()),
            Act::End,
        ]);

        pass(std::time::Duration::ZERO).await;
        // Half a line is nothing yet.
        assert!(shown(&sessions).2);
        pass(std::time::Duration::from_millis(60)).await;

        assert_eq!(shown(&sessions).0, Activity::NeedsInput);
        task.abort();
    }

    /// The readers of a host go with the host: when its link status channel
    /// closes (the host was removed), the journal reader is stopped, which drops
    /// its open stream and so asks the helper to stop.
    #[test]
    fn a_host_removed_stops_its_journal_reader_and_its_stream() {
        use tauminus_app::host_links::LinkStatus;
        let hosts = tauri::async_runtime::block_on(tauminus_app::helper_host::helper_hosts("web"));
        hosts.host.install_helper();
        let _feed = hosts.host.next_journal();
        let (app, _scratch, _tmux, _events) = app_over("agent-journal-removed", &hosts);
        let _inside = tauri::async_runtime::handle().inner().enter();
        let state = tauri::Manager::state::<AgentsState>(&app);
        let (status, link) = tokio::sync::watch::channel(LinkStatus::Idle);
        let host = HostRef::Saved(hosts.id.clone());
        // A row of the host, which outlives the host's removal.
        let key = SessionKey::new(
            host.clone(),
            RuntimeInstance::tmux(4242, 1_700_000_000),
            RuntimeId::parse("$21").unwrap(),
        );
        state
            .sessions
            .restored(
                key.clone(),
                LaunchToken::from_bytes([21; 16]),
                launch_pane(210),
                None,
            )
            .unwrap();
        tauri::async_runtime::block_on(start_feeds(
            &state.sessions,
            &state.sources,
            &state.feeds,
            &host,
            link,
        ));
        for _ in 0..200 {
            if hosts.host.record(|s| s.journals.len() == 1) {
                break;
            }
            std::thread::park_timeout(std::time::Duration::from_millis(25));
        }
        assert_eq!(
            hosts.host.record(|s| s.journals.len()),
            1,
            "a stream is open"
        );
        assert_eq!(hosts.host.record(|s| s.terminated), 0);
        // The reader waits for data and the row says hooks are read.
        tauri::async_runtime::block_on(row_where(&state.sessions, |row| row.tracking.hooks));
        drop(status);
        for _ in 0..200 {
            if hosts.host.record(|s| s.terminated == 1) {
                break;
            }
            std::thread::park_timeout(std::time::Duration::from_millis(25));
        }
        assert_eq!(
            hosts.host.record(|s| s.terminated),
            1,
            "the helper was asked to stop"
        );
        // The row stays listed, stale, and no longer says hooks are read, though the
        // reader's task was aborted while it waited: its end ran all the same.
        let shown = tauri::async_runtime::block_on(row_where(&state.sessions, |row| {
            !row.tracking.hooks && row.state.is_stale()
        }));
        assert_eq!(shown.key, key);
        assert!(
            !shown
                .tracking
                .describe()
                .starts_with("Hook events are read")
        );
        // No new stream follows: the reader is gone.
        std::thread::park_timeout(std::time::Duration::from_millis(150));
        assert_eq!(hosts.host.record(|s| s.journals.len()), 1);
    }

    /// The attack on the journal, end to end: a program that holds the launch key
    /// appends a Stop numbered `u64::MAX`. It must not freeze the launch: the real
    /// permission request after it still reaches the row, which says it needs input.
    #[test]
    fn a_forged_journal_number_does_not_hide_a_permission_prompt_from_the_row() {
        use tauminus_app::ports::TerminalEvent;
        let hosts = tauri::async_runtime::block_on(tauminus_app::helper_host::helper_hosts("web"));
        hosts.host.install_helper();
        let feed = hosts.host.next_journal();
        let (app, _scratch, tmux, events) = app_over("agent-journal-forged", &hosts);
        let _inside = tauri::async_runtime::handle().inner().enter();
        let started = call(&app, "agent_start", start_request("claude-code", "web-app")).unwrap();
        link_is_up(&app);
        call(&app, "agent_list", json!({ "onEvent": "__CHANNEL__:1" })).unwrap();
        wait_for(&events, |seen| !seen.is_empty());
        wait_for(&events, |_| {
            last_row(&events, &started).is_some_and(|row| {
                row["tracked"]
                    .as_str()
                    .is_some_and(|text| text.starts_with("Hook events are read"))
            })
        });
        let agent = tmux.starts.lock().unwrap().last().cloned().unwrap().1.agent;
        let line = |seq: u64, event: &str| {
            format!("{{\"agent\":\"{agent}\",\"seq\":{seq},\"ms\":5,\"event\":\"{event}\"}}\n")
        };
        let lines = [
            "{\"start\":\"continue\"}\n".to_owned(),
            "{\"generation\":1,\"created_ms\":1}\n".to_owned(),
            line(1, "SessionStart"),
            // The forged line, then the real permission request.
            line(u64::MAX, "Stop"),
            line(2, "PermissionRequest"),
        ];
        for text in lines {
            feed.try_send(TerminalEvent::Output(text.into_bytes()))
                .unwrap();
        }
        wait_for(&events, |_| {
            last_row(&events, &started).is_some_and(|row| row["activity"] == "needsInput")
        });
        let row = last_row(&events, &started).unwrap();
        assert_eq!(row["source"], "hook");
        assert_eq!(row["inputKind"], "permission");
    }

    /// A detached reader misses 5000 events, a rotation removes them, and it
    /// reconnects with a restart of the journal: the retained permission request,
    /// numbered far above the bound, lands on the row, which says it needs input.
    /// Without a break a jump of that size is still refused: the forged
    /// `u64::MAX` case does not freeze the launch.
    #[test]
    fn a_reader_that_missed_thousands_of_events_resyncs_at_the_restart_and_shows_the_prompt() {
        use tauminus_app::ports::TerminalEvent;
        let hosts = tauri::async_runtime::block_on(tauminus_app::helper_host::helper_hosts("web"));
        hosts.host.install_helper();
        let first = hosts.host.next_journal();
        let (app, _scratch, tmux, events) = app_over("agent-journal-resync", &hosts);
        let _inside = tauri::async_runtime::handle().inner().enter();
        let started = call(&app, "agent_start", start_request("claude-code", "web-app")).unwrap();
        link_is_up(&app);
        call(&app, "agent_list", json!({ "onEvent": "__CHANNEL__:1" })).unwrap();
        wait_for(&events, |seen| !seen.is_empty());
        wait_for(&events, |_| {
            last_row(&events, &started).is_some_and(|row| {
                row["tracked"]
                    .as_str()
                    .is_some_and(|text| text.starts_with("Hook events are read"))
            })
        });
        let agent = tmux.starts.lock().unwrap().last().cloned().unwrap().1.agent;
        let line = |seq: u64, event: &str| {
            format!("{{\"agent\":\"{agent}\",\"seq\":{seq},\"ms\":5,\"event\":\"{event}\"}}\n")
        };
        let send = |feed: &tokio::sync::mpsc::Sender<TerminalEvent>, lines: &[String]| {
            for text in lines {
                feed.try_send(TerminalEvent::Output(text.clone().into_bytes()))
                    .unwrap();
            }
        };
        send(
            &first,
            &[
                "{\"start\":\"continue\"}\n".to_owned(),
                "{\"generation\":1,\"created_ms\":1}\n".to_owned(),
                line(1, "SessionStart"),
                line(2, "UserPromptSubmit"),
                // Without a break: a jump of thousands, and the forged number.
                line(5002, "PermissionRequest"),
                line(u64::MAX, "Stop"),
            ],
        );
        wait_for(&events, |_| {
            last_row(&events, &started).is_some_and(|row| row["activity"] == "working")
        });
        std::thread::park_timeout(std::time::Duration::from_millis(100));
        assert_eq!(
            last_row(&events, &started).unwrap()["activity"],
            "working",
            "no break: the jump is refused"
        );

        // The stream ends. The journal restarts at the next one: the lines in
        // between are gone, and the first retained line is a permission request.
        let second = hosts.host.next_journal();
        send(
            &second,
            &[
                "{\"start\":\"restart\"}\n".to_owned(),
                "{\"generation\":5,\"created_ms\":1}\n".to_owned(),
                line(5001, "PermissionRequest"),
            ],
        );
        first.try_send(TerminalEvent::Lost).unwrap();
        wait_for(&events, |_| {
            last_row(&events, &started).is_some_and(|row| row["activity"] == "needsInput")
        });
        let row = last_row(&events, &started).unwrap();
        assert_eq!(row["inputKind"], "permission");
        assert_eq!(row["source"], "hook");
    }

    /// With no helper on the host, or one that is not this app's, there is no
    /// hook in the launch, no journal is opened, nothing of the helper is run
    /// from a path that was not verified, and the row says why.
    #[test]
    fn a_host_with_no_usable_helper_has_no_hook_no_journal_and_says_why() {
        for (name, say) in [
            ("absent", None),
            ("another version", Some("tauminus-guard 9.9.9 protocol 1\n")),
            (
                "another protocol",
                Some("tauminus-guard 0.0.0 protocol 7\n"),
            ),
        ] {
            let hosts =
                tauri::async_runtime::block_on(tauminus_app::helper_host::helper_hosts("web"));
            if let Some(line) = say {
                hosts.host.install_helper();
                hosts.host.say_version(line);
            }
            let _unused = hosts.host.next_journal();
            let (app, _scratch, tmux, events) =
                app_over(&format!("agent-no-helper-{name}"), &hosts);
            let _inside = tauri::async_runtime::handle().inner().enter();
            let started =
                call(&app, "agent_start", start_request("claude-code", "web-app")).unwrap();
            assert_eq!(hook_of(&tmux), None, "{name}: no hook is planned");
            call(&app, "agent_list", json!({ "onEvent": "__CHANNEL__:1" })).unwrap();
            wait_for(&events, |seen| !seen.is_empty());
            let row = last_row(&events, &started).unwrap();
            assert!(
                row["tracked"]
                    .as_str()
                    .unwrap()
                    .starts_with("Hook events are not read: no helper on this host;"),
                "{name}: {row}"
            );
            std::thread::park_timeout(std::time::Duration::from_millis(100));
            assert!(
                hosts.host.record(|s| s.journals.is_empty()),
                "{name}: no stream"
            );
            // At most the version was asked of a file that passed the checks.
            let runs = hosts.host.record(|state| {
                state
                    .execs
                    .iter()
                    .filter(|c| c.contains("tauminus-guard") && !c.contains("version"))
                    .count()
            });
            assert_eq!(runs, 0, "{name}");
        }
    }

    /// With no helper known there is no hook in the launch and no journal is
    /// read, and the row says why, not just that hooks are not read.
    #[test]
    fn a_host_with_no_helper_says_its_hooks_are_not_read_and_why() {
        let (app, _scratch, tmux, events) = app("agent-no-helper");
        let started = call(&app, "agent_start", start_request("claude-code", "web-app")).unwrap();
        let launch = tmux.starts.lock().unwrap().last().cloned().unwrap().1;
        assert!(
            !launch.argv.iter().any(|word| word == "--settings"),
            "no hook is planned: {:?}",
            launch.argv
        );
        call(&app, "agent_list", json!({ "onEvent": "__CHANNEL__:1" })).unwrap();
        wait_for(&events, |seen| !seen.is_empty());
        let row = last_row(&events, &started).unwrap();
        assert!(
            row["tracked"]
                .as_str()
                .unwrap()
                .starts_with("Hook events are not read: no helper on this host;"),
            "{row}"
        );
    }

    /// The first half of the attach of an agent session, as the attach
    /// command wires it: a stream of the session manager flagged as an agent's
    /// with the sink the command gives it, running, not yet enrolled. Returns
    /// what feeds the host side, the session id and the sink's handle.
    fn begin_agent_stream<S: tauminus_app::ports::OutputSink>(
        app: &tauri::App<tauri::test::MockRuntime>,
        inner: S,
    ) -> (
        tokio::sync::mpsc::Sender<tauminus_app::ports::TerminalEvent>,
        tauminus_domain::SessionId,
        Arc<tauminus_app::agents::StreamHandle>,
    ) {
        use tauminus_app::ports::TerminalStream;
        let state = tauri::Manager::state::<AgentsState>(app);
        let manager = tauri::Manager::state::<Arc<SessionManager>>(app);
        let (to_app, from_host) = tokio::sync::mpsc::channel(64);
        let (input, _input) = tokio::sync::mpsc::channel(8);
        let (sink, stream_id) = state.sessions.sink(inner);
        let session = manager.attach(
            manager.reserve().unwrap(),
            TerminalStream {
                input,
                events: from_host,
                terminator: Box::new(Nothing),
            },
            sink,
            tauminus_domain::SessionMeta {
                agent: true,
                ..tauminus_domain::SessionMeta::local()
            },
        );
        stream_id.set(session).unwrap();
        (to_app, session, stream_id)
    }

    /// The second half: reserves the stream of `key` and joins it, as the pane
    /// stream of a control client does once its tag is vouched for.
    fn enroll_agent_stream(
        app: &tauri::App<tauri::test::MockRuntime>,
        key: &SessionKey,
        session: tauminus_domain::SessionId,
        stream_id: &tauminus_app::agents::StreamHandle,
    ) {
        let state = tauri::Manager::state::<AgentsState>(app);
        let slot = state.sessions.reserve(key).unwrap();
        state
            .sessions
            .stream_started(
                slot,
                session,
                stream_id,
                &*state.screens,
                TerminalSize::new(100, 30).unwrap(),
            )
            .unwrap();
    }

    /// The attach of an agent session, both halves.
    fn attach_agent_stream(
        app: &tauri::App<tauri::test::MockRuntime>,
        key: &SessionKey,
    ) -> (
        tokio::sync::mpsc::Sender<tauminus_app::ports::TerminalEvent>,
        tauminus_domain::SessionId,
    ) {
        let (to_app, session, stream_id) = begin_agent_stream(app, Quiet);
        enroll_agent_stream(app, key, session, &stream_id);
        (to_app, session)
    }

    /// The lifecycle an attach of an agent session gives its record, as the
    /// attach command wires it: the row shows the stream attached, what the
    /// pane shows (a supported screen rule) becomes its status, and when the
    /// stream ends the row stays, detached and stale. The agent's output goes
    /// through the real session pump and the real screen model.
    #[test]
    fn an_attached_agent_stream_sets_status_from_its_screen_and_keeps_the_row_when_it_ends() {
        use tauminus_app::ports::TerminalEvent;
        let (app, _scratch, _tmux, events) = app("agent-stream");
        // The session pump runs on the app's own runtime.
        let _inside = tauri::async_runtime::handle().inner().enter();
        let started = call(&app, "agent_start", start_request("claude-code", "web-app")).unwrap();
        link_is_up(&app);
        let key =
            SessionKey::try_from(serde_json::from_value::<AgentKeyView>(started.clone()).unwrap())
                .unwrap();
        call(&app, "agent_list", json!({ "onEvent": "__CHANNEL__:1" })).unwrap();
        let seen = wait_for(&events, |seen| !seen.is_empty());
        let row = |event: &Value| event["kind"] == "row" && event["row"]["key"] == started;
        assert_eq!(seen[0]["rows"][0]["activity"], "unknown");
        assert_eq!(seen[0]["rows"][0]["attached"], false);

        let state = tauri::Manager::state::<AgentsState>(&app);
        let manager = tauri::Manager::state::<Arc<SessionManager>>(&app);
        let (to_app, session) = attach_agent_stream(&app, &key);
        let seen = wait_for(&events, |seen| {
            seen.iter().any(|e| row(e) && e["row"]["attached"] == true)
        });
        assert!(seen.iter().any(|e| row(e) && e["row"]["attached"] == true));

        // The pane shows what a screen rule of the agent matches: working.
        to_app
            .try_send(TerminalEvent::Output(
                "\u{2733} Thinking\u{2026} (esc to interrupt)\r\n"
                    .as_bytes()
                    .to_vec(),
            ))
            .unwrap();
        let seen = wait_for(&events, |seen| {
            seen.iter()
                .any(|e| row(e) && e["row"]["activity"] == "working")
        });
        let working = seen
            .iter()
            .rfind(|e| row(e) && e["row"]["activity"] == "working")
            .unwrap();
        assert_eq!(working["row"]["source"], "screen");
        assert_eq!(working["row"]["attached"], true);
        // The list says what reads: the screen, not "nothing reports".
        let tracked = working["row"]["tracked"].as_str().unwrap();
        assert!(
            tracked.starts_with(
                "Hook events are not read: no helper on this host; the screen of the pane stream is read"
            ),
            "{tracked}"
        );

        // The stream ends: the row stays, detached and not fresh.
        manager.close(session).unwrap();
        let seen = wait_for(&events, |seen| {
            seen.iter()
                .any(|e| row(e) && e["row"]["attached"] == false && e["row"]["stale"] == true)
        });
        assert!(!seen.iter().any(|e| e["kind"] == "removed"));
        assert_eq!(state.sessions.rows().len(), 1);
        // Detached, nothing reads its pane any more, and it says so.
        let detached = seen
            .iter()
            .rfind(|e| row(e) && e["row"]["attached"] == false)
            .unwrap();
        assert!(
            detached["row"]["tracked"].as_str().unwrap().starts_with(
                "Hook events are not read: no helper on this host; its screen is read only through a pane stream"
            ),
            "{detached}"
        );
    }

    /// Output from the pane reaches the status only through the terminal
    /// stream, so a program that prints OSC 7501 can forge a report. With a
    /// permission prompt on screen the row stays Needs input and the send
    /// gate stays shut, whatever the forged report says; a genuine report
    /// when no prompt shows still sets the status (module rule 8 of
    /// `agent_status`, ADR 0038).
    #[test]
    fn a_forged_osc_report_does_not_hide_a_permission_prompt_from_the_row_or_the_gate() {
        use tauminus_app::ports::TerminalEvent;
        let (app, _scratch, _tmux, events) = app("agent-forged-osc");
        let _inside = tauri::async_runtime::handle().inner().enter();
        let started = call(&app, "agent_start", start_request("claude-code", "web-app")).unwrap();
        link_is_up(&app);
        let key =
            SessionKey::try_from(serde_json::from_value::<AgentKeyView>(started.clone()).unwrap())
                .unwrap();
        call(&app, "agent_list", json!({ "onEvent": "__CHANNEL__:1" })).unwrap();
        wait_for(&events, |seen| !seen.is_empty());
        let row = |event: &Value| event["kind"] == "row" && event["row"]["key"] == started;
        let state = tauri::Manager::state::<AgentsState>(&app);
        let (to_app, session) = attach_agent_stream(&app, &key);

        // A genuine report, no prompt on screen: the status is set.
        let osc = |state: &str| {
            TerminalEvent::Output(
                format!("\u{1b}]7501;state={state}:app=claude-code\u{1b}\\").into_bytes(),
            )
        };
        to_app.try_send(osc("idle")).unwrap();
        wait_for(&events, |seen| {
            seen.iter()
                .any(|e| row(e) && e["row"]["activity"] == "idle")
        });
        // The gate does not name a prompt. It may still say Stale: the host
        // monitor of this fake host can mark the row at any moment.
        let first = state.sessions.gate(&[session]);
        assert!(first.skipped.iter().all(|skip| matches!(
            skip.refusal,
            tauminus_domain::agent_gate::Refusal::Stale
                | tauminus_domain::agent_gate::Refusal::Advisory
        )));

        // The prompt of a tool permission appears.
        to_app
            .try_send(TerminalEvent::Output(
                "Do you want to proceed?\r\n \u{276f} 1. Yes\r\n   2. No\r\n\r\n Esc to cancel\r\n"
                    .as_bytes()
                    .to_vec(),
            ))
            .unwrap();
        wait_for(&events, |seen| {
            seen.iter()
                .any(|e| row(e) && e["row"]["activity"] == "needsInput")
        });

        // A program prints each report that could say the agent is free.
        for forged in ["idle", "working", "done", "error", "clear"] {
            let mark = events.lock().unwrap().len();
            to_app.try_send(osc(forged)).unwrap();
            // The report is read: the same chunk then a probe the rules see
            // after it has been through the pump, in output order.
            to_app
                .try_send(TerminalEvent::Output(b"\x1b[24;1H".to_vec()))
                .unwrap();
            std::thread::park_timeout(std::time::Duration::from_millis(300));
            let seen = events.lock().unwrap().clone();
            assert!(
                !seen[mark..]
                    .iter()
                    .any(|e| row(e) && e["row"]["activity"] != "needsInput"),
                "{forged}: {:?}",
                &seen[mark..]
            );
            let gated = state.sessions.gate(&[session]);
            assert!(gated.allowed.is_empty(), "{forged}");
            assert_eq!(gated.skipped.len(), 1, "{forged}");
            assert_eq!(
                gated.skipped[0].refusal,
                tauminus_domain::agent_gate::Refusal::NeedsInput,
                "{forged}"
            );
        }
    }

    /// The pane's first output is the full redraw of the screen. It comes
    /// while the attach is still being wired, before the record shows the
    /// stream, and the screen model has to read it all: a prompt that was
    /// already up when the user attached is a prompt the gate knows.
    #[test]
    fn a_prompt_already_on_the_pane_when_the_stream_is_enrolled_reaches_the_row_and_the_gate() {
        use tauminus_app::ports::TerminalEvent;
        let (app, _scratch, _tmux, events) = app("agent-first-redraw");
        let _inside = tauri::async_runtime::handle().inner().enter();
        let started = call(&app, "agent_start", start_request("claude-code", "web-app")).unwrap();
        link_is_up(&app);
        let key =
            SessionKey::try_from(serde_json::from_value::<AgentKeyView>(started.clone()).unwrap())
                .unwrap();
        call(&app, "agent_list", json!({ "onEvent": "__CHANNEL__:1" })).unwrap();
        wait_for(&events, |seen| !seen.is_empty());
        let row = |event: &Value| event["kind"] == "row" && event["row"]["key"] == started;
        let state = tauri::Manager::state::<AgentsState>(&app);

        let (to_app, session, stream_id) = begin_agent_stream(&app, Quiet);
        // The redraw arrives first, and the attach takes a while to finish.
        to_app
            .try_send(TerminalEvent::Output(
                "\u{1b}[2J\u{1b}[HDo you want to proceed?\r\n \u{276f} 1. Yes\r\n   2. No\r\n\r\n Esc to cancel\r\n"
                    .as_bytes()
                    .to_vec(),
            ))
            .unwrap();
        std::thread::park_timeout(std::time::Duration::from_millis(200));
        enroll_agent_stream(&app, &key, session, &stream_id);
        wait_for(&events, |seen| {
            seen.iter()
                .any(|e| row(e) && e["row"]["activity"] == "needsInput")
        });
        let gated = state.sessions.gate(&[session]);
        assert_eq!(gated.skipped.len(), 1);
        assert_eq!(
            gated.skipped[0].refusal,
            tauminus_domain::agent_gate::Refusal::NeedsInput
        );
    }

    /// Tags that name a launch the records do not vouch for: the right key with
    /// a pane pid the record was not launched with, the right key in another
    /// pane, the same key said for another host, for another tmux server, and a
    /// key no record has.
    fn forged_launches(launch: &tauminus_app::PaneLaunch) -> [tauminus_app::PaneLaunch; 5] {
        let other_host = HostRef::Saved(HostId::parse("elsewhere").unwrap());
        [
            // The right key and a pane pid the record was not launched with.
            tauminus_app::PaneLaunch {
                pane: LaunchPane {
                    id: PaneId(10),
                    pid: 1,
                },
                ..launch.clone()
            },
            // The right key in another pane.
            tauminus_app::PaneLaunch {
                pane: launch_pane(20),
                ..launch.clone()
            },
            // The key of this record, said on another host.
            tauminus_app::PaneLaunch {
                server: SessionKey::new(
                    other_host,
                    launch.server.instance.clone(),
                    launch.server.runtime_id.clone(),
                ),
                ..launch.clone()
            },
            // The same host on another tmux server.
            tauminus_app::PaneLaunch {
                server: SessionKey::new(
                    launch.server.host.clone(),
                    RuntimeInstance::tmux(1, 1),
                    launch.server.runtime_id.clone(),
                ),
                ..launch.clone()
            },
            // A key no record has.
            tauminus_app::PaneLaunch {
                agent: LaunchToken::from_bytes([9; 16]),
                ..launch.clone()
            },
        ]
    }

    /// A pane an agent was launched in comes into another session of the same
    /// server (`break-pane`) and a control client shows it in a stream of its
    /// own. The pane's tag made that stream an agent's stream (no fill). What the
    /// tag names is checked against the records: the stream joins the original
    /// agent's record, becomes its current stream, its screen feeds the row, and
    /// the end of the stream the record had before is no business of the new one.
    #[test]
    fn a_moved_agent_pane_joins_the_original_record_and_its_prompt_shows_in_the_list() {
        use tauminus_app::ports::TerminalEvent;
        let (app, _scratch, tmux, events) = app("agent-moved-pane");
        let _inside = tauri::async_runtime::handle().inner().enter();
        let started = call(&app, "agent_start", start_request("claude-code", "web-app")).unwrap();
        link_is_up(&app);
        let key =
            SessionKey::try_from(serde_json::from_value::<AgentKeyView>(started.clone()).unwrap())
                .unwrap();
        call(&app, "agent_list", json!({ "onEvent": "__CHANNEL__:1" })).unwrap();
        wait_for(&events, |seen| !seen.is_empty());
        let row = |event: &Value| event["kind"] == "row" && event["row"]["key"] == started;
        let state = tauri::Manager::state::<AgentsState>(&app);
        let manager = tauri::Manager::state::<Arc<SessionManager>>(&app);
        let agent = tmux.starts.lock().unwrap().last().cloned().unwrap().1.agent;
        let launch = tauminus_app::PaneLaunch {
            server: key.clone(),
            agent,
            pane: launch_pane(10),
        };

        // The agent's own stream, attached the usual way.
        let (_old_feed, old, _) = {
            let (feed, session, stream_id) = begin_agent_stream(&app, Quiet);
            enroll_agent_stream(&app, &key, session, &stream_id);
            (feed, session, stream_id)
        };
        wait_for(&events, |seen| {
            seen.iter().any(|e| row(e) && e["row"]["attached"] == true)
        });
        let records = state.sessions.rows().len();

        // The tag matrix: each of these leaves the stream an agent's stream, no
        // password fill, and joined to nothing. No record is made from any of them.
        let forged = forged_launches(&launch);
        for (n, bad) in forged.into_iter().map(Some).chain([None]).enumerate() {
            let (feed, stray, stream_id) = begin_agent_stream(&app, Quiet);
            let held = hold_for_enrolment(&manager, stray).unwrap();
            state.enroll_launch(
                bad,
                stray,
                &stream_id,
                TerminalSize::new(100, 30).unwrap(),
                &held,
            );
            assert!(manager.meta(stray).unwrap().agent, "{n}");
            assert_eq!(state.sessions.rows().len(), records, "{n}");
            // Still the old stream the record shows.
            let shown = state.sessions.rows().remove(0);
            assert_eq!(shown.attached, Some(old), "{n}");
            drop(feed);
            manager.close(stray).unwrap();
        }

        // The pane the tag names: its stream joins the original record.
        let (feed, moved, stream_id) = begin_agent_stream(&app, Quiet);
        // As the attach command does, before anything is asked of the host.
        let held = hold_for_enrolment(&manager, moved).unwrap();
        feed.try_send(TerminalEvent::Output(
            "\u{1b}[2J\u{1b}[HDo you want to proceed?\r\n \u{276f} 1. Yes\r\n   2. No\r\n\r\n Esc to cancel\r\n"
                .as_bytes()
                .to_vec(),
        ))
        .unwrap();
        std::thread::park_timeout(std::time::Duration::from_millis(200));
        state.enroll_launch(
            Some(launch),
            moved,
            &stream_id,
            TerminalSize::new(100, 30).unwrap(),
            &held,
        );
        assert_eq!(state.sessions.rows().len(), records, "no second record");
        assert_eq!(state.sessions.rows()[0].attached, Some(moved));
        // The prompt on the moved pane shows in the list, and the gate refuses it.
        wait_for(&events, |seen| {
            seen.iter()
                .any(|e| row(e) && e["row"]["activity"] == "needsInput")
        });
        let gated = state.sessions.gate(&[moved]);
        assert_eq!(
            gated.skipped[0].refusal,
            tauminus_domain::agent_gate::Refusal::NeedsInput
        );
        // The stream the record had was closed for the new one, and what it
        // reports of its end changes nothing: the new stream stays attached.
        assert!(manager.meta(old).is_err(), "the replaced stream is closed");
        std::thread::park_timeout(std::time::Duration::from_millis(100));
        assert_eq!(state.sessions.rows()[0].attached, Some(moved));
        // Fill is refused for the pane whatever the records said.
        assert!(manager.meta(moved).unwrap().agent);
        drop(feed);
    }

    /// A sink that keeps what it is shown.
    #[derive(Clone, Default)]
    struct Seen(Arc<Mutex<Vec<u8>>>);

    impl Seen {
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
        }
    }

    impl tauminus_app::ports::OutputSink for Seen {
        fn send_output(&self, batch: Vec<u8>) -> Result<(), tauminus_app::ports::SinkClosed> {
            self.0.lock().unwrap().extend(batch);
            Ok(())
        }
        fn send_exit(&self, _code: Option<u32>) {}
    }

    const PROMPT: &str = "\u{1b}[2J\u{1b}[HDo you want to proceed?\r\n \u{276f} 1. Yes\r\n   2. No\r\n\r\n Esc to cancel\r\n";

    /// The record R of the agent session A, its launch token, and the use case.
    struct Moved {
        key_a: SessionKey,
        agent: LaunchToken,
    }

    impl Moved {
        /// The tag read of the agent's pane, as the session `server` says it.
        fn its_pane(&self, server: &SessionKey) -> tauminus_app::PaneLaunch {
            tauminus_app::PaneLaunch {
                server: server.clone(),
                agent: self.agent.clone(),
                pane: launch_pane(10),
            }
        }

        /// Another session on the same server.
        fn other(&self, id: &str) -> SessionKey {
            SessionKey::new(
                self.key_a.host.clone(),
                self.key_a.instance.clone(),
                RuntimeId::parse(id).unwrap(),
            )
        }
    }

    fn started_agent(
        app: &tauri::App<tauri::test::MockRuntime>,
        tmux: &Tmux,
        events: &Events,
    ) -> Moved {
        let started = call(app, "agent_start", start_request("claude-code", "web-app")).unwrap();
        link_is_up(app);
        let key_a =
            SessionKey::try_from(serde_json::from_value::<AgentKeyView>(started).unwrap()).unwrap();
        call(app, "agent_list", json!({ "onEvent": "__CHANNEL__:1" })).unwrap();
        wait_for(events, |seen| !seen.is_empty());
        let agent = tmux.starts.lock().unwrap().last().cloned().unwrap().1.agent;
        Moved { key_a, agent }
    }

    /// Waits for what a sink shows to hold `text`.
    fn shows(seen: &Seen, text: &str) {
        for _ in 0..100 {
            if seen.text().contains(text) {
                return;
            }
            std::thread::park_timeout(std::time::Duration::from_millis(10));
        }
        panic!("never shown: {text}");
    }

    /// A tmux client on a PTY shows whichever window of its session is selected,
    /// which the user can change at any time, so its screen is never the agent's
    /// pane's. The agent waits in window 1 while a shell window is selected in the
    /// PTY of the same session: the PTY feeds nothing, owns nothing, and what the
    /// shell shows never becomes the record's status. Its stream is an agent's
    /// still (no fill) and its output is shown at once.
    #[test]
    fn a_pty_that_shows_a_shell_window_feeds_nothing_into_the_agent_record() {
        use tauminus_domain::agent_status::Activity;
        let (app, _scratch, tmux, events) = app("agent-pty-shell-window");
        let _inside = tauri::async_runtime::handle().inner().enter();
        let agent = started_agent(&app, &tmux, &events);
        let state = tauri::Manager::state::<AgentsState>(&app);
        let manager = tauri::Manager::state::<Arc<SessionManager>>(&app);
        assert!(state.sessions.is_agent(&agent.key_a));

        // The session holds the agent's pane (window 1) and the PTY shows window 2.
        let seen = Seen::default();
        let (shell_feed, pty, _stream) = begin_agent_stream(&app, seen.clone());
        release_pty(&manager, pty);
        shell_feed
            .try_send(tauminus_app::ports::TerminalEvent::Output(
                PROMPT.as_bytes().to_vec(),
            ))
            .unwrap();
        shows(&seen, "Do you want to proceed");
        std::thread::park_timeout(std::time::Duration::from_millis(200));
        let rows = state.sessions.rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].attached, None, "the PTY joined nothing");
        assert_ne!(rows[0].state.activity(), Activity::NeedsInput);
        // The row says so: the screen is read only through a pane stream.
        let tracked = rows[0].tracking.describe();
        assert!(
            tracked.contains("its screen is read only through a pane stream"),
            "{tracked}"
        );
        assert!(manager.meta(pty).unwrap().agent, "no fill into it");
    }

    /// Pane-bound evidence has precedence, in either registration order, and a
    /// window of the agent linked into another session and shown by a fresh PTY
    /// feeds nothing and replaces nothing: the pane stream of the control client
    /// is the record's current stream, and its prompt is the record's status.
    #[test]
    fn the_pane_stream_stays_current_whatever_order_a_pty_registers_in() {
        use tauminus_app::ports::TerminalEvent;
        use tauminus_domain::agent_status::Activity;
        let (app, _scratch, tmux, events) = app("agent-pane-first");
        let _inside = tauri::async_runtime::handle().inner().enter();
        let agent = started_agent(&app, &tmux, &events);
        let state = tauri::Manager::state::<AgentsState>(&app);
        let manager = tauri::Manager::state::<Arc<SessionManager>>(&app);
        let size = TerminalSize::new(100, 30).unwrap();
        let (key_b, key_c) = (agent.other("$9"), agent.other("$10"));
        let register_pty = |_session: &SessionKey| {
            let (feed, pty, _stream) = begin_agent_stream(&app, Quiet);
            release_pty(&manager, pty);
            (feed, pty)
        };

        // A PTY registers before the pane stream is there: it owns nothing.
        let (_first_feed, first) = register_pty(&agent.key_a);
        assert_eq!(state.sessions.rows()[0].attached, None);

        // The pane stream of the control client enrols, with the prompt on it.
        let (pane_feed, pane, pane_stream) = begin_agent_stream(&app, Quiet);
        let held = hold_for_enrolment(&manager, pane).unwrap();
        pane_feed
            .try_send(TerminalEvent::Output(PROMPT.as_bytes().to_vec()))
            .unwrap();
        state.enroll_launch(
            Some(agent.its_pane(&key_b)),
            pane,
            &pane_stream,
            size,
            &held,
        );
        assert_eq!(state.sessions.rows()[0].attached, Some(pane));
        wait_for(&events, |seen| {
            seen.iter().any(|e| {
                e["kind"] == "row"
                    && e["row"]["attached"] == true
                    && e["row"]["activity"] == "needsInput"
            })
        });

        // Fresh PTYs register after it: the same session, and a session the agent's
        // window is linked into. Neither replaces the pane stream.
        let (c_feed, in_c) = register_pty(&key_c);
        let (a_feed, in_a) = register_pty(&agent.key_a);
        for feed in [&c_feed, &a_feed] {
            feed.try_send(TerminalEvent::Output(
                "\u{1b}[2J\u{1b}[H$ ready\r\n".as_bytes().to_vec(),
            ))
            .unwrap();
        }
        std::thread::park_timeout(std::time::Duration::from_millis(300));
        let row = state.sessions.rows().remove(0);
        assert_eq!(row.attached, Some(pane), "the pane stream stays current");
        assert!(manager.meta(pane).is_ok(), "and open");
        assert_eq!(
            row.state.activity(),
            Activity::NeedsInput,
            "its prompt stands"
        );
        for pty in [first, in_c, in_a] {
            assert!(manager.meta(pty).unwrap().agent, "each PTY is protected");
        }
        assert_eq!(state.sessions.rows().len(), 1);
    }

    /// The agent's own created-by-start session attaches in control mode, and each
    /// pane it shows is a stream of its own. The agent's pane, told by its launch
    /// tag, joins the record through the held tap: the screen it showed first is
    /// replayed and its prompt shows in the list with no journal helper. A shell
    /// window of the same session is not the agent's pane (no tag): it joins
    /// nothing, and what it shows never becomes the record's status. Both streams are
    /// agent streams, so no fill goes into either.
    #[test]
    fn the_agent_s_own_session_joins_through_its_pane_stream_and_a_shell_window_does_not() {
        use tauminus_app::ports::TerminalEvent;
        let (app, _scratch, tmux, events) = app("agent-own-session");
        let _inside = tauri::async_runtime::handle().inner().enter();
        let agent = started_agent(&app, &tmux, &events);
        let state = tauri::Manager::state::<AgentsState>(&app);
        let manager = tauri::Manager::state::<Arc<SessionManager>>(&app);
        let size = TerminalSize::new(100, 30).unwrap();
        let row = |event: &Value| event["kind"] == "row" && event["row"]["attached"] == true;

        // Window 1: the agent's pane, with a prompt already up when it is shown.
        let (pane_feed, pane, pane_stream) = begin_agent_stream(&app, Quiet);
        let held = hold_for_enrolment(&manager, pane).unwrap();
        pane_feed
            .try_send(TerminalEvent::Output(PROMPT.as_bytes().to_vec()))
            .unwrap();
        std::thread::park_timeout(std::time::Duration::from_millis(100));
        state.enroll_launch(
            Some(agent.its_pane(&agent.key_a)),
            pane,
            &pane_stream,
            size,
            &held,
        );
        wait_for(&events, |seen| {
            seen.iter()
                .any(|e| row(e) && e["row"]["activity"] == "needsInput")
        });
        assert_eq!(state.sessions.rows()[0].attached, Some(pane));

        // Window 2: a shell. No tag, so no record: nothing joins, and its output is
        // not the status.
        let (shell_feed, shell, shell_stream) = begin_agent_stream(&app, Quiet);
        let shell_held = hold_for_enrolment(&manager, shell).unwrap();
        shell_feed
            .try_send(TerminalEvent::Output(
                "\u{1b}[2J\u{1b}[H\u{2733} Thinking\u{2026} (esc to interrupt)\r\n"
                    .as_bytes()
                    .to_vec(),
            ))
            .unwrap();
        state.enroll_launch(None, shell, &shell_stream, size, &shell_held);
        std::thread::park_timeout(std::time::Duration::from_millis(300));
        let rows = state.sessions.rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].attached,
            Some(pane),
            "the pane stream stays the row's"
        );
        assert_eq!(rows[0].state.activity(), Activity::NeedsInput);
        assert!(manager.meta(pane).unwrap().agent && manager.meta(shell).unwrap().agent);
    }

    /// After a restart nothing was started or resumed in this run: attaching a
    /// surviving marked session makes the bare row, and the same step registers the
    /// host's link watcher and starts the row from the current link state. A
    /// link that is down makes it stale at once, and it stays listed; a PTY's end
    /// is no part of this, since a PTY owns nothing.
    #[test]
    fn a_restored_row_has_link_tracking_and_starts_from_the_current_link_state() {
        let (app, _scratch, _tmux, events) = app("agent-restart-link");
        let _inside = tauri::async_runtime::handle().inner().enter();
        let state = tauri::Manager::state::<AgentsState>(&app);
        let hosts = tauri::Manager::state::<crate::hosts::Hosts>(&app);
        let links = tauri::Manager::state::<Arc<crate::host_links::SavedLinks>>(&app);
        let web = HostId::parse("web").unwrap();
        let key = SessionKey::new(
            HostRef::Saved(web.clone()),
            RuntimeInstance::tmux(4242, 1_700_000_000),
            RuntimeId::parse("$41").unwrap(),
        );
        let launch = tauminus_app::PaneLaunch {
            server: key.clone(),
            agent: LaunchToken::from_bytes([41; 16]),
            pane: launch_pane(410),
        };
        assert_eq!(state.sessions.rows(), [], "nothing was started in this run");
        assert_eq!(state.watching.len(), 0);

        tauri::async_runtime::block_on(state.restore(
            &hosts,
            &links,
            &key,
            Some(&launch.agent),
            std::slice::from_ref(&launch),
            None,
        ));

        // The link watcher is registered with the row, with no agent started.
        assert!(state.watching.contains(&web));
        let rows = state.sessions.rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].key, key);
        // The host cannot be reached in this run (nothing listens at its address): the
        // link watcher sees the link lost, or the row started from that state, and
        // the row is stale and stays listed. Without the watcher it would stay
        // fresh for good.
        for _ in 0..400 {
            if state.sessions.rows()[0].state.is_stale() {
                break;
            }
            std::thread::park_timeout(std::time::Duration::from_millis(25));
        }
        assert!(
            state.sessions.rows()[0].state.is_stale(),
            "a link loss marks the restored row stale"
        );
        call(&app, "agent_list", json!({ "onEvent": "__CHANNEL__:1" })).unwrap();
        wait_for(&events, |seen| !seen.is_empty());
        let listed = events.lock().unwrap()[0]["rows"][0].clone();
        assert_eq!(listed["stale"], true);

        // A session that does not qualify makes no row and registers nothing new.
        let other = SessionKey::new(
            HostRef::Saved(web),
            key.instance.clone(),
            RuntimeId::parse("$42").unwrap(),
        );
        tauri::async_runtime::block_on(state.restore(&hosts, &links, &other, None, &[], None));
        assert_eq!(state.sessions.rows().len(), 1);
    }

    /// After a restart the journal reader's set of launch keys is empty, and no agent
    /// was started in this run. Attaching a surviving marked session verifies its
    /// key (the session's marker and a pane's tag agree) and adds it to the set
    /// before the host's journal is read: a hook line of that key updates the row,
    /// and a line of any other key is dropped and makes no row.
    #[test]
    fn a_restored_row_reads_the_hook_lines_of_its_verified_key_and_no_other() {
        use tauminus_app::ports::TerminalEvent;
        let hosts = tauri::async_runtime::block_on(tauminus_app::helper_host::helper_hosts("web"));
        hosts.host.install_helper();
        let feed = hosts.host.next_journal();
        let (app, _scratch, _tmux, events) = app_over("agent-restored-journal", &hosts);
        let _inside = tauri::async_runtime::handle().inner().enter();
        let state = tauri::Manager::state::<AgentsState>(&app);
        let hosts_state = tauri::Manager::state::<crate::hosts::Hosts>(&app);
        let links = tauri::Manager::state::<Arc<crate::host_links::SavedLinks>>(&app);
        let key = SessionKey::new(
            HostRef::Saved(HostId::parse("web").unwrap()),
            RuntimeInstance::tmux(4242, 1_700_000_000),
            RuntimeId::parse("$61").unwrap(),
        );
        let mine = LaunchToken::from_bytes([61; 16]);
        let other = LaunchToken::from_bytes([62; 16]);
        let launch = tauminus_app::PaneLaunch {
            server: key.clone(),
            agent: mine.clone(),
            pane: launch_pane(610),
        };
        assert!(
            !state.sources.watched.contains(&mine),
            "empty after a restart"
        );

        tauri::async_runtime::block_on(state.restore(
            &hosts_state,
            &links,
            &key,
            Some(&mine),
            std::slice::from_ref(&launch),
            None,
        ));
        assert!(state.sources.watched.contains(&mine));
        assert!(!state.sources.watched.contains(&other));

        call(&app, "agent_list", json!({ "onEvent": "__CHANNEL__:1" })).unwrap();
        wait_for(&events, |seen| !seen.is_empty());
        let key_json =
            json!({ "hostId": "web", "instance": "tmux:4242:1700000000", "runtimeId": "$61" });
        wait_for(&events, |_| {
            last_row(&events, &key_json).is_some_and(|row| {
                row["tracked"]
                    .as_str()
                    .is_some_and(|text| text.starts_with("Hook events are read"))
            })
        });
        let line = |agent: &LaunchToken, seq: u64, event: &str| {
            format!("{{\"agent\":\"{agent}\",\"seq\":{seq},\"ms\":5,\"event\":\"{event}\"}}\n")
        };
        for text in [
            "{\"start\":\"continue\"}\n".to_owned(),
            "{\"generation\":1,\"created_ms\":1}\n".to_owned(),
            line(&other, 1, "PermissionRequest"),
            line(&mine, 1, "SessionStart"),
            line(&mine, 2, "PermissionRequest"),
        ] {
            feed.try_send(TerminalEvent::Output(text.into_bytes()))
                .unwrap();
        }
        wait_for(&events, |_| {
            last_row(&events, &key_json).is_some_and(|row| row["activity"] == "needsInput")
        });
        let row = last_row(&events, &key_json).unwrap();
        assert_eq!(row["source"], "hook");
        assert_eq!(row["inputKind"], "permission");
        assert_eq!(state.sessions.rows().len(), 1, "no row for the other key");
    }

    /// A locator that finds the helper only once the link is up, and counts its
    /// probes.
    #[derive(Default)]
    struct GatedHelper {
        up: std::sync::atomic::AtomicBool,
        probes: std::sync::atomic::AtomicUsize,
    }

    impl HelperLocator for GatedHelper {
        fn path<'a>(&'a self, _: &'a HostRef) -> BoxFuture<'a, Option<String>> {
            self.probes.fetch_add(1, Ordering::SeqCst);
            let up = self.up.load(Ordering::SeqCst);
            Box::pin(async move { up.then(|| "/home/me/guard".to_owned()) })
        }
    }

    /// An agent runtime whose start gives the session and the launch it was
    /// told: the retry of a start that finds the session a restart restored.
    struct Fixed(AgentStarted);

    impl AgentRuntime for Fixed {
        fn start<'a>(
            &'a self,
            _: &'a AgentStart,
        ) -> BoxFuture<'a, Result<AgentStarted, AgentRuntimeError>> {
            let started = self.0.clone();
            Box::pin(async move { Ok(started) })
        }
        fn cancel<'a>(
            &'a self,
            _: &'a SessionKey,
            _: Option<AgentCli>,
            _: Option<LaunchPane>,
            _: Option<&'a LaunchToken>,
        ) -> BoxFuture<'a, Result<(), AgentRuntimeError>> {
            Box::pin(async { Ok(()) })
        }
        fn reconcile_one<'a>(
            &'a self,
            _: &'a HostRef,
        ) -> BoxFuture<'a, Result<Option<Reconciled>, AgentRuntimeError>> {
            Box::pin(async { Ok(None) })
        }
        fn host_removed(&self, _: &HostRef) {}
        fn locate_pane<'a>(
            &'a self,
            _: &'a SessionKey,
            _: Option<&'a LaunchToken>,
        ) -> BoxFuture<'a, Result<Option<LaunchPane>, AgentRuntimeError>> {
            Box::pin(async { Ok(None) })
        }
    }

    /// A pane attached while its agent was unknown (a restored row has no CLI)
    /// reads its screen with no rules. The retry of the start that finds the same
    /// launch gives the row its CLI, and the pane's screen worker is told: with
    /// the real pump and the real screen model, the permission prompt that shows
    /// next is needs-input, with no new attach. The row keeps its stream and the
    /// status it had.
    #[tokio::test]
    async fn a_start_that_supplies_the_cli_of_an_attached_restored_row_reaches_its_screen_worker() {
        a_start_supplies_the_cli_of_an_attached_row(false).await;
    }

    /// The same for the bare row a second launch with a known key leaves (a
    /// session listed without its launch key): the start that adopts the session
    /// fills the row, and tells the pane's worker.
    #[tokio::test]
    async fn a_start_that_adopts_an_attached_bare_row_reaches_its_screen_worker() {
        a_start_supplies_the_cli_of_an_attached_row(true).await;
    }

    async fn a_start_supplies_the_cli_of_an_attached_row(bare: bool) {
        use tauminus_app::ports::TerminalEvent;
        use tauminus_domain::agent_status::Activity;
        let manager = Arc::new(SessionManager::new(SessionConfig::default()));
        let web = HostRef::Saved(HostId::parse("web").unwrap());
        let key = SessionKey::new(
            web.clone(),
            RuntimeInstance::tmux(4242, 1_700_000_000),
            RuntimeId::parse("$61").unwrap(),
        );
        let agent = LaunchToken::from_bytes([61; 16]);
        let sessions = Arc::new(AgentSessions::new(
            Arc::new(Fixed(AgentStarted {
                key: key.clone(),
                agent: agent.clone(),
                conversation: None,
                pane: Some(launch_pane(610)),
            })),
            Arc::clone(&manager),
            || HostTime(1_700_000_000_000),
        ));
        let screens = tauminus_agents::AgentScreens::new(
            tauminus_agents::rules::RuleBook::built_in(),
            tokio::runtime::Handle::current(),
        );
        if bare {
            sessions.discovered(key.clone(), None, None, None).unwrap();
        } else {
            sessions
                .restored(key.clone(), agent.clone(), launch_pane(610), None)
                .unwrap();
        }

        // The pane's stream attaches in control mode with the agent unknown.
        let (to_app, from_host) = tokio::sync::mpsc::channel(64);
        let (input, _input) = tokio::sync::mpsc::channel(8);
        let (sink, handle) = sessions.sink(Quiet);
        let session = manager.attach(
            manager.reserve().unwrap(),
            tauminus_app::ports::TerminalStream {
                input,
                events: from_host,
                terminator: Box::new(Nothing),
            },
            sink,
            tauminus_domain::SessionMeta {
                agent: true,
                ..tauminus_domain::SessionMeta::local()
            },
        );
        handle.set(session).unwrap();
        sessions
            .stream_started(
                sessions.reserve(&key).unwrap(),
                session,
                &handle,
                &screens,
                TerminalSize::new(100, 30).unwrap(),
            )
            .unwrap();
        assert_eq!(sessions.rows()[0].cli, None);
        assert_eq!(sessions.rows()[0].attached, Some(session));
        // The pane shows a permission prompt. Its agent is unknown, so there
        // are no rules to read it with: the status stays what it was.
        to_app
            .send(TerminalEvent::Output(PROMPT.as_bytes().to_vec()))
            .await
            .unwrap();
        assert_eq!(sessions.rows()[0].state.activity(), Activity::Unknown);

        // The start's retry finds the same launch and supplies the CLI. The
        // screen worker is told, evaluates the screen it already holds with the
        // CLI's rules, and the prompt is read with no new output and no attach.
        let started = sessions
            .start(StartRequest {
                host: web.clone(),
                cli: AgentCli::ClaudeCode,
                args: Vec::new(),
                project: None,
                folder: None,
                executable: None,
            })
            .await
            .unwrap();
        assert_eq!(started, key);
        let row = row_where(&sessions, |row| {
            row.state.activity() == Activity::NeedsInput
        })
        .await;
        assert_eq!(row.cli, Some(AgentCli::ClaudeCode));
        assert_eq!(row.state.activity(), Activity::NeedsInput);
        assert_eq!(
            row.attached,
            Some(session),
            "the same stream, not attached again"
        );
        assert_eq!(sessions.rows().len(), 1);
        assert!(manager.meta(session).is_ok(), "and open");
    }

    /// A helper probe that is running when the link drops and returns: the first
    /// connection's probe finds nothing, the second one's finds the helper.
    struct SlowHelper {
        release: tokio::sync::Notify,
        /// Given each time a probe begins.
        probed: tokio::sync::Notify,
        up: std::sync::atomic::AtomicBool,
        probes: std::sync::atomic::AtomicUsize,
    }

    impl HelperLocator for SlowHelper {
        fn path<'a>(&'a self, _: &'a HostRef) -> BoxFuture<'a, Option<String>> {
            let n = self.probes.fetch_add(1, Ordering::SeqCst);
            self.probed.notify_one();
            Box::pin(async move {
                if n == 1 {
                    // The probe of the first usable connection: that connection
                    // dies under it, so it finds nothing.
                    self.release.notified().await;
                    return None;
                }
                self.up
                    .load(Ordering::SeqCst)
                    .then(|| "/home/me/guard".to_owned())
            })
        }
    }

    /// The probe of a connection that dies under it is not the last word: the
    /// link that drops and returns while it runs is probed again, though the watch
    /// coalesces the two changes into one.
    #[tokio::test]
    async fn a_link_that_drops_and_returns_during_the_probe_is_probed_again() {
        use tauminus_app::host_links::{IncompleteState, LinkStatus};
        let sessions = Arc::new(AgentSessions::new(
            Arc::new(Offline("hosts are not readable".into())),
            Arc::new(SessionManager::new(SessionConfig::default())),
            || HostTime(1),
        ));
        let web = HostRef::Saved(HostId::parse("web").unwrap());
        let helper = Arc::new(SlowHelper {
            release: tokio::sync::Notify::new(),
            probed: tokio::sync::Notify::new(),
            up: std::sync::atomic::AtomicBool::new(false),
            probes: std::sync::atomic::AtomicUsize::new(0),
        });
        let source = Arc::new(Scripted::default());
        let sources = Arc::new(Sources {
            process: None,
            process_every: PROCESS_EVERY,
            helper: Arc::clone(&helper) as Arc<dyn HelperLocator>,
            journal: Some(Arc::clone(&source) as Arc<dyn AgentEventSource>),
            journal_retry: JOURNAL_RETRY,
            watched: Watched::default(),
        });
        let feeds = Arc::default();
        let (link, status) = tokio::sync::watch::channel(LinkStatus::Connecting);
        let usable = || {
            LinkStatus::StateUnavailable(IncompleteState {
                reason: "state is being read".into(),
                tmux: None,
            })
        };
        let relink = spawn_relink(
            Arc::clone(&sessions),
            Arc::clone(&sources),
            Arc::clone(&feeds),
            web.clone(),
            status.clone(),
        );
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        start_feeds(&sessions, &sources, &feeds, &web, status.clone()).await;
        assert_eq!(helper.probes.load(Ordering::SeqCst), 1);
        // Connection 1 comes up: the relink task probes (blocked).
        link.send(usable()).unwrap();
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        assert_eq!(helper.probes.load(Ordering::SeqCst), 2);
        // While that probe is running the link drops and a second connection comes up.
        link.send(LinkStatus::Reconnecting {
            attempt: 1,
            retry_at_ms: 0,
            reason: "the link stopped answering".into(),
            class: tauminus_domain::ConnectionErrorClass::Timeout,
        })
        .unwrap();
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        link.send(usable()).unwrap();
        helper.up.store(true, Ordering::SeqCst);
        helper.release.notify_one();
        // The third probe begins: the second connection is probed (the helper is
        // there now). The signal is the probe's own start.
        while helper.probes.load(Ordering::SeqCst) < 3 {
            reached(&helper.probed).await;
        }
        assert_eq!(
            helper.probes.load(Ordering::SeqCst),
            3,
            "the second connection is probed (helper is there now)"
        );
        relink.abort();
    }

    /// A source that cannot be opened until the link is up.
    struct Linked {
        up: std::sync::atomic::AtomicBool,
        opens: std::sync::atomic::AtomicUsize,
    }

    impl AgentEventSource for Linked {
        fn open<'a>(
            &'a self,
            _host: &'a HostRef,
            _from: Option<tauminus_domain::agent_journal::Position>,
        ) -> BoxFuture<'a, Result<Box<dyn tauminus_app::ports::JournalStream>, EventSourceError>>
        {
            let up = self.up.load(Ordering::SeqCst);
            if up {
                self.opens.fetch_add(1, Ordering::SeqCst);
            }
            Box::pin(async move {
                if up {
                    Ok(Box::new(ScriptedStream(vec![]))
                        as Box<dyn tauminus_app::ports::JournalStream>)
                } else {
                    Err(EventSourceError::NotConnected)
                }
            })
        }
    }

    /// A journal reader that waited out a long outage opens its stream soon after
    /// the link returns: a link that is down is not a failure that lengthens the
    /// wait.
    #[tokio::test(start_paused = true)]
    async fn a_reader_opens_soon_after_a_long_outage_ends() {
        let sessions = Arc::new(AgentSessions::new(
            Arc::new(Offline("hosts are not readable".into())),
            Arc::new(SessionManager::new(SessionConfig::default())),
            || HostTime(1),
        ));
        let source = Arc::new(Linked {
            up: std::sync::atomic::AtomicBool::new(false),
            opens: std::sync::atomic::AtomicUsize::new(0),
        });
        let task = tokio::spawn(read_journal(
            Arc::downgrade(&sessions),
            HostRef::Saved(HostId::parse("web").unwrap()),
            Arc::clone(&source) as Arc<dyn AgentEventSource>,
            Watched::default(),
            JOURNAL_RETRY,
            Arc::default(),
        ));
        pass(std::time::Duration::ZERO).await;
        // The link is down for 40 minutes.
        for _ in 0..8 {
            pass(std::time::Duration::from_secs(300)).await;
        }
        source.up.store(true, Ordering::SeqCst);
        // The link is back (the relink task would call start_feeds, which leaves a
        // running reader alone). How long until the stream is open?
        let mut waited = 0;
        while source.opens.load(Ordering::SeqCst) == 0 && waited < 400 {
            pass(std::time::Duration::from_secs(1)).await;
            waited += 1;
        }
        assert!(waited <= 30, "opened {waited} s after the link returned");
        task.abort();
    }

    /// A reader that waits long between two streams (the host refused the last
    /// one) opens at once when the link comes up and the feeds are driven again.
    #[tokio::test(start_paused = true)]
    async fn a_waiting_reader_opens_when_the_feeds_are_driven_again() {
        let sessions = Arc::new(AgentSessions::new(
            Arc::new(Offline("hosts are not readable".into())),
            Arc::new(SessionManager::new(SessionConfig::default())),
            || HostTime(1),
        ));
        let web = HostRef::Saved(HostId::parse("web").unwrap());
        let source = Arc::new(Ends {
            opens: std::sync::atomic::AtomicUsize::new(0),
            lasts: std::time::Duration::ZERO,
        });
        let sources = Arc::new(Sources {
            process: None,
            process_every: PROCESS_EVERY,
            helper: Arc::new(GatedHelper {
                up: std::sync::atomic::AtomicBool::new(true),
                probes: std::sync::atomic::AtomicUsize::new(0),
            }),
            journal: Some(Arc::clone(&source) as Arc<dyn AgentEventSource>),
            journal_retry: JOURNAL_RETRY,
            watched: Watched::default(),
        });
        let feeds = Arc::default();
        let (_link, status) =
            tokio::sync::watch::channel(tauminus_app::host_links::LinkStatus::Idle);
        start_feeds(&sessions, &sources, &feeds, &web, status.clone()).await;
        pass(std::time::Duration::ZERO).await;
        assert_eq!(source.opens.load(Ordering::SeqCst), 1);
        // The stream ended at once: the reader waits for its next one.
        pass(std::time::Duration::from_secs(1)).await;
        assert_eq!(source.opens.load(Ordering::SeqCst), 1);
        // The link is up again: the feeds are driven, the reader is told.
        start_feeds(&sessions, &sources, &feeds, &web, status).await;
        pass(std::time::Duration::from_secs(1)).await;
        assert_eq!(source.opens.load(Ordering::SeqCst), 2, "no 5 s wait");
    }

    /// A locator that does not answer until it is told to.
    struct Held {
        release: tokio::sync::Notify,
        /// Given when the probe begins.
        started: tokio::sync::Notify,
        probes: std::sync::atomic::AtomicUsize,
    }

    /// A source that says when it was asked to open a stream, and has none.
    struct Asked {
        opens: std::sync::atomic::AtomicUsize,
        opened: tokio::sync::Notify,
    }

    impl AgentEventSource for Asked {
        fn open<'a>(
            &'a self,
            _: &'a HostRef,
            _: Option<tauminus_domain::agent_journal::Position>,
        ) -> BoxFuture<'a, Result<Box<dyn tauminus_app::ports::JournalStream>, EventSourceError>>
        {
            self.opens.fetch_add(1, Ordering::SeqCst);
            self.opened.notify_one();
            Box::pin(async { Err(EventSourceError::NotConnected) })
        }
    }

    impl HelperLocator for Held {
        fn path<'a>(&'a self, _: &'a HostRef) -> BoxFuture<'a, Option<String>> {
            self.probes.fetch_add(1, Ordering::SeqCst);
            self.started.notify_one();
            Box::pin(async move {
                self.release.notified().await;
                Some("/home/me/guard".to_owned())
            })
        }
    }

    /// A locator whose first probe waits to be released and finds no helper (its
    /// connection is gone by then), and whose later probes find it.
    struct Staggered {
        calls: std::sync::atomic::AtomicUsize,
        first_began: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }

    impl HelperLocator for Staggered {
        fn path<'a>(&'a self, _: &'a HostRef) -> BoxFuture<'a, Option<String>> {
            let first = self.calls.fetch_add(1, Ordering::SeqCst) == 0;
            if first {
                self.first_began.notify_one();
            }
            Box::pin(async move {
                if first {
                    self.release.notified().await;
                    None
                } else {
                    Some("/home/me/guard".to_owned())
                }
            })
        }
    }

    /// Two probes in flight that finish out of order: the older one's "no helper"
    /// does not overwrite the newer one's "found", and does not start or stop
    /// anything.
    #[tokio::test]
    async fn a_probe_that_finishes_after_a_newer_one_changes_nothing() {
        let sessions = Arc::new(AgentSessions::new(
            Arc::new(Offline("hosts are not readable".into())),
            Arc::new(SessionManager::new(SessionConfig::default())),
            || HostTime(1),
        ));
        let web = HostRef::Saved(HostId::parse("web").unwrap());
        let key = SessionKey::new(
            web.clone(),
            RuntimeInstance::tmux(4242, 1_700_000_000),
            RuntimeId::parse("$31").unwrap(),
        );
        sessions
            .restored(
                key,
                LaunchToken::from_bytes([31; 16]),
                launch_pane(310),
                None,
            )
            .unwrap();
        let locator = Arc::new(Staggered {
            calls: std::sync::atomic::AtomicUsize::new(0),
            first_began: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        let source = Arc::new(Asked {
            opens: std::sync::atomic::AtomicUsize::new(0),
            opened: tokio::sync::Notify::new(),
        });
        let sources = Arc::new(Sources {
            process: None,
            process_every: PROCESS_EVERY,
            helper: Arc::clone(&locator) as Arc<dyn HelperLocator>,
            journal: Some(Arc::clone(&source) as Arc<dyn AgentEventSource>),
            journal_retry: JOURNAL_RETRY,
            watched: Watched::default(),
        });
        let feeds: Arc<Mutex<std::collections::HashMap<HostId, Feeds>>> = Arc::default();
        let (_link, status) =
            tokio::sync::watch::channel(tauminus_app::host_links::LinkStatus::Idle);
        let older = {
            let (sessions, sources, feeds, web, status) = (
                Arc::clone(&sessions),
                Arc::clone(&sources),
                Arc::clone(&feeds),
                web.clone(),
                status.clone(),
            );
            tokio::spawn(async move {
                start_feeds(&sessions, &sources, &feeds, &web, status).await;
            })
        };
        reached(&locator.first_began).await;
        // The newer probe begins and finishes: the helper is there.
        start_feeds(&sessions, &sources, &feeds, &web, status).await;
        reached(&source.opened).await;
        assert!(!sessions.rows()[0].tracking.no_helper);
        // The older one finishes with "no helper".
        locator.release.notify_one();
        older.await.unwrap();
        assert!(
            !sessions.rows()[0].tracking.no_helper,
            "the older answer did not overwrite the newer"
        );
        assert_eq!(source.opens.load(Ordering::SeqCst), 1);
    }

    /// The restore of a session does not wait for the host: with a locator that
    /// does not answer, it returns at once, the row exists and its key is watched;
    /// the feeds start when the locator answers.
    #[test]
    fn the_restore_does_not_wait_for_the_helper_probe() {
        let (app, _scratch, _tmux, _events) = app("agent-restore-no-wait");
        let _inside = tauri::async_runtime::handle().inner().enter();
        let hosts = tauri::Manager::state::<crate::hosts::Hosts>(&app);
        let links = tauri::Manager::state::<Arc<crate::host_links::SavedLinks>>(&app);
        let helper = Arc::new(Held {
            release: tokio::sync::Notify::new(),
            started: tokio::sync::Notify::new(),
            probes: std::sync::atomic::AtomicUsize::new(0),
        });
        let source = Arc::new(Asked {
            opens: std::sync::atomic::AtomicUsize::new(0),
            opened: tokio::sync::Notify::new(),
        });
        let watched = Watched::default();
        let sessions = Arc::new(AgentSessions::new(
            Arc::new(Offline("hosts are not readable".into())),
            Arc::new(SessionManager::new(SessionConfig::default())),
            || HostTime(1),
        ));
        let state = AgentsState::new(
            Arc::clone(&sessions),
            Arc::new(tauminus_agents::AgentScreens::new(
                tauminus_agents::rules::RuleBook::built_in(),
                tauri::async_runtime::handle().inner().clone(),
            )),
            Sources {
                process: None,
                process_every: PROCESS_EVERY,
                helper: Arc::clone(&helper) as Arc<dyn HelperLocator>,
                journal: Some(Arc::clone(&source) as Arc<dyn AgentEventSource>),
                journal_retry: JOURNAL_RETRY,
                watched: watched.clone(),
            },
        );
        let web = HostRef::Saved(HostId::parse("web").unwrap());
        let key = SessionKey::new(
            web,
            RuntimeInstance::tmux(4242, 1_700_000_000),
            RuntimeId::parse("$51").unwrap(),
        );
        let agent = LaunchToken::from_bytes([51; 16]);
        let launch = tauminus_app::PaneLaunch {
            server: key.clone(),
            agent: agent.clone(),
            pane: launch_pane(510),
        };
        tauri::async_runtime::block_on(async {
            // A restore that waits for the locator never returns: the limit is
            // only the guard that says so.
            tokio::time::timeout(
                std::time::Duration::from_secs(120),
                state.restore(
                    &hosts,
                    &links,
                    &key,
                    Some(&agent),
                    std::slice::from_ref(&launch),
                    None,
                ),
            )
            .await
            .expect("the restore waits for the locator");
        });
        assert_eq!(sessions.rows().len(), 1, "the row exists");
        assert!(watched.contains(&agent), "and its key is watched");
        tauri::async_runtime::block_on(async {
            // The locator is asked, and has not answered: no reader can exist yet.
            reached(&helper.started).await;
            assert_eq!(helper.probes.load(Ordering::SeqCst), 1);
            assert_eq!(source.opens.load(Ordering::SeqCst), 0);
            helper.release.notify_one();
            // The feed starts when the locator answers: its reader asks to open.
            reached(&source.opened).await;
        });
        assert_eq!(source.opens.load(Ordering::SeqCst), 1, "the feed started");
    }

    /// A host the book does not hold gets no link entry, watcher, relink task or
    /// feed from a restore.
    #[test]
    fn a_host_that_is_not_saved_gets_no_watcher_and_no_feed() {
        let (app, _scratch, _tmux, _events) = app("agent-ghost-host");
        let _inside = tauri::async_runtime::handle().inner().enter();
        let state = tauri::Manager::state::<AgentsState>(&app);
        let hosts = tauri::Manager::state::<crate::hosts::Hosts>(&app);
        let links = tauri::Manager::state::<Arc<crate::host_links::SavedLinks>>(&app);
        let ghost = HostId::parse("ghost").unwrap();
        let key = SessionKey::new(
            HostRef::Saved(ghost.clone()),
            RuntimeInstance::tmux(4242, 1_700_000_000),
            RuntimeId::parse("$41").unwrap(),
        );
        let launch = tauminus_app::PaneLaunch {
            server: key.clone(),
            agent: LaunchToken::from_bytes([41; 16]),
            pane: launch_pane(410),
        };
        tauri::async_runtime::block_on(state.restore(
            &hosts,
            &links,
            &key,
            Some(&launch.agent),
            std::slice::from_ref(&launch),
            None,
        ));
        let watching = state.watching.len();
        let relinking = state.relinking.len();
        let feeds = state.feeds.lock().unwrap().len();
        assert_eq!(
            (watching, relinking, feeds),
            (0, 0, 0),
            "a host that is not saved has tasks"
        );
    }

    /// A helper locator that counts its probes and finds the helper, or does not.
    struct CountedHelper {
        probes: std::sync::atomic::AtomicUsize,
        found: bool,
    }

    impl HelperLocator for CountedHelper {
        fn path<'a>(&'a self, _: &'a HostRef) -> BoxFuture<'a, Option<String>> {
            self.probes.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move { self.found.then(|| "/home/me/guard".to_owned()) })
        }
    }

    fn counted_state(
        found: bool,
        journal: Option<Arc<Scripted>>,
    ) -> (AgentsState, Arc<CountedHelper>) {
        let sessions = Arc::new(AgentSessions::new(
            Arc::new(Offline("hosts are not readable".into())),
            Arc::new(SessionManager::new(SessionConfig::default())),
            || HostTime(1),
        ));
        let helper = Arc::new(CountedHelper {
            probes: std::sync::atomic::AtomicUsize::new(0),
            found,
        });
        let state = AgentsState::new(
            sessions,
            Arc::new(tauminus_agents::AgentScreens::new(
                tauminus_agents::rules::RuleBook::built_in(),
                tokio::runtime::Handle::current(),
            )),
            Sources {
                process: None,
                process_every: PROCESS_EVERY,
                helper: Arc::clone(&helper) as Arc<dyn HelperLocator>,
                journal: journal.map(|source| source as Arc<dyn AgentEventSource>),
                journal_retry: JOURNAL_RETRY,
                watched: Watched::default(),
            },
        );
        (state, helper)
    }

    fn usable_link() -> tauminus_app::host_links::LinkStatus {
        tauminus_app::host_links::LinkStatus::StateUnavailable(
            tauminus_app::host_links::IncompleteState {
                reason: "state is being read".into(),
                tmux: None,
            },
        )
    }

    fn lost_link() -> tauminus_app::host_links::LinkStatus {
        tauminus_app::host_links::LinkStatus::Reconnecting {
            attempt: 1,
            retry_at_ms: 0,
            reason: "the link stopped answering".into(),
            class: tauminus_domain::ConnectionErrorClass::Timeout,
        }
    }

    async fn settle_tasks() {
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
    }

    fn web_row_state(state: &AgentsState) -> (HostId, HostRef, SessionKey) {
        let id = HostId::parse("web").unwrap();
        let web = HostRef::Saved(id.clone());
        let key = SessionKey::new(
            web.clone(),
            RuntimeInstance::tmux(4242, 1_700_000_000),
            RuntimeId::parse("$1").unwrap(),
        );
        state
            .sessions
            .restored(
                key.clone(),
                LaunchToken::from_bytes([1; 16]),
                launch_pane(10),
                None,
            )
            .unwrap();
        (id, web, key)
    }

    /// The host is removed and restored with the same id: its link is a new
    /// channel while the old link's watcher still runs. The watcher is registered
    /// for the new link whether the old one is still waiting to see its channel
    /// close (its sender is gone, it has not run) or its channel is still open, and
    /// the old one's end afterwards leaves the new one's registration alone. The loss
    /// of the new link then makes the retained row stale.
    #[tokio::test]
    async fn a_restored_host_is_watched_on_its_new_link_while_the_old_watcher_runs() {
        for old_sender_dropped_first in [true, false] {
            let (state, _helper) = counted_state(false, None);
            let (id, web, key) = web_row_state(&state);
            let (old_link, old_status) = tokio::sync::watch::channel(usable_link());
            state.follow_link(&id, &web, &old_status, 1);
            settle_tasks().await;
            let (new_link, new_status) = tokio::sync::watch::channel(usable_link());
            // The old watcher has not seen the removal when the restore registers.
            let mut old_link = Some(old_link);
            if old_sender_dropped_first {
                old_link.take();
            }
            state.follow_link(&id, &web, &new_status, 2);
            assert_eq!(state.watching.made.load(Ordering::SeqCst), 2);
            // The old watcher ends now, after the replacement was registered.
            old_link.take();
            settle_tasks().await;
            assert!(state.watching.contains(&id));
            assert!(!state.sessions.rows()[0].state.is_stale());
            new_link.send_replace(lost_link());
            settle_tasks().await;
            assert!(
                state
                    .sessions
                    .rows()
                    .iter()
                    .find(|row| row.key == key)
                    .unwrap()
                    .state
                    .is_stale(),
                "the loss of the new link left the row fresh (old sender dropped first: {old_sender_dropped_first})"
            );
        }
    }

    /// The old watcher ends before the restore registers the new one: its end
    /// removed its registration (a host removed and not restored leaves none), and
    /// the new link gets its own.
    #[tokio::test]
    async fn a_watcher_that_ended_before_the_restore_leaves_no_entry_and_the_new_link_is_watched() {
        let (state, _helper) = counted_state(false, None);
        let (id, web, key) = web_row_state(&state);
        let (old_link, old_status) = tokio::sync::watch::channel(usable_link());
        state.follow_link(&id, &web, &old_status, 1);
        settle_tasks().await;
        assert!(state.watching.contains(&id) && state.relinking.contains(&id));
        drop(old_link);
        settle_tasks().await;
        assert!(
            !state.watching.contains(&id),
            "a removed host keeps a watcher entry"
        );
        assert!(
            !state.relinking.contains(&id),
            "a removed host keeps a relink entry"
        );
        let (new_link, new_status) = tokio::sync::watch::channel(usable_link());
        state.follow_link(&id, &web, &new_status, 2);
        settle_tasks().await;
        assert!(!state.sessions.rows()[0].state.is_stale());
        new_link.send_replace(lost_link());
        settle_tasks().await;
        assert!(
            state
                .sessions
                .rows()
                .iter()
                .find(|row| row.key == key)
                .unwrap()
                .state
                .is_stale()
        );
    }

    /// A reconnect is a change of the same link: the watcher and the relink task
    /// that are registered are the ones that stay, and nothing is made again.
    #[tokio::test]
    async fn a_reconnect_of_the_same_link_keeps_its_watcher_and_relink_task() {
        let (state, helper) = counted_state(false, None);
        let (id, web, key) = web_row_state(&state);
        let (link, status) = tokio::sync::watch::channel(usable_link());
        state.follow_link(&id, &web, &status, 1);
        // Another caller of the same link (a second start, an attach) holds a clone.
        state.follow_link(&id, &web, &status.clone(), 1);
        settle_tasks().await;
        link.send_replace(lost_link());
        settle_tasks().await;
        assert!(
            state
                .sessions
                .rows()
                .iter()
                .any(|row| row.key == key && row.state.is_stale())
        );
        link.send_replace(usable_link());
        settle_tasks().await;
        state.follow_link(&id, &web, &status, 1);
        assert_eq!(state.watching.made.load(Ordering::SeqCst), 1);
        assert_eq!(state.relinking.made.load(Ordering::SeqCst), 1);
        assert_eq!((state.watching.len(), state.relinking.len()), (1, 1));
        // The one relink task drove the feeds once for the one rise.
        assert_eq!(helper.probes.load(Ordering::SeqCst), 1);
        link.send_replace(lost_link());
        settle_tasks().await;
        assert!(
            state
                .sessions
                .rows()
                .iter()
                .any(|row| row.key == key && row.state.is_stale())
        );
    }

    /// The relink task is of the link it was made for: with the old one still
    /// running, the restored host's link rising drives the feeds, once.
    #[tokio::test]
    async fn the_relink_task_of_a_restored_host_follows_its_new_link() {
        let (state, helper) = counted_state(false, None);
        let (id, web, _key) = web_row_state(&state);
        let (old_link, old_status) = tokio::sync::watch::channel(lost_link());
        state.follow_link(&id, &web, &old_status, 1);
        settle_tasks().await;
        drop(old_link);
        let (new_link, new_status) = tokio::sync::watch::channel(lost_link());
        state.follow_link(&id, &web, &new_status, 2);
        settle_tasks().await;
        assert!(state.relinking.contains(&id));
        assert_eq!(helper.probes.load(Ordering::SeqCst), 0);
        new_link.send_replace(usable_link());
        settle_tasks().await;
        assert_eq!(helper.probes.load(Ordering::SeqCst), 1);
        assert_eq!(state.relinking.made.load(Ordering::SeqCst), 2);
    }

    /// The feeds are of the link they were started for. A reader that runs for
    /// the old link is ended when the restored host's new link is bound, a late
    /// call for the old link starts nothing, and the new link starts its own. One
    /// that runs for the bound link is left alone.
    #[tokio::test]
    async fn the_feeds_of_a_restored_host_are_started_for_its_new_link() {
        let source = Arc::new(Scripted::default());
        for _ in 0..3 {
            source.scripts.lock().unwrap().push(Vec::new());
        }
        let (state, helper) = counted_state(true, Some(Arc::clone(&source)));
        let (id, web, _key) = web_row_state(&state);
        let (old_link, old_status) = tokio::sync::watch::channel(usable_link());
        state.follow_link(&id, &web, &old_status, 1);
        start_feeds(
            &state.sessions,
            &state.sources,
            &state.feeds,
            &web,
            old_status.clone(),
        )
        .await;
        settle_tasks().await;
        assert_eq!(source.froms.lock().unwrap().len(), 1);
        let running = |state: &AgentsState| {
            state.feeds.lock().unwrap()[&id]
                .journal
                .as_ref()
                .is_some_and(|task| !task.is_finished())
        };
        assert!(running(&state));
        drop(old_link);
        let (_new_link, new_status) = tokio::sync::watch::channel(usable_link());
        state.follow_link(&id, &web, &new_status, 2);
        assert!(
            !running(&state),
            "the old link's reader stands for the new link"
        );
        let probes = helper.probes.load(Ordering::SeqCst);
        start_feeds(
            &state.sessions,
            &state.sources,
            &state.feeds,
            &web,
            old_status,
        )
        .await;
        assert_eq!(
            helper.probes.load(Ordering::SeqCst),
            probes,
            "the old link was probed"
        );
        start_feeds(
            &state.sessions,
            &state.sources,
            &state.feeds,
            &web,
            new_status.clone(),
        )
        .await;
        settle_tasks().await;
        assert_eq!(source.froms.lock().unwrap().len(), 2);
        assert!(running(&state));
        // The same link again: the reader stays and is nudged, not started again.
        start_feeds(
            &state.sessions,
            &state.sources,
            &state.feeds,
            &web,
            new_status,
        )
        .await;
        settle_tasks().await;
        assert_eq!(source.froms.lock().unwrap().len(), 2);
    }

    /// A caller that read the link before the host was removed and restored
    /// arrives after the restored host's link was registered: it changes nothing.
    /// The old link's channel is open or closed, and the callers come in both orders.
    #[tokio::test]
    async fn a_caller_with_the_old_link_does_not_replace_the_current_one() {
        for old_open in [true, false] {
            for stale_first in [true, false] {
                let (state, helper) = counted_state(false, None);
                let (id, web, key) = web_row_state(&state);
                let (old_link, old_status) = tokio::sync::watch::channel(usable_link());
                let (new_link, new_status) = tokio::sync::watch::channel(usable_link());
                let mut old_link = Some(old_link);
                if !old_open {
                    old_link.take();
                }
                if stale_first {
                    state.follow_link(&id, &web, &old_status, 1);
                    settle_tasks().await;
                    state.follow_link(&id, &web, &new_status, 2);
                } else {
                    state.follow_link(&id, &web, &new_status, 2);
                    settle_tasks().await;
                    state.follow_link(&id, &web, &old_status, 1);
                }
                settle_tasks().await;
                old_link.take();
                settle_tasks().await;
                let case = format!("old_open={old_open} stale_first={stale_first}");
                assert!(state.watching.contains(&id), "{case}: no watcher");
                assert!(state.relinking.contains(&id), "{case}: no relink task");
                assert!(!state.sessions.rows()[0].state.is_stale(), "{case}");
                new_link.send_replace(lost_link());
                settle_tasks().await;
                assert!(
                    state
                        .sessions
                        .rows()
                        .iter()
                        .find(|row| row.key == key)
                        .unwrap()
                        .state
                        .is_stale(),
                    "{case}: the loss of the new link left the row fresh"
                );
                // The feeds are bound to the new link: its rise is probed.
                new_link.send_replace(usable_link());
                settle_tasks().await;
                assert_eq!(helper.probes.load(Ordering::SeqCst), 1, "{case}");
            }
        }
    }

    /// A caller for a link whose host was removed and not restored registers no
    /// watcher, relink task or feeds binding for it.
    #[tokio::test]
    async fn a_caller_with_a_dead_link_registers_nothing() {
        let (state, _helper) = counted_state(false, None);
        let (id, web, _key) = web_row_state(&state);
        let (link, status) = tokio::sync::watch::channel(usable_link());
        drop(link);
        state.follow_link(&id, &web, &status, 1);
        settle_tasks().await;
        assert_eq!((state.watching.len(), state.relinking.len()), (0, 0));
        assert_eq!(state.watching.made.load(Ordering::SeqCst), 0);
        assert!(state.feeds.lock().unwrap().is_empty());
    }

    /// A runtime that is shut down cancels the task a registration makes as it
    /// is made: the registration neither deadlocks nor panics.
    #[test]
    fn a_registration_after_the_runtime_shut_down_does_not_deadlock() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let handle = runtime.handle().clone();
        let tasks = LinkTasks::default();
        let id = HostId::parse("web").unwrap();
        drop(runtime);
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _inside = handle.enter();
            tasks.ensure(&id, 1, || tokio::spawn(async {}));
            done.send(tasks.len()).unwrap();
        });
        let left = finished
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the registration is stuck");
        assert_eq!(left, 0, "the cancelled task left its entry");
    }

    /// A cold restore has no shared connection yet: the restore finds no usable
    /// link and the helper locator finds no helper, so no journal reader starts.
    /// The feeds are driven again when the link comes up: the locator probes the
    /// host on the new connection, the reader starts, and a hook line updates the
    /// restored row. A link that never comes up starts nothing.
    #[tokio::test]
    async fn a_host_whose_link_comes_up_after_the_restore_gets_its_journal_then() {
        use tauminus_app::host_links::{IncompleteState, LinkStatus};
        use tauminus_domain::agent_status::Activity;
        let sessions = Arc::new(AgentSessions::new(
            Arc::new(Offline("hosts are not readable".into())),
            Arc::new(SessionManager::new(SessionConfig::default())),
            || HostTime(1),
        ));
        let id = HostId::parse("web").unwrap();
        let web = HostRef::Saved(id.clone());
        let key = SessionKey::new(
            web.clone(),
            RuntimeInstance::tmux(4242, 1_700_000_000),
            RuntimeId::parse("$81").unwrap(),
        );
        let agent = LaunchToken::from_bytes([81; 16]);
        let helper = Arc::new(GatedHelper::default());
        let source = Arc::new(Scripted::default());
        let watched = Watched::default();
        let sources = Arc::new(Sources {
            process: None,
            process_every: PROCESS_EVERY,
            helper: Arc::clone(&helper) as Arc<dyn HelperLocator>,
            journal: Some(Arc::clone(&source) as Arc<dyn AgentEventSource>),
            journal_retry: JOURNAL_RETRY,
            watched: watched.clone(),
        });
        let feeds = Arc::default();
        let (link, status) = tokio::sync::watch::channel(LinkStatus::Connecting);
        sessions
            .restored(key.clone(), agent.clone(), launch_pane(810), None)
            .unwrap();
        watched.watch(agent.clone());
        let lines = format!(
            "{{\"start\":\"continue\"}}\n{{\"generation\":1,\"created_ms\":1}}\n\
             {{\"agent\":\"{agent}\",\"seq\":1,\"ms\":5,\"event\":\"SessionStart\"}}\n\
             {{\"agent\":\"{agent}\",\"seq\":2,\"ms\":6,\"event\":\"PermissionRequest\"}}\n"
        );
        source
            .scripts
            .lock()
            .unwrap()
            .push(vec![Act::Bytes(lines.into_bytes())]);

        // The restore: the link is not usable, so no helper and no reader.
        let relink = spawn_relink(
            Arc::clone(&sessions),
            Arc::clone(&sources),
            Arc::clone(&feeds),
            web.clone(),
            status.clone(),
        );
        start_feeds(&sessions, &sources, &feeds, &web, status.clone()).await;
        assert_eq!(helper.probes.load(Ordering::SeqCst), 1);
        // A link that does not come up starts nothing.
        link.send(LinkStatus::Reconnecting {
            attempt: 1,
            retry_at_ms: 0,
            reason: "the link stopped answering".into(),
            class: tauminus_domain::ConnectionErrorClass::Timeout,
        })
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(helper.probes.load(Ordering::SeqCst), 1);
        assert_eq!(source.froms.lock().unwrap().len(), 0);

        // The shared link connects: the helper is found and the journal read.
        helper.up.store(true, Ordering::SeqCst);
        link.send(LinkStatus::StateUnavailable(IncompleteState {
            reason: "state is being read".into(),
            tmux: None,
        }))
        .unwrap();
        for _ in 0..200 {
            if sessions.rows()[0].state.activity() == Activity::NeedsInput {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert_eq!(helper.probes.load(Ordering::SeqCst), 2);
        assert_eq!(source.froms.lock().unwrap().len(), 1);
        assert_eq!(sessions.rows()[0].state.activity(), Activity::NeedsInput);
        relink.abort();
    }

    /// QA: kept events that straddle a verified break of the journal.
    #[test]
    fn a_restored_agent_whose_kept_events_straddle_a_journal_break_shows_its_prompt() {
        use tauminus_app::ports::TerminalEvent;
        use tauminus_domain::agent_status::Activity;
        let hosts = tauri::async_runtime::block_on(tauminus_app::helper_host::helper_hosts("web"));
        hosts.host.install_helper();
        let feed = hosts.host.next_journal();
        let (app, _scratch, _tmux, _events) = app_over("agent-restored-kept-break", &hosts);
        let _inside = tauri::async_runtime::handle().inner().enter();
        let state = tauri::Manager::state::<AgentsState>(&app);
        let hosts_state = tauri::Manager::state::<crate::hosts::Hosts>(&app);
        let links = tauri::Manager::state::<Arc<crate::host_links::SavedLinks>>(&app);
        let key = |id: &str| {
            SessionKey::new(
                HostRef::Saved(HostId::parse("web").unwrap()),
                RuntimeInstance::tmux(4242, 1_700_000_000),
                RuntimeId::parse(id).unwrap(),
            )
        };
        let token = |byte: u8| LaunchToken::from_bytes([byte; 16]);
        let restore = |id: &str, byte: u8| {
            let key = key(id);
            let launch = tauminus_app::PaneLaunch {
                server: key.clone(),
                agent: token(byte),
                pane: launch_pane(u32::from(byte) * 10),
            };
            tauri::async_runtime::block_on(state.restore(
                &hosts_state,
                &links,
                &key,
                Some(&token(byte)),
                std::slice::from_ref(&launch),
                None,
            ));
            key
        };
        let wait = |key: &SessionKey, activity: Activity| {
            tauri::async_runtime::block_on(row_where(&state.sessions, |row| {
                &row.key == key && row.state.activity() == activity
            }))
        };
        let line = |agent: u8, seq: u64, event: &str| {
            format!(
                "{{\"agent\":\"{}\",\"seq\":{seq},\"ms\":5,\"event\":\"{event}\"}}\n",
                token(agent)
            )
        };
        let send = |text: String| {
            feed.try_send(TerminalEvent::Output(text.into_bytes()))
                .unwrap();
        };
        let a = restore("$71", 71);
        // The reader's stream is open: the rows say hooks are read.
        tauri::async_runtime::block_on(row_where(&state.sessions, |row| row.tracking.hooks));
        // B (unwatched): working at seq 3000, then a verified break (lost lines),
        // then a permission prompt at seq 9000. A's line after, to know it was read.
        send(format!(
            "{{\"start\":\"continue\"}}\n{{\"generation\":1,\"created_ms\":1}}\n{}{}{}{}{}",
            line(72, 3000, "UserPromptSubmit"),
            "{\"start\":\"restart\"}\n{\"generation\":2,\"created_ms\":2}\n",
            line(72, 9000, "PermissionRequest"),
            line(71, 1, "SessionStart"),
            String::from_utf8_lossy(tauminus_domain::agent_journal::CAUGHT_UP),
        ));
        // A's line was read: the reader has passed B's events by then.
        wait(&a, Activity::Idle);
        // B's prompt (seq 9000, after the break) shows as it is restored.
        let b = restore("$72", 72);
        wait(&b, Activity::NeedsInput);
    }

    /// The restored session of a start of this version carries its CLI in the
    /// session's environment, and the restart discovery gives it to the row: the
    /// cancel sends the CLI's key to the pane the row was verified by, and the
    /// permission prompt on the pane is read with the CLI's rules, with no start
    /// retry (there is none after a restart).
    #[test]
    fn a_session_restored_with_its_cli_is_cancelled_and_read_with_its_rules() {
        use tauminus_app::ports::TerminalEvent;
        use tauminus_domain::agent_status::Activity;
        let (app, _scratch, tmux, _events) = app("agent-restored-cli");
        let _inside = tauri::async_runtime::handle().inner().enter();
        let state = tauri::Manager::state::<AgentsState>(&app);
        let manager = tauri::Manager::state::<Arc<SessionManager>>(&app);
        let web = HostRef::Saved(HostId::parse("web").unwrap());
        let key = SessionKey::new(
            web.clone(),
            RuntimeInstance::tmux(4242, 1_700_000_000),
            RuntimeId::parse("$61").unwrap(),
        );
        let agent = LaunchToken::from_bytes([61; 16]);
        let launch = tauminus_app::PaneLaunch {
            server: key.clone(),
            agent: agent.clone(),
            pane: launch_pane(610),
        };
        // The restore of the session, as `restore` does it but for the host's
        // link, which is not under test here: with no watcher and no host monitor
        // nothing marks the host lost or ends a loss while the test runs.
        assert!(state.verify(&key, Some(&agent), std::slice::from_ref(&launch)));
        state.adopt(
            &key,
            Some(&agent),
            std::slice::from_ref(&launch),
            Some(AgentCli::ClaudeCode),
            false,
        );
        let row = state.sessions.rows().remove(0);
        assert_eq!(row.cli, Some(AgentCli::ClaudeCode));
        assert!(!row.tracking.cli_unknown);
        assert!(!row.tracking.describe().contains("view only"));
        // The cancel is the CLI's key, to the pane the row was verified by.
        let key_json =
            json!({ "hostId": "web", "instance": "tmux:4242:1700000000", "runtimeId": "$61" });
        call(&app, "agent_cancel", json!({ "key": key_json })).unwrap();
        {
            let keys = tmux.keys.lock().unwrap();
            assert_eq!(keys.len(), 1);
            assert_eq!(keys[0].1, Some(launch_pane(610)));
            assert_eq!(keys[0].2, CancelKey::Escape);
        }

        // The pane's stream joins the row, with the prompt on it: the worker was
        // made with the CLI the row has, so the prompt is read.
        let (feed, pane, stream) = begin_agent_stream(&app, Quiet);
        let held = hold_for_enrolment(&manager, pane).unwrap();
        feed.try_send(TerminalEvent::Output(PROMPT.as_bytes().to_vec()))
            .unwrap();
        state.enroll_launch(
            Some(launch),
            pane,
            &stream,
            TerminalSize::new(100, 30).unwrap(),
            &held,
        );
        let row = tauri::async_runtime::block_on(row_where(&state.sessions, |row| {
            row.state.activity() == Activity::NeedsInput
        }));
        assert_eq!(row.attached, Some(pane));
    }

    /// A session an earlier version started has no CLI variable: the row has no
    /// CLI and is view only. The cancel is refused with the reason, nothing is
    /// sent, and the row says so.
    #[test]
    fn a_session_restored_without_a_cli_is_view_only_and_says_why() {
        let (app, _scratch, tmux, _events) = app("agent-restored-no-cli");
        let _inside = tauri::async_runtime::handle().inner().enter();
        let state = tauri::Manager::state::<AgentsState>(&app);
        let hosts = tauri::Manager::state::<crate::hosts::Hosts>(&app);
        let links = tauri::Manager::state::<Arc<crate::host_links::SavedLinks>>(&app);
        let key = SessionKey::new(
            HostRef::Saved(HostId::parse("web").unwrap()),
            RuntimeInstance::tmux(4242, 1_700_000_000),
            RuntimeId::parse("$62").unwrap(),
        );
        let agent = LaunchToken::from_bytes([62; 16]);
        let launch = tauminus_app::PaneLaunch {
            server: key.clone(),
            agent: agent.clone(),
            pane: launch_pane(620),
        };
        tauri::async_runtime::block_on(state.restore(
            &hosts,
            &links,
            &key,
            Some(&agent),
            std::slice::from_ref(&launch),
            None,
        ));
        let row = state.sessions.rows().remove(0);
        assert_eq!(row.cli, None);
        assert!(row.tracking.cli_unknown);
        assert!(row.tracking.describe().contains("view only"));
        let key_json =
            json!({ "hostId": "web", "instance": "tmux:4242:1700000000", "runtimeId": "$62" });
        let refused = call(&app, "agent_cancel", json!({ "key": key_json })).unwrap_err();
        assert_eq!(refused["code"], "unsupported");
        assert!(
            refused["message"]
                .as_str()
                .is_some_and(|m| m.contains("earlier version")),
            "{refused}"
        );
        assert!(tmux.keys.lock().unwrap().is_empty());
    }

    /// The review's case: B's retained history is [Working at 3000, a verified
    /// restart, Working at 5], and a permission request of B comes live while the
    /// restore is between watching the key (which hands the history over) and making
    /// the row. The history and the live line are one list in arrival order: the row
    /// ends in needs-input, as the newest line says. The interleaving is the restore's
    /// own steps, with the real reader and the fake host's journal between them: A's
    /// line, sent after B's, shows when the reader has passed B's.
    #[test]
    fn a_live_permission_between_the_restore_steps_follows_the_retained_restart_and_older_line() {
        use tauminus_app::ports::TerminalEvent;
        use tauminus_domain::agent_status::Activity;
        let hosts = tauri::async_runtime::block_on(tauminus_app::helper_host::helper_hosts("web"));
        hosts.host.install_helper();
        let feed = hosts.host.next_journal();
        let (app, _scratch, _tmux, _events) = app_over("agent-restore-retained-live", &hosts);
        let _inside = tauri::async_runtime::handle().inner().enter();
        let state = tauri::Manager::state::<AgentsState>(&app);
        let hosts_state = tauri::Manager::state::<crate::hosts::Hosts>(&app);
        let links = tauri::Manager::state::<Arc<crate::host_links::SavedLinks>>(&app);
        let web = HostRef::Saved(HostId::parse("web").unwrap());
        let key = |id: &str| {
            SessionKey::new(
                web.clone(),
                RuntimeInstance::tmux(4242, 1_700_000_000),
                RuntimeId::parse(id).unwrap(),
            )
        };
        let token = |byte: u8| LaunchToken::from_bytes([byte; 16]);
        let launch = |key: &SessionKey, byte: u8| tauminus_app::PaneLaunch {
            server: key.clone(),
            agent: token(byte),
            pane: launch_pane(u32::from(byte) * 10),
        };
        let line = |agent: u8, seq: u64, event: &str| {
            format!(
                "{{\"agent\":\"{}\",\"seq\":{seq},\"ms\":5,\"event\":\"{event}\"}}\n",
                token(agent)
            )
        };
        let send = |text: String| {
            feed.try_send(TerminalEvent::Output(text.into_bytes()))
                .unwrap();
        };
        let (key_a, key_b) = (key("$71"), key("$72"));
        // A is restored first: its reader runs, and passes B's events unwatched.
        let launch_a = launch(&key_a, 71);
        tauri::async_runtime::block_on(state.restore(
            &hosts_state,
            &links,
            &key_a,
            Some(&token(71)),
            std::slice::from_ref(&launch_a),
            None,
        ));
        tauri::async_runtime::block_on(row_where(&state.sessions, |row| row.tracking.hooks));
        send(format!(
            "{{\"start\":\"continue\"}}\n{{\"generation\":1,\"created_ms\":1}}\n{}{}{}{}",
            line(72, 3000, "UserPromptSubmit"),
            "{\"start\":\"restart\"}\n{\"generation\":2,\"created_ms\":2}\n",
            line(72, 5, "UserPromptSubmit"),
            line(71, 1, "SessionStart"),
        ));
        let on_a = |activity: Activity| {
            tauri::async_runtime::block_on(row_where(&state.sessions, |row| {
                row.key == key_a && row.state.activity() == activity
            }));
        };
        on_a(Activity::Idle);

        // B's restore, step one: the key is watched and the history handed over.
        let launch_b = launch(&key_b, 72);
        assert!(state.verify(&key_b, Some(&token(72)), std::slice::from_ref(&launch_b)));
        // A permission request of B arrives before the row is made. A's next line
        // comes after it in the journal, so A shows it when B's has been passed on.
        send(line(72, 6, "PermissionRequest"));
        send(line(71, 2, "UserPromptSubmit"));
        on_a(Activity::Working);
        assert!(
            state.sessions.rows().iter().all(|row| row.key != key_b),
            "no row yet"
        );
        // Steps two and three: the row, with the history and the live line in order.
        state.adopt(&key_b, Some(&token(72)), &[launch_b], None, false);
        let row = state
            .sessions
            .rows()
            .into_iter()
            .find(|row| row.key == key_b)
            .unwrap();
        assert_eq!(row.state.activity(), Activity::NeedsInput);
    }

    /// The restart the follower delivers is host wide and comes whenever the follower
    /// gets to it, which can be after a row was made from the lines the reader kept
    /// for it. The reader's decoder and the use case are driven by hand here, so the
    /// follower's delivery is a step of the test and not a race. A row that a line
    /// decoded after the restart has reached is past it and stays fresh; a row that
    /// no such line reached goes stale, as the break lost what it had.
    #[tokio::test]
    async fn a_restart_delivered_after_the_restore_marks_only_a_row_no_later_line_reached() {
        use tauminus_domain::agent_status::Activity;
        let web = HostRef::Saved(HostId::parse("web").unwrap());
        let key = SessionKey::new(
            web.clone(),
            RuntimeInstance::tmux(4242, 1_700_000_000),
            RuntimeId::parse("$81").unwrap(),
        );
        let agent = LaunchToken::from_bytes([81; 16]);
        let launch = tauminus_app::PaneLaunch {
            server: key.clone(),
            agent: agent.clone(),
            pane: launch_pane(810),
        };
        let line = |seq: u64, event: &str| {
            format!("{{\"agent\":\"{agent}\",\"seq\":{seq},\"ms\":5,\"event\":\"{event}\"}}\n")
        };
        let restart = |n: u64| {
            format!("{{\"start\":\"restart\"}}\n{{\"generation\":{n},\"created_ms\":2}}\n")
        };
        // What the reader decoded of an agent nobody watches yet, then the restore of
        // that agent, and the delivery of what the follower had not given the use case
        // yet, in the order `restore_first` says: (activity, stale) of the row.
        let run = async |text: String, restore_first: bool| {
            let (_manager, state) = enrolment_world();
            let mut decoder = tauminus_agents::journal::Decoder::new(
                web.clone(),
                state.sources.watched.clone(),
                None,
            );
            let mut items = Vec::new();
            decoder.feed(b"{\"start\":\"continue\"}\n", &mut items);
            decoder.feed(b"{\"generation\":1,\"created_ms\":1}\n", &mut items);
            decoder.feed(text.as_bytes(), &mut items);
            let restore = || {
                assert!(state.verify(&key, Some(&agent), std::slice::from_ref(&launch)));
                state.adopt(
                    &key,
                    Some(&agent),
                    std::slice::from_ref(&launch),
                    None,
                    false,
                );
            };
            let deliver = |items: Vec<tauminus_app::ports::JournalItem>| {
                for item in items {
                    state.sessions.journal(&web, item);
                }
            };
            if restore_first {
                restore();
                deliver(items);
            } else {
                deliver(items);
                restore();
            }
            let row = state.sessions.rows().remove(0);
            (row.state.activity(), row.state.is_stale())
        };
        let waiting = (Activity::NeedsInput, false);
        // B had no line before the restart: its history has no marker, and its
        // permission request came after the restart.
        let after = format!("{}{}", restart(2), line(2, "PermissionRequest"));
        assert_eq!(run(after.clone(), true).await, waiting);
        assert_eq!(run(after, false).await, waiting);
        // Lines before the restart as well: the marker is in the history.
        let both = format!(
            "{}{}{}",
            line(900, "UserPromptSubmit"),
            restart(2),
            line(2, "PermissionRequest")
        );
        assert_eq!(run(both.clone(), true).await, waiting);
        assert_eq!(run(both, false).await, waiting);
        // Two restarts with lines between.
        let twice = format!(
            "{}{}{}{}{}",
            line(900, "UserPromptSubmit"),
            restart(2),
            line(5, "UserPromptSubmit"),
            restart(3),
            line(2, "PermissionRequest")
        );
        assert_eq!(run(twice.clone(), true).await, waiting);
        assert_eq!(run(twice, false).await, waiting);
        // A restart no line of B followed: B's state is from before the break.
        let before = format!("{}{}", line(7, "PermissionRequest"), restart(2));
        assert_eq!(
            run(before.clone(), true).await,
            (Activity::NeedsInput, true)
        );
        assert_eq!(run(before, false).await, (Activity::NeedsInput, true));
    }

    /// A row outlives the reader that fed it: the host is deleted and saved again
    /// with the same id, or the reader ends and a new one is made, while the agent
    /// goes on. The new reader starts its own count of restarts, and the row keeps
    /// what it applied, so the identity of a restart is the reader's epoch and its
    /// count: the new reader's first restart is after everything the old one did.
    /// The journal may have rotated meanwhile, so the line after the break can be
    /// more than the bound ahead of the row's last. The decoders and the use case
    /// are driven by hand, with the delivery as a step of the test.
    #[tokio::test]
    async fn a_row_that_outlives_its_reader_takes_the_next_readers_lines() {
        use tauminus_agents::journal::Decoder;
        use tauminus_domain::agent_status::Activity;
        let (_manager, state) = enrolment_world();
        let watched = state.sources.watched.clone();
        let web = HostRef::Saved(HostId::parse("web").unwrap());
        let key = SessionKey::new(
            web.clone(),
            RuntimeInstance::tmux(4242, 1_700_000_000),
            RuntimeId::parse("$82").unwrap(),
        );
        let agent = LaunchToken::from_bytes([82; 16]);
        let launch = tauminus_app::PaneLaunch {
            server: key.clone(),
            agent: agent.clone(),
            pane: launch_pane(820),
        };
        let line = |seq: u64, event: &str| {
            format!("{{\"agent\":\"{agent}\",\"seq\":{seq},\"ms\":5,\"event\":\"{event}\"}}\n")
        };
        let activity = || state.sessions.rows().remove(0).state.activity();
        let shows_stale = || state.sessions.rows().remove(0).state.is_stale();
        let decode = |decoder: &mut Decoder, text: String| {
            let mut items = Vec::new();
            decoder.feed(text.as_bytes(), &mut items);
            for item in items {
                state.sessions.journal(&web, item);
            }
        };
        let header = "{\"generation\":1,\"created_ms\":1}\n";
        // The first reader: B's row exists, and the reader applied restart one and
        // a line at sequence 40.
        assert!(state.verify(&key, Some(&agent), std::slice::from_ref(&launch)));
        state.adopt(
            &key,
            Some(&agent),
            std::slice::from_ref(&launch),
            None,
            false,
        );
        let mut old = Decoder::new(web.clone(), watched.clone(), None).open_is_a_break();
        decode(
            &mut old,
            format!(
                "{{\"start\":\"restart\"}}\n{header}{}",
                line(40, "UserPromptSubmit")
            ),
        );
        assert_eq!(activity(), Activity::Working);
        // The reader is replaced. The new one opens at a break, whichever way its
        // helper says it (a restart, or to continue for a reader with no cursor), and
        // the first line it retains is far ahead of the row's.
        for opens in ["{\"start\":\"restart\"}\n", "{\"start\":\"continue\"}\n"] {
            let mut new = Decoder::new(web.clone(), watched.clone(), None).open_is_a_break();
            decode(
                &mut new,
                format!("{opens}{header}{}", line(3000, "PermissionRequest")),
            );
            assert_eq!(activity(), Activity::NeedsInput, "{opens}");
            assert!(!shows_stale(), "{opens}");
            // A late line of the old reader, older than what the row applied, is
            // ignored: the row does not go back.
            decode(&mut old, line(41, "UserPromptSubmit"));
            assert_eq!(activity(), Activity::NeedsInput, "a late line, {opens}");
            // The row goes back to the state before the new reader for the next round.
            decode(&mut new, line(3001, "UserPromptSubmit"));
            assert_eq!(activity(), Activity::Working);
        }
    }

    /// A reader that already runs for agent A passes the events of agent B before
    /// B is restored, and its cursor moves on. B's events were kept (bounded) and
    /// are given to B's row when B is verified and watched, in order, with no new
    /// event of B: its permission prompt shows. A's row is not touched by that, and
    /// what is kept stays within its cap however long the journal is.
    #[test]
    fn a_restored_agent_gets_the_events_the_running_reader_passed_before_it_was_watched() {
        use tauminus_app::ports::TerminalEvent;
        use tauminus_domain::agent_status::Activity;
        let hosts = tauri::async_runtime::block_on(tauminus_app::helper_host::helper_hosts("web"));
        hosts.host.install_helper();
        let feed = hosts.host.next_journal();
        let (app, _scratch, _tmux, events) = app_over("agent-restored-catch-up", &hosts);
        let _inside = tauri::async_runtime::handle().inner().enter();
        let state = tauri::Manager::state::<AgentsState>(&app);
        let hosts_state = tauri::Manager::state::<crate::hosts::Hosts>(&app);
        let links = tauri::Manager::state::<Arc<crate::host_links::SavedLinks>>(&app);
        let key = |id: &str| {
            SessionKey::new(
                HostRef::Saved(HostId::parse("web").unwrap()),
                RuntimeInstance::tmux(4242, 1_700_000_000),
                RuntimeId::parse(id).unwrap(),
            )
        };
        let token = |byte: u8| LaunchToken::from_bytes([byte; 16]);
        let restore = |id: &str, byte: u8| {
            let key = key(id);
            let launch = tauminus_app::PaneLaunch {
                server: key.clone(),
                agent: token(byte),
                pane: launch_pane(u32::from(byte) * 10),
            };
            tauri::async_runtime::block_on(state.restore(
                &hosts_state,
                &links,
                &key,
                Some(&token(byte)),
                std::slice::from_ref(&launch),
                None,
            ));
            key
        };
        let activity = |key: &SessionKey| {
            state
                .sessions
                .rows()
                .into_iter()
                .find(|row| &row.key == key)
                .map(|row| row.state.activity())
        };
        let wait = |key: &SessionKey, want: Activity| {
            for _ in 0..400 {
                if activity(key) == Some(want) {
                    return;
                }
                std::thread::park_timeout(std::time::Duration::from_millis(25));
            }
            panic!("{key:?} never became {want:?}: {:?}", activity(key));
        };
        let line = |agent: u8, seq: u64, event: &str| {
            format!(
                "{{\"agent\":\"{}\",\"seq\":{seq},\"ms\":5,\"event\":\"{event}\"}}\n",
                token(agent)
            )
        };
        let send = |text: String| {
            feed.try_send(TerminalEvent::Output(text.into_bytes()))
                .unwrap();
        };

        // A is restored first: the reader runs for A only.
        let a = restore("$71", 71);
        call(&app, "agent_list", json!({ "onEvent": "__CHANNEL__:1" })).unwrap();
        wait_for(&events, |seen| !seen.is_empty());
        for _ in 0..200 {
            if state.sessions.rows().iter().any(|row| row.tracking.hooks) {
                break;
            }
            std::thread::park_timeout(std::time::Duration::from_millis(25));
        }
        // The journal holds B's events before B is known, then A's, and the reader
        // reaches catch-up.
        send(format!(
            "{{\"start\":\"continue\"}}\n{{\"generation\":1,\"created_ms\":1}}\n{}{}{}{}",
            line(72, 1, "SessionStart"),
            line(72, 2, "PermissionRequest"),
            line(71, 1, "SessionStart"),
            String::from_utf8_lossy(tauminus_domain::agent_journal::CAUGHT_UP),
        ));
        wait(&a, Activity::Idle);
        assert!(state.sources.watched.kept() >= 2, "B's events were kept");

        // B is restored: no new event of B comes, and its prompt shows.
        let b = restore("$72", 72);
        wait(&b, Activity::NeedsInput);
        assert_eq!(activity(&a), Some(Activity::Idle), "A is not touched");

        // A journal longer than the cap: only the newest of a key are kept.
        let mut long = String::new();
        for seq in 1..=600 {
            long.push_str(&line(73, seq, "UserPromptSubmit"));
        }
        long.push_str(&line(73, 601, "PermissionRequest"));
        long.push_str(&line(71, 2, "UserPromptSubmit"));
        send(long);
        wait(&a, Activity::Working);
        assert!(state.sources.watched.kept() <= tauminus_agents::journal::KEPT_PER_HOST);
        let c = restore("$73", 73);
        wait(&c, Activity::NeedsInput);
        assert_eq!(activity(&a), Some(Activity::Working));
    }

    /// The restart discovery, then the attach: a marked session with no record and a
    /// launch pane gets one bare row that has the pane's launch key, and the
    /// control client's stream of that pane joins it.
    #[test]
    fn a_discovered_row_is_joined_by_the_stream_of_its_launch_pane() {
        let (app, _scratch, _tmux, _events) = app("agent-discovered-then-attached");
        let _inside = tauri::async_runtime::handle().inner().enter();
        let state = tauri::Manager::state::<AgentsState>(&app);
        let manager = tauri::Manager::state::<Arc<SessionManager>>(&app);
        let key = SessionKey::new(
            HostRef::Saved(HostId::parse("web").unwrap()),
            RuntimeInstance::tmux(4242, 1_700_000_000),
            RuntimeId::parse("$31").unwrap(),
        );
        let launch = tauminus_app::PaneLaunch {
            server: key.clone(),
            agent: LaunchToken::from_bytes([31; 16]),
            pane: launch_pane(310),
        };
        // The attach found the marker and the pane; the discovery makes the row.
        state.discover(
            &key,
            Some(&launch.agent),
            std::slice::from_ref(&launch),
            None,
        );
        assert_eq!(state.sessions.rows().len(), 1);
        assert_eq!(state.sessions.rows()[0].attached, None);

        // The pane's own stream, found by its tag, joins that row and makes no other.
        let (_feed, pane, pane_stream) = begin_agent_stream(&app, Quiet);
        let held = hold_for_enrolment(&manager, pane).unwrap();
        state.enroll_launch(
            Some(launch),
            pane,
            &pane_stream,
            TerminalSize::new(100, 30).unwrap(),
            &held,
        );
        let rows = state.sessions.rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].key, key);
        assert_eq!(rows[0].attached, Some(pane));
    }

    /// The restart discovery: a session that carries the marker itself and holds a
    /// launch pane that belongs to no record gets one bare row, with no tap and
    /// not attached. Without a launch pane, or when the pane belongs to another
    /// record, or for a plain stream, there is none.
    #[test]
    fn a_marked_session_with_a_launch_pane_gets_one_bare_row_and_no_stream_joins_it() {
        let (app, _scratch, _tmux, _events) = app("agent-discovery");
        let _inside = tauri::async_runtime::handle().inner().enter();
        let state = tauri::Manager::state::<AgentsState>(&app);
        let manager = tauri::Manager::state::<Arc<SessionManager>>(&app);
        let key = |id: &str| {
            SessionKey::new(
                HostRef::Saved(HostId::parse("web").unwrap()),
                RuntimeInstance::tmux(4242, 1_700_000_000),
                RuntimeId::parse(id).unwrap(),
            )
        };
        let pane = |server: &SessionKey, byte: u8| tauminus_app::PaneLaunch {
            server: server.clone(),
            agent: LaunchToken::from_bytes([byte; 16]),
            pane: launch_pane(u32::from(byte)),
        };
        let token = |byte: u8| LaunchToken::from_bytes([byte; 16]);
        let attach = |key: &SessionKey,
                      marker: Option<&LaunchToken>,
                      launches: &[tauminus_app::PaneLaunch]| {
            let (feed, session, _stream) = begin_agent_stream(&app, Quiet);
            release_pty(&manager, session);
            state.discover(key, marker, launches, None);
            (feed, session)
        };
        let (a, b, c) = (key("$21"), key("$22"), key("$23"));

        // Marked but its agent pane is gone (a shell only): no row.
        attach(&a, Some(&token(1)), &[]);
        // Launch pane but no marker of the session's own: no row.
        attach(&b, None, &[pane(&b, 2)]);
        assert_eq!(state.sessions.rows(), []);

        // Marked with a launch pane: one row, not attached, and a second attach
        // makes no other.
        let (_feed, first) = attach(&c, Some(&token(3)), &[pane(&c, 3)]);
        let (_feed, again) = attach(&c, Some(&token(3)), &[pane(&c, 3)]);
        let rows = state.sessions.rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].key, c);
        assert_eq!(rows[0].attached, None, "a PTY is never the row's stream");
        for session in [first, again] {
            assert!(manager.meta(session).unwrap().agent);
        }

        // A launch pane that belongs to another record: no bare row for this session.
        let other = state.sessions.discovered(
            key("$24"),
            Some(LaunchToken::from_bytes([4; 16])),
            None,
            None,
        );
        assert!(other.is_ok());
        let d = key("$25");
        attach(&d, Some(&token(4)), &[pane(&key("$24"), 4)]);
        assert!(!state.sessions.is_agent(&d));
        let other_row = state
            .sessions
            .rows()
            .into_iter()
            .find(|row| row.key == key("$24"))
            .unwrap();
        assert_eq!(other_row.attached, None, "no PTY joined the other record");
    }

    /// The session's own marker holds the launch key a start gave it. Agent B's
    /// window is linked into agent A's session ahead of A's own: reopening A binds
    /// only the pane whose tag has A's key. B's pane tagged with another key is not
    /// A's, so B's record keeps its token and is still found by B's pane. A marker
    /// that holds no key, a key that matches no pane or two, and a key another
    /// record owns make no row.
    #[test]
    fn a_pane_is_bound_to_the_session_only_when_its_tag_has_the_session_s_own_key() {
        let (app, _scratch, _tmux, _events) = app("agent-discovery-identity");
        let _inside = tauri::async_runtime::handle().inner().enter();
        let state = tauri::Manager::state::<AgentsState>(&app);
        let key = |id: &str| {
            SessionKey::new(
                HostRef::Saved(HostId::parse("web").unwrap()),
                RuntimeInstance::tmux(4242, 1_700_000_000),
                RuntimeId::parse(id).unwrap(),
            )
        };
        let token = |byte: u8| LaunchToken::from_bytes([byte; 16]);
        let pane = |server: &SessionKey, byte: u8, id: u32| tauminus_app::PaneLaunch {
            server: server.clone(),
            agent: token(byte),
            pane: launch_pane(id),
        };
        let (a, b) = (key("$51"), key("$52"));
        // B's own record already has its token (it was started in this run).
        state
            .sessions
            .discovered(b.clone(), Some(token(8)), None, None)
            .unwrap();

        // B's window is linked into A's session, ahead of A's own.
        let linked = [pane(&a, 8, 80), pane(&a, 7, 70)];
        assert!(state.discover(&a, Some(&token(7)), &linked, None));
        assert_eq!(state.sessions.rows().len(), 2);
        // A's row has A's token: A's pane finds it, and B's pane finds B's row.
        let found = |agent: u8, id: u32| {
            state
                .sessions
                .launch_record(&a.host, &a.instance, &token(agent), launch_pane(id))
        };
        assert_eq!(found(7, 70), Some(a.clone()));
        // The row has the verified pane and no other: the process check and a
        // cancel are bound to it as for a started agent.
        assert_eq!(found(7, 71), None);
        assert_eq!(found(8, 80), Some(b.clone()), "B's record keeps its token");

        // No row: an unreadable marker, a key no pane has, two panes with the key,
        // and a key that another record owns.
        let c = key("$53");
        assert!(!state.discover(&c, None, &[pane(&c, 6, 60)], None));
        assert!(!state.discover(&c, Some(&token(5)), &[pane(&c, 6, 60)], None));
        assert!(!state.discover(
            &c,
            Some(&token(6)),
            &[pane(&c, 6, 60), pane(&c, 6, 61)],
            None
        ));
        assert!(!state.discover(&c, Some(&token(8)), &[pane(&c, 8, 80)], None));
        assert!(!state.sessions.is_agent(&c));
    }

    /// The capture a control client sends first reaches the stream before the
    /// launch tag is answered. It is kept by the tap set before anything was asked,
    /// shown at once, and read by the record's screen model when the stream joins
    /// it, even when the answer takes longer than the 5 s the stream holds its
    /// output for. A stationary prompt then shows in the list.
    #[test]
    fn a_capture_that_comes_before_the_tag_answers_is_read_when_the_stream_joins() {
        use tauminus_app::ports::TerminalEvent;
        let (app, _scratch, tmux, events) = app("agent-capture-first");
        let _inside = tauri::async_runtime::handle().inner().enter();
        let started = call(&app, "agent_start", start_request("claude-code", "web-app")).unwrap();
        link_is_up(&app);
        let key =
            SessionKey::try_from(serde_json::from_value::<AgentKeyView>(started.clone()).unwrap())
                .unwrap();
        call(&app, "agent_list", json!({ "onEvent": "__CHANNEL__:1" })).unwrap();
        wait_for(&events, |seen| !seen.is_empty());
        let row = |event: &Value| event["kind"] == "row" && event["row"]["key"] == started;
        let state = tauri::Manager::state::<AgentsState>(&app);
        let manager = tauri::Manager::state::<Arc<SessionManager>>(&app);
        let agent = tmux.starts.lock().unwrap().last().cloned().unwrap().1.agent;
        let launch = tauminus_app::PaneLaunch {
            server: key,
            agent,
            pane: launch_pane(10),
        };

        let seen = Seen::default();
        let (feed, moved, stream_id) = begin_agent_stream(&app, seen.clone());
        let held = hold_for_enrolment(&manager, moved).unwrap();
        feed.try_send(TerminalEvent::Output(PROMPT.as_bytes().to_vec()))
            .unwrap();
        // The screen is shown at once, before any answer.
        for _ in 0..100 {
            if seen.text().contains("Do you want to proceed") {
                break;
            }
            std::thread::park_timeout(std::time::Duration::from_millis(10));
        }
        assert!(seen.text().contains("Do you want to proceed"));
        assert!(held.kept() > 0);
        // The tag answers after the stream's hold would have run out.
        std::thread::park_timeout(std::time::Duration::from_millis(5300));
        assert!(held.kept() > 0, "kept until the decision");
        // The fake host has no connection behind its status, which may have gone
        // down again in the wait: what is under test is the screen, not the link.
        link_is_up(&app);
        state.enroll_launch(
            Some(launch),
            moved,
            &stream_id,
            TerminalSize::new(100, 30).unwrap(),
            &held,
        );
        assert_eq!(held.kept(), 0);
        wait_for(&events, |seen| {
            seen.iter()
                .any(|e| row(e) && e["row"]["activity"] == "needsInput")
        });
    }

    /// A tag that is slow, cannot be read or is not vouched for joins nothing: the
    /// held screen is dropped and taken off, no row is made, and the stream is an
    /// agent's still, so no password is filled into it.
    #[test]
    fn a_tag_that_cannot_be_used_drops_what_was_held_and_the_pane_stays_protected() {
        use tauminus_app::ports::TerminalEvent;
        let (app, _scratch, _tmux, events) = app("agent-capture-dropped");
        let _inside = tauri::async_runtime::handle().inner().enter();
        let started = call(&app, "agent_start", start_request("claude-code", "web-app")).unwrap();
        link_is_up(&app);
        call(&app, "agent_list", json!({ "onEvent": "__CHANNEL__:1" })).unwrap();
        wait_for(&events, |seen| !seen.is_empty());
        let state = tauri::Manager::state::<AgentsState>(&app);
        let manager = tauri::Manager::state::<Arc<SessionManager>>(&app);
        let (feed, moved, stream_id) = begin_agent_stream(&app, Quiet);
        let held = hold_for_enrolment(&manager, moved).unwrap();
        feed.try_send(TerminalEvent::Output(PROMPT.as_bytes().to_vec()))
            .unwrap();
        std::thread::park_timeout(std::time::Duration::from_millis(100));
        assert!(held.kept() > 0);
        state.enroll_launch(
            None,
            moved,
            &stream_id,
            TerminalSize::new(100, 30).unwrap(),
            &held,
        );
        assert_eq!(held.kept(), 0);
        assert_eq!(state.sessions.rows().len(), 1);
        assert_eq!(state.sessions.rows()[0].attached, None);
        assert!(manager.meta(moved).unwrap().agent);
        let _ = started;
    }

    /// The use case and the session manager of a test that needs no app: the
    /// real screen model on the test's own runtime.
    fn enrolment_world() -> (Arc<SessionManager>, AgentsState) {
        let manager = Arc::new(SessionManager::new(SessionConfig::default()));
        let sessions = Arc::new(AgentSessions::new(
            Arc::new(Offline("hosts are not readable".into())),
            Arc::clone(&manager),
            || HostTime(1),
        ));
        let screens = Arc::new(tauminus_agents::AgentScreens::new(
            tauminus_agents::rules::RuleBook::built_in(),
            tokio::runtime::Handle::current(),
        ));
        let state = AgentsState::new(
            Arc::clone(&sessions),
            screens,
            Sources {
                process: None,
                process_every: PROCESS_EVERY,
                helper: Arc::new(NoHelperKnown),
                journal: None,
                journal_retry: JOURNAL_RETRY,
                watched: Watched::default(),
            },
        );
        (manager, state)
    }

    /// The production enrolment of a moved pane (the held tap set at once, the
    /// capture shown and kept, the tag read through `enroll_after`) with a valid
    /// reply that comes after 2.5 s, 5.3 s and 14.5 s: each joins its record and
    /// the stationary prompt shows in the list, though the first two are later
    /// than the 2 s a private wait gave and the pump's 5 s hold. A reply after
    /// the command deadline (15.5 s) is no read: nothing joins, the held screen
    /// is dropped, and the stream is an agent's still. The clock is paused.
    #[tokio::test(start_paused = true)]
    async fn a_valid_tag_reply_up_to_the_command_deadline_enrols_the_pane_and_a_later_one_does_not()
    {
        use tauminus_app::ports::{TerminalEvent, TerminalStream};
        use tauminus_domain::agent_status::Activity;
        let (manager, state) = enrolment_world();
        let sessions = Arc::clone(&state.sessions);
        let host = HostRef::Saved(HostId::parse("web").unwrap());
        let size = TerminalSize::new(100, 30).unwrap();
        let ms = std::time::Duration::from_millis;
        for (n, (delay, enrols)) in [(2500, true), (5300, true), (14_500, true), (15_500, false)]
            .into_iter()
            .enumerate()
        {
            let n = u8::try_from(n).unwrap() + 1;
            let key = SessionKey::new(
                host.clone(),
                RuntimeInstance::tmux(4242, 1_700_000_000),
                RuntimeId::parse(&format!("${n}")).unwrap(),
            );
            let agent = LaunchToken::from_bytes([n; 16]);
            sessions
                .discovered(
                    key.clone(),
                    Some(agent.clone()),
                    Some(AgentCli::ClaudeCode),
                    None,
                )
                .unwrap();
            let launch = tauminus_app::PaneLaunch {
                server: key.clone(),
                agent,
                pane: launch_pane(u32::from(n) * 10),
            };
            // The pane's stream, an agent's by its tag, as `runtime_pane_attach` has it.
            let (to_app, from_host) = tokio::sync::mpsc::channel(8);
            let (input, _input) = tokio::sync::mpsc::channel(8);
            let seen = Seen::default();
            let (sink, stream_id) = sessions.sink(seen.clone());
            let session = manager.attach(
                manager.reserve().unwrap(),
                TerminalStream {
                    input,
                    events: from_host,
                    terminator: Box::new(Nothing),
                },
                sink,
                tauminus_domain::SessionMeta {
                    agent: true,
                    ..tauminus_domain::SessionMeta::local()
                },
            );
            stream_id.set(session).unwrap();
            let held = hold_for_enrolment(&manager, session).unwrap();
            to_app
                .send(TerminalEvent::Output(PROMPT.as_bytes().to_vec()))
                .await
                .unwrap();
            tokio::time::sleep(ms(100)).await;
            // Shown at once, and kept for the decision.
            assert!(seen.text().contains("Do you want to proceed"), "{delay}");
            assert!(held.kept() > 0, "{delay}");

            // The valid reply comes `delay` ms after the question.
            let began = tokio::time::Instant::now();
            state
                .enroll_after(
                    async {
                        tokio::time::sleep(ms(delay)).await;
                        Some(launch)
                    },
                    session,
                    &stream_id,
                    size,
                    &held,
                )
                .await;
            assert!(
                manager.meta(session).unwrap().agent,
                "{delay}: fill stays denied"
            );
            tokio::time::sleep(ms(300)).await;
            let row = state
                .sessions
                .rows()
                .into_iter()
                .find(|row| row.key == key)
                .unwrap();
            assert_eq!(held.kept(), 0, "{delay}");
            if enrols {
                assert_eq!(row.attached, Some(session), "{delay}");
                assert_eq!(row.state.activity(), Activity::NeedsInput, "{delay}");
            } else {
                assert_eq!(row.attached, None, "{delay}");
                assert_ne!(row.state.activity(), Activity::NeedsInput, "{delay}");
                assert!(began.elapsed() <= TAG_QUERY_WAIT + ms(300));
            }
        }
    }

    /// A read that never answers is no read after the command deadline, which is
    /// the deadline of every command sent to tmux.
    #[tokio::test(start_paused = true)]
    async fn a_tag_read_that_never_answers_is_none_at_the_command_deadline() {
        assert_eq!(TAG_QUERY_WAIT, tauminus_app::COMMAND_DEADLINE);
        let began = tokio::time::Instant::now();
        let read = within_tag_wait(std::future::pending::<Option<u8>>()).await;
        assert_eq!(read, None);
        assert_eq!(began.elapsed(), TAG_QUERY_WAIT);
        assert_eq!(within_tag_wait(async { Some(7_u8) }).await, Some(7));
    }

    /// A view that closed ends the session without a word to the sink: the
    /// row detaches through the refused output, with the real pump.
    #[test]
    fn a_view_that_refuses_output_detaches_the_row_through_the_real_pump() {
        use tauminus_app::ports::TerminalEvent;
        struct Refuses;
        impl tauminus_app::ports::OutputSink for Refuses {
            fn send_output(&self, _batch: Vec<u8>) -> Result<(), tauminus_app::ports::SinkClosed> {
                Err(tauminus_app::ports::SinkClosed)
            }
            fn send_exit(&self, _code: Option<u32>) {}
        }
        let (app, _scratch, _tmux, events) = app("agent-refused-output");
        let _inside = tauri::async_runtime::handle().inner().enter();
        let started = call(&app, "agent_start", start_request("claude-code", "web-app")).unwrap();
        let key =
            SessionKey::try_from(serde_json::from_value::<AgentKeyView>(started.clone()).unwrap())
                .unwrap();
        call(&app, "agent_list", json!({ "onEvent": "__CHANNEL__:1" })).unwrap();
        wait_for(&events, |seen| !seen.is_empty());
        let row = |event: &Value| event["kind"] == "row" && event["row"]["key"] == started;
        let (to_app, session, stream_id) = begin_agent_stream(&app, Refuses);
        enroll_agent_stream(&app, &key, session, &stream_id);
        wait_for(&events, |seen| {
            seen.iter().any(|e| row(e) && e["row"]["attached"] == true)
        });
        to_app
            .try_send(TerminalEvent::Output(b"hello\r\n".to_vec()))
            .unwrap();
        wait_for(&events, |seen| {
            seen.iter()
                .any(|e| row(e) && e["row"]["attached"] == false && e["row"]["stale"] == true)
        });
    }

    #[test]
    fn a_cancel_by_key_sends_the_agents_cancel_key_to_that_session_s_pane_only() {
        let (app, _scratch, tmux, events) = app("agent-cancel");
        let claude = call(&app, "agent_start", start_request("claude-code", "web-app")).unwrap();
        let codex = call(&app, "agent_start", start_request("codex", "web-app")).unwrap();
        let unknown =
            json!({ "hostId": "web", "instance": "tmux:4242:1700000000", "runtimeId": "$42" });

        call(&app, "agent_cancel", json!({ "key": claude })).unwrap();
        call(&app, "agent_cancel", json!({ "key": codex })).unwrap();
        let gone = call(&app, "agent_cancel", json!({ "key": unknown })).unwrap_err();
        assert_eq!(gone["code"], "not_found");
        {
            // Exactly the key, to exactly the pane each agent was started in.
            let keys = tmux.keys.lock().unwrap();
            let sent: Vec<_> = keys
                .iter()
                .map(|(session, pane, key)| (session.runtime_id.as_str().to_owned(), *pane, *key))
                .collect();
            assert_eq!(
                sent,
                [
                    ("$1".to_owned(), Some(launch_pane(10)), CancelKey::Escape),
                    ("$2".to_owned(), Some(launch_pane(20)), CancelKey::Escape),
                ]
            );
        }
        // A cancel is a key and not an end: the runtime cannot end a session, and both rows
        // are still listed.
        call(&app, "agent_list", json!({ "onEvent": "__CHANNEL__:1" })).unwrap();
        let seen = wait_for(&events, |seen| !seen.is_empty());
        let rows = seen[0]["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        for key in [&claude, &codex] {
            assert!(rows.iter().any(|row| &row["key"] == key));
        }
    }

    /// A start whose reply named no pane leaves it unknown. Cancel through the
    /// desktop command asks the host through the wrapper the app installs, for
    /// the pane that carries this agent's launch key, and sends Escape to that
    /// pane and no other. When the agent's pane has ended and only a shell is
    /// left, no pane carries the key and nothing is sent.
    #[test]
    fn a_cancel_recovers_the_pane_through_the_installed_wrapper_and_sends_to_the_tagged_pane_only()
    {
        let (app, _scratch, tmux, _events) = app("agent-cancel-recover");
        tmux.no_pane.store(true, Ordering::Relaxed);
        let started = call(&app, "agent_start", start_request("claude-code", "web-app")).unwrap();
        let launch = tmux.starts.lock().unwrap()[0].1.agent.clone();
        *tmux.tagged.lock().unwrap() = Some(launch_pane(33));

        call(&app, "agent_cancel", json!({ "key": started })).unwrap();
        {
            let keys = tmux.keys.lock().unwrap();
            let sent: Vec<_> = keys
                .iter()
                .map(|(session, pane, key)| (session.runtime_id.as_str().to_owned(), *pane, *key))
                .collect();
            assert_eq!(
                sent,
                [("$1".to_owned(), Some(launch_pane(33)), CancelKey::Escape)]
            );
        }
        // The host was asked for this agent's launch key twice: for the pane,
        // and with the key.
        assert_eq!(*tmux.asked.lock().unwrap(), [launch.clone(), launch]);

        // The agent's pane ended: a shell is left, and nothing carries the key.
        *tmux.tagged.lock().unwrap() = None;
        let refused = call(&app, "agent_cancel", json!({ "key": started })).unwrap_err();
        assert_eq!(refused["code"], "unsupported");
        assert_eq!(tmux.keys.lock().unwrap().len(), 1, "nothing more was sent");
    }

    #[test]
    fn a_cancel_of_an_agent_with_no_known_cancel_key_says_why_and_sends_nothing() {
        let (app, _scratch, tmux, _events) = app("agent-cancel-custom");
        let mut request = start_request("custom", "web-app");
        request["request"]["executable"] = json!("/opt/agent/run");
        let custom = call(&app, "agent_start", request).unwrap();
        let error = call(&app, "agent_cancel", json!({ "key": custom })).unwrap_err();
        assert_eq!(error["code"], "unsupported");
        assert!(
            error["message"]
                .as_str()
                .unwrap()
                .contains("no known cancel key"),
            "{error}"
        );
        assert_eq!(*tmux.keys.lock().unwrap(), []);
    }

    #[tokio::test]
    async fn a_started_session_is_detached_gated_and_counted_in_the_stream_cap() {
        let tmux = Arc::new(Tmux::default());
        let runtime = tauminus_agents::TmuxAgentRuntime::new(
            Arc::new(Inventory),
            Arc::clone(&tmux) as Arc<dyn AgentTmux>,
        );
        let sessions = AgentSessions::new(
            Arc::new(runtime),
            Arc::new(SessionManager::new(SessionConfig::default())),
            || HostTime(1_700_000_000_000),
        );
        let request = |n: u8| StartRequest {
            host: HostRef::Saved(HostId::parse("web").unwrap()),
            cli: AgentCli::Codex,
            args: vec![format!("--{n}")],
            project: None,
            folder: None,
            executable: None,
        };
        let mut keys = Vec::new();
        for n in 0..=MAX_ATTACHED {
            keys.push(
                sessions
                    .start(request(u8::try_from(n).unwrap()))
                    .await
                    .unwrap(),
            );
        }
        // Started sessions are detached records, however many.
        assert_eq!(sessions.rows().len(), MAX_ATTACHED + 1);
        assert!(sessions.rows().iter().all(|row| row.attached.is_none()));
        assert!(keys.iter().all(|key| sessions.is_agent(key)));

        // A stream showing one is refused the send: no status source reports
        // on this host, so its status is Unknown.
        let slot = sessions.reserve(&keys[0]).unwrap();
        sessions.attach(slot, SessionId::new(1)).unwrap();
        let gated = sessions.gate(&[SessionId::new(1)]);
        assert_eq!(gated.allowed, []);
        assert_eq!(gated.skipped.len(), 1);
        assert_eq!(
            gated.skipped[0].refusal,
            tauminus_domain::agent_gate::Refusal::Gone
        );

        // The 64 streams are taken, and the 65th session cannot attach.
        for (n, key) in keys.iter().enumerate().take(MAX_ATTACHED).skip(1) {
            let slot = sessions.reserve(key).unwrap();
            sessions.attach(slot, SessionId::new(n as u64 + 1)).unwrap();
        }
        assert!(matches!(
            sessions.reserve(&keys[MAX_ATTACHED]),
            Err(AgentError::Cap)
        ));
    }

    #[test]
    fn what_the_host_check_found_is_what_the_launcher_plans_from() {
        fn inventory(
            status: CheckStatus,
            path: Option<&str>,
            reason: Option<&str>,
        ) -> HostInventory {
            HostInventory {
                probes: vec![ProbeResult {
                    group: "claude".into(),
                    status,
                    reason: reason.map(str::to_owned),
                    checked_ms: 1,
                    observed_ms: Some(1),
                    data: path
                        .map(|path| Discovery {
                            name: "claude".into(),
                            path: path.into(),
                            version: Some("1.0.30".into()),
                            signed_in: SignIn::Unknown,
                            login: false,
                            args: Vec::new(),
                            observed_ms: Some(1),
                        })
                        .into_iter()
                        .collect(),
                }],
                ..HostInventory::default()
            }
        }
        let found = |inventory: &HostInventory| found_agent(inventory, AgentCli::ClaudeCode);
        assert_eq!(
            found(&inventory(
                CheckStatus::Found,
                Some("/usr/bin/claude"),
                None
            )),
            Ok(Some(FoundAgent {
                executable: "/usr/bin/claude".into(),
                version: Some("1.0.30".into()),
            }))
        );
        assert_eq!(
            found(&inventory(CheckStatus::NotFound, None, None)),
            Ok(None)
        );
        // A check that failed keeps what it knew; with nothing it says why.
        assert!(matches!(
            found(&inventory(CheckStatus::Failed, Some("/old/claude"), Some("timeout"))),
            Ok(Some(agent)) if agent.executable == "/old/claude"
        ));
        assert_eq!(
            found(&inventory(CheckStatus::Failed, None, Some("timeout"))),
            Err(InventoryError("timeout".into()))
        );
        assert!(found(&inventory(CheckStatus::Unsupported, None, None)).is_err());
        // A host never checked, and a custom command, are not "not installed".
        assert!(found(&HostInventory::default()).is_err());
        assert!(found_agent(&HostInventory::default(), AgentCli::Custom).is_err());
    }
}

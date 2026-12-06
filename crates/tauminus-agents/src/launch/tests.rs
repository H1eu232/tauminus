// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::HashMap;
use std::sync::Mutex;

use tauminus_app::ports::BoxFuture;
use tauminus_domain::HostId;
use tauminus_domain::agent_status::{
    Activity, AgentState, Evidence, HostTime, ProcessReport, Stamp,
};

use super::*;
use crate::capability::{Support, matrix};

const AGENT: &str = "0123456789abcdef0123456789abcdef";
const SESSION: &str = "fedcba9876543210fedcba9876543210";

fn request(cli: AgentCli, args: &[&str]) -> LaunchRequest {
    LaunchRequest {
        cli,
        args: args.iter().map(|&a| a.to_owned()).collect(),
        agent: LaunchToken::parse(AGENT).unwrap(),
        session: Some(LaunchToken::parse(SESSION).unwrap()),
        hook: None,
        family: OsFamily::Posix,
        executable: None,
        conversation: None,
    }
}

fn argv(plan: &LaunchPlan) -> Vec<&str> {
    plan.argv.iter().map(String::as_str).collect()
}

#[test]
fn each_agent_launches_with_its_supervised_flags_before_the_users_arguments() {
    let golden: [(AgentCli, &[&str]); 4] = [
        (
            AgentCli::ClaudeCode,
            &[
                "/bin/claude",
                "--permission-mode",
                "default",
                "--model",
                "opus",
            ],
        ),
        (
            AgentCli::Codex,
            &[
                "/bin/codex",
                "--ask-for-approval",
                "untrusted",
                "--sandbox",
                "workspace-write",
                "--model",
                "opus",
            ],
        ),
        (
            AgentCli::GeminiCli,
            &[
                "/bin/gemini",
                "--approval-mode",
                "default",
                "--model",
                "opus",
            ],
        ),
        (AgentCli::OpenCode, &["/bin/opencode", "--model", "opus"]),
    ];
    for (cli, expected) in golden {
        let executable = format!("/bin/{}", cli.command().unwrap());
        let plan = plan(&executable, &request(cli, &["--model", "opus"])).unwrap();
        assert_eq!(argv(&plan), expected, "{cli}");
        assert_eq!(plan.cli, cli);
    }
}

#[test]
fn claude_code_gets_its_hooks_as_inline_settings_with_each_word_quoted() {
    let mut request = request(AgentCli::ClaudeCode, &["fix it"]);
    request.hook = Some(HookCommand::new("/home/me/.local/bin/hook", &["it's", "status"]).unwrap());
    let plan = plan("/bin/claude", &request).unwrap();
    assert_eq!(
        argv(&plan)[..4],
        ["/bin/claude", "--permission-mode", "default", "--settings"]
    );
    assert_eq!(plan.argv[5], "fix it");
    assert_eq!(plan.status, Source::Hook);
    let settings: serde_json::Value = serde_json::from_str(&plan.argv[4]).unwrap();
    let command = r"'/home/me/.local/bin/hook' 'it'\''s' 'status'";
    let entry = serde_json::json!([{ "hooks": [{ "type": "command", "command": command }] }]);
    let hooks = settings["hooks"].as_object().unwrap();
    assert_eq!(hooks.len(), CLAUDE_HOOK_EVENTS.len());
    for event in CLAUDE_HOOK_EVENTS {
        assert_eq!(hooks[event], entry, "{event}");
    }
}

#[test]
fn without_a_hook_or_on_windows_claude_code_falls_back_to_its_status_reports() {
    let plan_without = plan("claude", &request(AgentCli::ClaudeCode, &[])).unwrap();
    assert_eq!(plan_without.status, Source::Osc7501);
    let mut windows = request(AgentCli::ClaudeCode, &[]);
    windows.family = OsFamily::Windows;
    windows.hook = Some(HookCommand::new("/usr/bin/hook", &[]).unwrap());
    let plan_windows = plan(r"C:\bin\claude.exe", &windows).unwrap();
    assert!(!plan_windows.argv.iter().any(|a| a == "--settings"));
    assert_eq!(plan_windows.status, Source::Osc7501);
}

#[test]
fn a_custom_command_reports_its_process_only_and_shows_unknown() {
    let mut custom = request(AgentCli::Custom, &["--fast"]);
    custom.executable = Some("/opt/agent/run".into());
    let plan = plan("/opt/agent/run", &custom).unwrap();
    assert_eq!(argv(&plan), ["/opt/agent/run", "--fast"]);
    assert_eq!(plan.status, Source::Process);
    // With the process as its only source, a running agent is Unknown.
    let state = AgentState::launched(HostTime(1)).apply(Evidence::Process(
        Stamp {
            seq: 1,
            at: HostTime(2),
        },
        ProcessReport::Running,
    ));
    assert_eq!(state.activity(), Activity::Unknown);
    assert_eq!(
        plan_or_error(&request(AgentCli::Custom, &[])),
        Err(LaunchError::BadExecutable)
    );
}

fn plan_or_error(request: &LaunchRequest) -> Result<LaunchPlan, LaunchError> {
    plan(request.executable.as_deref().unwrap_or_default(), request)
}

#[test]
fn user_arguments_cannot_set_the_hook_or_approval_flags_again() {
    let refused: [(AgentCli, &[&str], &str); 23] = [
        (
            AgentCli::ClaudeCode,
            &["--permission-mode", "bypassPermissions"],
            "--permission-mode",
        ),
        (
            AgentCli::ClaudeCode,
            &["--permission-mode=plan"],
            "--permission-mode",
        ),
        (AgentCli::ClaudeCode, &["--settings", "{}"], "--settings"),
        (
            AgentCli::ClaudeCode,
            &["--dangerously-skip-permissions"],
            "--dangerously-skip-permissions",
        ),
        (
            AgentCli::Codex,
            &["--ask-for-approval", "never"],
            "--ask-for-approval",
        ),
        (AgentCli::Codex, &["-a", "never"], "-a"),
        (AgentCli::Codex, &["-anever"], "-a"),
        (
            AgentCli::Codex,
            &["--sandbox=danger-full-access"],
            "--sandbox",
        ),
        (AgentCli::Codex, &["--full-auto"], "--full-auto"),
        (
            AgentCli::Codex,
            &["--dangerously-bypass-approvals-and-sandbox"],
            "--dangerously-bypass-approvals-and-sandbox",
        ),
        (AgentCli::Codex, &["-c", "approval_policy=never"], "-c"),
        // Only the flag is named, never the value it carries.
        (AgentCli::Codex, &["-capproval_policy=never"], "-c"),
        (
            AgentCli::Codex,
            &["--config", "hooks.PreToolUse=[]"],
            "--config",
        ),
        (
            AgentCli::Codex,
            &["--config=sandbox_mode=danger-full-access"],
            "--config",
        ),
        (AgentCli::GeminiCli, &["--yolo"], "--yolo"),
        (
            AgentCli::GeminiCli,
            &["--approvalMode", "yolo"],
            "--approvalMode",
        ),
        (AgentCli::GeminiCli, &["-dy"], "-y"),
        // Aliases and tools approved ahead of time turn approvals off too.
        (AgentCli::Codex, &["--yolo"], "--yolo"),
        (
            AgentCli::ClaudeCode,
            &["--allowedTools", "Bash(*)"],
            "--allowedTools",
        ),
        (
            AgentCli::ClaudeCode,
            &["--allowed-tools=Bash"],
            "--allowed-tools",
        ),
        (
            AgentCli::GeminiCli,
            &["--allowed-tools", "run_shell_command"],
            "--allowed-tools",
        ),
        // TOML lets the key be quoted or spaced.
        (AgentCli::Codex, &["-c", "\"approval_policy\"=never"], "-c"),
        (AgentCli::Codex, &["-c", " sandbox_mode = \"x\""], "-c"),
    ];
    for (cli, args, flag) in refused {
        let found = plan("agent", &request(cli, args)).unwrap_err();
        assert_eq!(
            found,
            LaunchError::Reserved {
                cli,
                flag: flag.to_owned()
            },
            "{cli} {args:?}"
        );
    }
}

#[test]
fn other_flags_values_and_operands_after_a_double_dash_pass() {
    let allowed: [(AgentCli, &[&str]); 7] = [
        (
            AgentCli::ClaudeCode,
            &["--model", "opus", "--", "--settings"],
        ),
        (AgentCli::ClaudeCode, &["-p", "explain"]),
        (AgentCli::Codex, &["-c", "model=o3"]),
        // The rest of a cluster after a flag that takes a value is its value.
        (AgentCli::Codex, &["-mgpt-5-codex"]),
        (AgentCli::Codex, &["resume", "--last"]),
        (AgentCli::GeminiCli, &["-m", "gemini-2.5-pro", "--", "-y"]),
        (AgentCli::OpenCode, &["--yolo", "-a"]),
    ];
    for (cli, args) in allowed {
        assert!(plan("agent", &request(cli, args)).is_ok(), "{cli} {args:?}");
    }
}

#[test]
fn arguments_stay_within_their_limits() {
    let many: Vec<&str> = vec!["x"; MAX_ARGS + 1];
    assert_eq!(
        plan("agent", &request(AgentCli::OpenCode, &many)),
        Err(LaunchError::TooManyArgs)
    );
    let at_limit: Vec<&str> = vec!["x"; MAX_ARGS];
    assert!(plan("agent", &request(AgentCli::OpenCode, &at_limit)).is_ok());
    let long = "x".repeat(MAX_ARG_BYTES + 1);
    assert_eq!(
        plan("agent", &request(AgentCli::OpenCode, &[&long])),
        Err(LaunchError::ArgsTooLong)
    );
    assert_eq!(
        plan("agent", &request(AgentCli::OpenCode, &["a\0b"])),
        Err(LaunchError::Nul)
    );
    assert_eq!(HookCommand::new("", &[]), Err(LaunchError::BadHook));
    // The program is an absolute plain path: never a name found on a PATH (the
    // project's folder may be on it), never `~`, and nothing that needs quoting.
    for bad in [
        "hook",
        "./hook",
        "../bin/hook",
        "~/bin/hook",
        "$HOME/bin/hook",
        "/opt/my tools/hook",
        "/opt/hook;",
        "/opt/a;b",
        "/opt/a=b/hook",
        "/opt/it's/hook",
        "/opt/a\nb/hook",
        "/opt/a\tb/hook",
        "/opt/a\0b/hook",
        "/opt/\u{e9}/hook",
        "/opt/$(touch x)/hook",
    ] {
        assert_eq!(
            HookCommand::new(bad, &["status"]),
            Err(LaunchError::BadHook),
            "{bad:?}"
        );
    }
    assert!(HookCommand::new("/home/dev/.local/bin/tauminus-guard", &["status"]).is_ok());
    assert_eq!(
        HookCommand::new("/usr/bin/hook", &[&"x".repeat(MAX_HOOK_BYTES)]),
        Err(LaunchError::BadHook)
    );
    // Each word costs its quotes and a space, so empty words count too.
    let empty = vec![""; MAX_HOOK_BYTES / 3];
    assert_eq!(
        HookCommand::new("/usr/bin/hook", &empty),
        Err(LaunchError::BadHook)
    );
    assert!(HookCommand::new("/usr/bin/hook", &[""; 8]).is_ok());
}

#[test]
fn the_environment_names_the_launch_and_session_and_holds_nothing_else() {
    for cli in AgentCli::ALL {
        let plan = plan("agent", &request(cli, &[])).unwrap();
        assert_eq!(
            plan.env,
            [
                ("TAUMINUS_AGENT", AGENT.to_owned()),
                ("TAUMINUS_SESSION", SESSION.to_owned())
            ],
            "{cli}"
        );
    }
    let mut plain = request(AgentCli::Codex, &[]);
    plain.session = None;
    assert_eq!(
        plan("codex", &plain).unwrap().env,
        [("TAUMINUS_AGENT", AGENT.to_owned())]
    );
}

#[test]
fn the_matrix_marks_what_each_agent_lacks_with_a_reason() {
    for caps in [None, Some(OsFamily::Posix), Some(OsFamily::Windows)]
        .into_iter()
        .flat_map(matrix)
    {
        assert_eq!(caps.launch, Support::Available, "{}", caps.cli);
        for support in [caps.structured, caps.resume, caps.pre_tool_hook] {
            if let Support::Unavailable(reason)
            | Support::NeedsConsent(reason)
            | Support::Limited(reason) = support
            {
                assert!(!reason.is_empty(), "{}", caps.cli);
            }
        }
        // Every status source says what limits it.
        assert!(caps.status_note.is_some(), "{}", caps.cli);
    }
    assert_eq!(capabilities(AgentCli::Custom, None).status, Source::Process);
    assert!(matches!(
        capabilities(AgentCli::Codex, None).pre_tool_hook,
        Support::NeedsConsent(_)
    ));
}

#[test]
fn the_matrix_follows_the_host_os_for_claude_code_hooks() {
    let posix = capabilities(AgentCli::ClaudeCode, Some(OsFamily::Posix));
    assert_eq!(posix.status, Source::Hook);
    assert_eq!(posix.pre_tool_hook, Support::Available);
    // A Windows host gets no hook in its plan, so the matrix shows none.
    let windows = capabilities(AgentCli::ClaudeCode, Some(OsFamily::Windows));
    assert_eq!(windows.status, Source::Osc7501);
    assert!(matches!(windows.pre_tool_hook, Support::Unavailable(_)));
    let mut request = request(AgentCli::ClaudeCode, &[]);
    request.family = OsFamily::Windows;
    request.hook = Some(HookCommand::new("/usr/bin/hook", &[]).unwrap());
    assert_eq!(plan("claude.exe", &request).unwrap().status, windows.status);
    // Before the host's OS is known, the hook is limited to POSIX hosts.
    let unknown = capabilities(AgentCli::ClaudeCode, None);
    assert!(matches!(unknown.pre_tool_hook, Support::Limited(_)));
    assert!(unknown.status_note.unwrap().contains("POSIX"));
    // The other agents do not depend on the host's OS.
    for cli in AgentCli::ALL
        .into_iter()
        .filter(|&c| c != AgentCli::ClaudeCode)
    {
        let any = capabilities(cli, None);
        assert_eq!(capabilities(cli, Some(OsFamily::Posix)), any, "{cli}");
        assert_eq!(capabilities(cli, Some(OsFamily::Windows)), any, "{cli}");
    }
}

/// An inventory that answers from a table and counts its calls.
#[derive(Default)]
struct Inventory {
    found: Mutex<HashMap<AgentCli, Option<FoundAgent>>>,
    refreshed: Mutex<HashMap<AgentCli, Result<Option<FoundAgent>, InventoryError>>>,
    finds: Mutex<usize>,
    refreshes: Mutex<Vec<AgentCli>>,
}

impl AgentInventory for Inventory {
    fn find<'a>(
        &'a self,
        _host: &'a HostRef,
        cli: AgentCli,
    ) -> BoxFuture<'a, Result<Option<FoundAgent>, InventoryError>> {
        *self.finds.lock().unwrap() += 1;
        let found = self.found.lock().unwrap().get(&cli).cloned().flatten();
        Box::pin(async move { Ok(found) })
    }

    fn refresh<'a>(
        &'a self,
        _host: &'a HostRef,
        cli: AgentCli,
    ) -> BoxFuture<'a, Result<Option<FoundAgent>, InventoryError>> {
        self.refreshes.lock().unwrap().push(cli);
        let result = self
            .refreshed
            .lock()
            .unwrap()
            .get(&cli)
            .cloned()
            .unwrap_or(Ok(None));
        Box::pin(async move { result })
    }
}

fn found(executable: &str) -> FoundAgent {
    FoundAgent {
        executable: executable.into(),
        version: Some("1.0.0".into()),
    }
}

fn host() -> HostRef {
    HostRef::Saved(HostId::parse("web-1").unwrap())
}

#[tokio::test]
async fn an_agent_absent_from_the_inventory_has_no_plan() {
    let inventory = Arc::new(Inventory::default());
    inventory
        .found
        .lock()
        .unwrap()
        .insert(AgentCli::Codex, Some(found("/usr/bin/codex")));
    let launcher = Launcher::new(inventory.clone());
    let error = launcher
        .plan(&host(), "web-1", &request(AgentCli::ClaudeCode, &[]))
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "Not installed on web-1");
    let plan = launcher
        .plan(&host(), "web-1", &request(AgentCli::Codex, &[]))
        .await
        .unwrap();
    assert_eq!(plan.argv[0], "/usr/bin/codex");
    // A custom command never asks the inventory.
    let mut custom = request(AgentCli::Custom, &[]);
    custom.executable = Some("/opt/run".into());
    launcher.plan(&host(), "web-1", &custom).await.unwrap();
    assert_eq!(*inventory.finds.lock().unwrap(), 2);
}

#[tokio::test]
async fn a_launch_not_found_checks_that_agent_once_and_plans_again_with_what_it_found() {
    let inventory = Arc::new(Inventory::default());
    let launcher = Launcher::new(inventory.clone());
    let retried = request(AgentCli::ClaudeCode, &["--model", "opus"]);
    let planned = |executable: &str| plan(executable, &retried).unwrap();
    let cases = [
        (
            Ok(Some(found("/usr/local/bin/claude"))),
            Recheck::Ready {
                agent: found("/usr/local/bin/claude"),
                plan: planned("/usr/local/bin/claude"),
                moved: true,
            },
        ),
        (
            Ok(Some(found("/usr/bin/claude"))),
            Recheck::Ready {
                agent: found("/usr/bin/claude"),
                plan: planned("/usr/bin/claude"),
                moved: false,
            },
        ),
        // A malformed path from the refresh is refused like any other.
        (
            Ok(Some(found(""))),
            Recheck::Refused {
                agent: found(""),
                error: LaunchError::BadExecutable,
            },
        ),
        (
            Ok(Some(found("/usr/bin/cla\nude"))),
            Recheck::Refused {
                agent: found("/usr/bin/cla\nude"),
                error: LaunchError::BadExecutable,
            },
        ),
        (
            Ok(None),
            Recheck::NotInstalled(LaunchError::NotInstalled {
                cli: AgentCli::ClaudeCode,
                host: "web-1".into(),
            }),
        ),
        (
            Err(InventoryError("timed out".into())),
            Recheck::Failed(InventoryError("timed out".into())),
        ),
    ];
    for (answer, expected) in cases {
        inventory.refreshes.lock().unwrap().clear();
        inventory
            .refreshed
            .lock()
            .unwrap()
            .insert(AgentCli::ClaudeCode, answer);
        let recheck = launcher
            .recheck(&host(), "web-1", &retried, "/usr/bin/claude")
            .await;
        assert_eq!(recheck, expected);
        assert_eq!(*inventory.refreshes.lock().unwrap(), [AgentCli::ClaudeCode]);
    }
    // The arguments are planned again too.
    inventory
        .refreshed
        .lock()
        .unwrap()
        .insert(AgentCli::ClaudeCode, Ok(Some(found("/usr/bin/claude"))));
    let refused = request(AgentCli::ClaudeCode, &["--settings", "{}"]);
    assert!(matches!(
        launcher
            .recheck(&host(), "web-1", &refused, "/usr/bin/claude")
            .await,
        Recheck::Refused {
            error: LaunchError::Reserved { .. },
            ..
        }
    ));
    inventory.refreshes.lock().unwrap().clear();
    let mut custom = request(AgentCli::Custom, &[]);
    custom.executable = Some("/opt/run".into());
    assert_eq!(
        launcher
            .recheck(&host(), "web-1", &custom, "/opt/run")
            .await,
        Recheck::NotChecked
    );
    assert!(inventory.refreshes.lock().unwrap().is_empty());
}

#[test]
fn a_claude_code_launch_names_its_conversation_with_a_validated_uuid_only() {
    let id = "4f2c1a90-7b3e-4d6a-9c10-2e8b5d7f3a61";
    let mut launch = request(AgentCli::ClaudeCode, &["--model", "x"]);
    launch.conversation = Some(id.to_owned());
    let plan = plan("/usr/bin/claude", &launch).unwrap();
    // After the approval flags and before the user's words.
    assert_eq!(
        plan.argv,
        [
            "/usr/bin/claude",
            "--permission-mode",
            "default",
            "--session-id",
            id,
            "--model",
            "x"
        ]
    );
    // Anything that is not a lower-case hex UUID is refused, whole.
    for bad in [
        "",
        "abc",
        "4F2C1A90-7B3E-4D6A-9C10-2E8B5D7F3A61",
        "4f2c1a90-7b3e-4d6a-9c10-2e8b5d7f3a6",
        "4f2c1a90-7b3e-4d6a-9c10-2e8b5d7f3a611",
        "4f2c1a907b3e4d6a9c102e8b5d7f3a61----",
        "--dangerously-skip-permissions-aaaaaaaaaaaaaa",
        "4f2c1a90-7b3e-4d6a-9c10-2e8b5d7f3a6g",
    ] {
        launch.conversation = Some(bad.to_owned());
        assert_eq!(
            plan_of(&launch),
            Err(LaunchError::BadConversation),
            "{bad:?}"
        );
    }
    // No other agent takes an id at launch.
    for cli in [AgentCli::Codex, AgentCli::GeminiCli, AgentCli::OpenCode] {
        let mut other = request(cli, &[]);
        other.conversation = Some(id.to_owned());
        assert_eq!(plan_of(&other), Err(LaunchError::BadConversation), "{cli}");
    }
    // The user cannot pass the flag: it would undo the launch's own.
    let user = request(AgentCli::ClaudeCode, &["--session-id", id]);
    assert!(matches!(
        plan_of(&user),
        Err(LaunchError::Reserved { flag, .. }) if flag == "--session-id"
    ));
}

fn plan_of(request: &LaunchRequest) -> Result<(), LaunchError> {
    plan("/usr/bin/agent", request).map(drop)
}

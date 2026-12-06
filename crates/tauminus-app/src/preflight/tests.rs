// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::ports::{ExecError, ExecOutput};
use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Duration;

#[derive(Default)]
struct Memory(Mutex<HostInventory>);
impl InventoryStore for Memory {
    fn get<'a>(&'a self, _: &'a HostRef) -> BoxFuture<'a, Result<HostInventory, StateError>> {
        Box::pin(async { Ok(self.0.lock().unwrap().clone()) })
    }
    fn put<'a>(
        &'a self,
        _: &'a HostRef,
        inventory: &'a HostInventory,
        _: i64,
    ) -> BoxFuture<'a, Result<(), StateError>> {
        Box::pin(async move {
            *self.0.lock().unwrap() = inventory.clone();
            Ok(())
        })
    }
}
/// The login binding every host currently resolves to; tests edit it to repoint a host.
#[derive(Default)]
struct Bind(Mutex<Option<String>>);
impl Bind {
    fn set(&self, binding: &str) {
        *self.0.lock().unwrap() = Some(binding.to_owned());
    }
}
impl HostBindings for Bind {
    fn current<'a>(&'a self, _: &'a HostRef) -> BoxFuture<'a, Result<Option<String>, String>> {
        Box::pin(async { Ok(self.0.lock().unwrap().clone()) })
    }
}
struct Fake {
    responses: Mutex<VecDeque<Result<ExecOutput, ExecError>>>,
    requests: Mutex<Vec<ExecRequest>>,
}
impl HostExec for Fake {
    fn run<'a>(
        &'a self,
        _: &'a HostRef,
        request: ExecRequest,
    ) -> BoxFuture<'a, Result<ExecOutput, ExecError>> {
        self.requests.lock().unwrap().push(request);
        let result = self.responses.lock().unwrap().pop_front().unwrap();
        Box::pin(async move { result })
    }
}
#[expect(
    clippy::unnecessary_wraps,
    reason = "successful fake port response in a queue also containing failures"
)]
fn output(text: &str) -> Result<ExecOutput, ExecError> {
    Ok(ExecOutput {
        post_pin_error: None,
        code: Some(0),
        stdout: text.as_bytes().to_vec(),
        stderr: Vec::new(),
        stopped_at_cap: false,
        truncated: false,
    })
}
fn setup(responses: Vec<Result<ExecOutput, ExecError>>) -> (Preflight, Arc<Fake>) {
    let (preflight, fake, _) = setup_bound(responses);
    (preflight, fake)
}
fn setup_bound(responses: Vec<Result<ExecOutput, ExecError>>) -> (Preflight, Arc<Fake>, Arc<Bind>) {
    let fake = Arc::new(Fake {
        responses: Mutex::new(responses.into()),
        requests: Mutex::new(Vec::new()),
    });
    let bind = Arc::new(Bind::default());
    (
        Preflight::new(fake.clone(), Arc::new(Memory::default()), bind.clone()),
        fake,
        bind,
    )
}
fn round(shell: &str) -> Vec<Result<ExecOutput, ExecError>> {
    vec![
        output("found\tLinux\tx86_64\t6.12\tunknown\tno\n"),
        output(shell),
        output("found\tuser\t1000\t\tunknown\tno\n"),
        output(""),
        output("found\tcodex\t/usr/bin/codex\tcodex 1.0\tyes\tno\n"),
        output("found\topencode\t/usr/bin/opencode\t1.0\tunknown\tno\n"),
        output(""),
        output(""),
    ]
}
#[tokio::test]
async fn linux_macos_windows_fixtures_preserve_paths_versions_login_and_readiness() {
    // Real banners of each platform, with the version a person reads off each one.
    for (family, fixture, expected, version) in [
        (
            OsFamily::Posix,
            "found\tzsh\t/bin/zsh\tzsh 5.9 (x86_64-ubuntu-linux-gnu)\u{1f}0\u{1f}\tunknown\tyes\n",
            "/bin/zsh",
            "5.9",
        ),
        (
            OsFamily::Posix,
            "found\tfish\t/opt/homebrew/bin/fish\tfish, version 3.7.1\u{1f}0\u{1f}\tunknown\tyes\n",
            "/opt/homebrew/bin/fish",
            "3.7.1",
        ),
        (
            OsFamily::Windows,
            "found\tcmd.exe\tC:\\Windows\\System32\\cmd.exe\t\u{1e}Microsoft Windows [Version 10.0.19045.4651]\u{1e}\u{1e} \u{1f}0\u{1f}\tunknown\tyes\n",
            "C:\\Windows\\System32\\cmd.exe",
            "10.0.19045.4651",
        ),
    ] {
        let (preflight, fake) = setup(round(fixture));
        let result = preflight
            .preflight_run(&HostRef::Local, family, 123)
            .await
            .unwrap();
        let shells = &result.probe("shells").unwrap().data;
        assert_eq!(shells.len(), 1);
        assert_eq!(shells[0].path, expected);
        assert_eq!(shells[0].version.as_deref(), Some(version), "{expected}");
        assert!(shells[0].login);
        assert!(!shells.iter().any(|s| s.name == "bash" || s.name == "pwsh"));
        assert_eq!(
            result.probe("codex").unwrap().data[0].signed_in,
            SignIn::SignedIn
        );
        assert_eq!(
            result.probe("opencode").unwrap().data[0].signed_in,
            SignIn::Unknown
        );
        assert_eq!(
            result.probe("claude").unwrap().status,
            CheckStatus::NotFound
        );
        let requests = fake.requests.lock().unwrap();
        assert_eq!(requests.len(), 8);
        for (request, group) in requests.iter().zip(scripts::GROUPS) {
            assert_eq!(request.argv, scripts::argv(family, group));
            assert!(request.live_only);
            assert_eq!(request.timeout, EXEC_TIMEOUT);
            assert_eq!(request.max_output, EXEC_OUTPUT);
            for forbidden in [
                "install ",
                "upgrade ",
                "kill-server",
                "hc ",
                "Set-Content",
                "Remove-Item",
                "sudo ",
            ] {
                assert!(
                    !request.argv.last().unwrap().contains(forbidden),
                    "{forbidden}"
                );
            }
        }
    }
}
#[tokio::test]
async fn failure_keeps_last_known_facts_and_default_shell_but_refuses_new_choice() {
    let fixture = "found\tfish\t/bin/fish\tfish 4\tunknown\tyes\n";
    let mut responses = round(fixture);
    let mut failed = round("");
    failed[1] = Err(ExecError::TimedOut);
    responses.extend(failed);
    let (preflight, _) = setup(responses);
    preflight
        .preflight_run(&HostRef::Local, OsFamily::Posix, 1)
        .await
        .unwrap();
    let selected = preflight
        .set_default_shell(&HostRef::Local, "/bin/fish", 2)
        .await
        .unwrap();
    let result = preflight
        .preflight_run(&HostRef::Local, OsFamily::Posix, 3)
        .await
        .unwrap();
    let shell = result.probe("shells").unwrap();
    assert_eq!(shell.status, CheckStatus::Failed);
    assert_eq!(shell.checked_ms, 3);
    assert_eq!(shell.observed_ms, Some(1));
    assert!(
        result.shell("/bin/fish").is_some(),
        "cached choice remains launchable"
    );
    assert_eq!(shell.reason.as_deref(), Some(Reason::Timeout.message()));
    assert_eq!(shell.data, selected.probe("shells").unwrap().data);
    assert_eq!(result.default_shell.as_deref(), Some("/bin/fish"));
    assert!(
        preflight
            .set_default_shell(&HostRef::Local, "/bin/fish", 4)
            .await
            .is_err()
    );
}
#[tokio::test]
async fn truncation_excess_bytes_and_nonzero_are_failed_never_missing() {
    let mut responses = round("");
    responses[0] = Ok(ExecOutput {
        post_pin_error: None,
        code: Some(0),
        stdout: vec![],
        stderr: Vec::new(),
        stopped_at_cap: false,
        truncated: true,
    });
    responses[1] = Ok(ExecOutput {
        post_pin_error: None,
        code: Some(0),
        stdout: vec![b'x'; EXEC_OUTPUT + 1],
        stderr: Vec::new(),
        stopped_at_cap: false,
        truncated: false,
    });
    responses[2] = Ok(ExecOutput {
        post_pin_error: None,
        code: Some(1),
        stdout: vec![],
        stderr: Vec::new(),
        stopped_at_cap: false,
        truncated: false,
    });
    let (preflight, _) = setup(responses);
    let result = preflight
        .preflight_run(&HostRef::Local, OsFamily::Posix, 0)
        .await
        .unwrap();
    for group in ["os", "shells", "access"] {
        assert_eq!(result.probe(group).unwrap().status, CheckStatus::Failed);
    }
}
#[test]
fn malformed_probe_output_is_failed_and_unsupported_has_a_reason() {
    for bytes in [b"banner".as_slice(), b"found\tx\t\t1\tunknown\tno", &[255]] {
        assert!(parse("shells", bytes).is_err());
    }
    // What a host wrote after `unsupported` is never kept: the reason is a fixed message.
    let hostile = b"unsupported\ttoken=abc\n";
    let result = parse("runtimes", hostile).unwrap();
    assert_eq!(result.0, CheckStatus::Unsupported);
    let merged = merge_probe("runtimes", None, parse_reason("runtimes", hostile), 1);
    assert_eq!(
        merged.reason.as_deref(),
        Some(Reason::Unsupported.message())
    );
}

struct Hung;
impl HostExec for Hung {
    fn run<'a>(
        &'a self,
        _: &'a HostRef,
        _: ExecRequest,
    ) -> BoxFuture<'a, Result<ExecOutput, ExecError>> {
        Box::pin(std::future::pending())
    }
}
#[tokio::test(start_paused = true)]
async fn a_port_that_never_returns_is_still_bounded_to_fifteen_seconds_per_probe() {
    let preflight = Preflight::new(
        Arc::new(Hung),
        Arc::new(Memory::default()),
        Arc::new(Bind::default()),
    );
    let result = preflight
        .preflight_run(&HostRef::Local, OsFamily::Posix, 0)
        .await
        .unwrap();
    assert_eq!(result.probes.len(), 8);
    for probe in result.probes {
        assert_eq!(probe.status, CheckStatus::Failed);
        assert_eq!(probe.reason.as_deref(), Some("probe exceeded 15 s"));
    }
}
#[tokio::test]
async fn remote_windows_is_unsupported_and_runs_no_guessed_login_shell_command() {
    let (preflight, fake) = setup(Vec::new());
    let host = HostRef::Saved(tauminus_domain::HostId::parse("windows").unwrap());
    let inventory = preflight
        .preflight_run(&host, OsFamily::Windows, 42)
        .await
        .unwrap();
    assert!(fake.requests.lock().unwrap().is_empty());
    assert!(
        inventory
            .probes
            .iter()
            .all(|p| p.status == CheckStatus::Unsupported && p.reason.is_some())
    );
}

/// The version a recognized banner gives for a tool, by the test's own table of banner
/// prefixes: the text after the prefix up to the first space or parenthesis. A line that
/// starts with none of the tool's prefixes is not read. Written here, apart from the probe.
fn independent_version(tool: &str, text: &str) -> Option<String> {
    let prefixes: &[&str] = match tool.trim_end_matches(".exe") {
        "bash" | "rbash" | "sh" => &["GNU bash, version "],
        "zsh" => &["zsh "],
        "fish" => &["fish, version "],
        "tcsh" | "csh" => &["tcsh "],
        "pwsh" => &["PowerShell "],
        "xonsh" => &["xonsh/"],
        "yash" => &["Yet another shell, version "],
        "mksh" => &["@(#)MIRBSD KSH ", "@(#)LEGACY KSH "],
        _ => &[],
    };
    if tool == "ksh" {
        // ksh93 prints `  version         sh (AT&T Research) 93u+m/1.0.8`; the version is the
        // last word of that line.
        for line in text.lines() {
            if line.trim_start().starts_with("version ") {
                return line.split_whitespace().last().map(str::to_owned);
            }
        }
        return None;
    }
    let tool = tool.trim_end_matches(".exe");
    for line in text.lines() {
        let line = line.trim();
        if tool == "cmd"
            && let Some(rest) = line.strip_prefix("Microsoft Windows [Version ")
        {
            return rest.strip_suffix(']').map(str::to_owned);
        }
        let dotted = line.contains('.') && line.chars().all(|c| c.is_ascii_digit() || c == '.');
        if matches!(tool, "nu" | "elvish" | "powershell") && dotted {
            return Some(line.to_owned());
        }
        for prefix in prefixes {
            if let Some(rest) = line.trim().strip_prefix(prefix) {
                let end = rest.find([' ', '(']).unwrap_or(rest.len());
                return Some(rest[..end].to_owned());
            }
        }
    }
    None
}

/// What the test itself found: installed shell path to version, `None` when the shell
/// has no version command. Nothing here calls the production script or parser.
type Shells = std::collections::BTreeMap<String, Option<String>>;

/// The shells the test knows by name, from shells(5) and the usual packages, written here
/// and not taken from the probe. `busybox` is a multi-call binary and not a shell; the
/// test never expects it (the production list says why).
#[cfg(unix)]
const INDEPENDENT_SHELLS: [&str; 23] = [
    "sh", "bash", "dash", "ksh", "mksh", "pdksh", "oksh", "zsh", "fish", "csh", "tcsh", "rbash",
    "nu", "elvish", "xonsh", "ash", "busybox", "yash", "posh", "es", "rc", "scsh", "pwsh",
];

/// Programs a shells file may list that exit at once or never read a command. Written
/// here and not taken from the production predicate; the probe must not report them.
#[cfg(unix)]
const EXITS_AT_ONCE: [&str; 12] = [
    "false",
    "true",
    "nologin",
    "git-shell",
    "scponly",
    "rssh",
    "sync",
    "halt",
    "poweroff",
    "reboot",
    "shutdown",
    "smrsh",
];

/// The independent list and the production one must name the same programs, so a name added
/// to one and not the other fails here with both sides listed.
#[cfg(unix)]
#[test]
fn the_independent_non_interactive_list_matches_the_production_list() {
    use std::collections::BTreeSet;
    let independent: BTreeSet<_> = EXITS_AT_ONCE.into_iter().collect();
    let production: BTreeSet<_> = tauminus_domain::preflight::NON_INTERACTIVE_SHELLS
        .into_iter()
        .collect();
    let extra_in_test: Vec<_> = independent.difference(&production).collect();
    let absent_from_test: Vec<_> = production.difference(&independent).collect();
    assert!(
        extra_in_test.is_empty() && absent_from_test.is_empty(),
        "in the test list only: {extra_in_test:?}; in NON_INTERACTIVE_SHELLS only: {absent_from_test:?}"
    );
}

#[cfg(unix)]
fn known_shell_names() -> impl Iterator<Item = &'static str> {
    INDEPENDENT_SHELLS
        .into_iter()
        .filter(|name| *name != "busybox")
}

/// Why `actual` differs from `expected`: shells omitted, shells invented, versions dropped
/// or different. Empty when they match.
fn shell_differences(expected: &Shells, actual: &Shells) -> Vec<String> {
    let mut found = Vec::new();
    for (path, version) in expected {
        match actual.get(path) {
            None => found.push(format!("omitted installed shell {path}")),
            Some(got) if got != version => {
                found.push(format!(
                    "{path}: expected {version:?}, probe reported {got:?}"
                ));
            }
            Some(_) => {}
        }
    }
    for path in actual.keys().filter(|p| !expected.contains_key(*p)) {
        found.push(format!("reported {path}, which is not an installed shell"));
    }
    found
}

#[test]
fn the_shell_comparison_fails_on_dropped_versions_and_omitted_shells() {
    let expected: Shells = [
        (
            "/bin/bash".to_owned(),
            Some("GNU bash, version 5".to_owned()),
        ),
        ("/bin/dash".to_owned(), None),
    ]
    .into();
    assert_eq!(
        shell_differences(&expected, &expected),
        Vec::<String>::new()
    );
    let mut dropped = expected.clone();
    dropped.insert("/bin/bash".into(), None);
    assert_eq!(shell_differences(&expected, &dropped).len(), 1);
    let mut omitted = expected.clone();
    omitted.remove("/bin/dash");
    assert_eq!(shell_differences(&expected, &omitted).len(), 1);
    let mut invented = expected.clone();
    invented.insert("/bin/ghost".into(), None);
    assert_eq!(shell_differences(&expected, &invented).len(), 1);
}

/// Depends on the host, on purpose: it compares the probe with the shells actually installed
/// here, so it reads the inherited PATH and `$SHELL`, `/bin/sh`, `getent` or `dscl`, and the
/// shells file it is given. Every other stub test builds its own PATH and environment.
///
/// Linux and macOS: the expected shells come from `command -v` and `--version` run here,
/// the candidate list of the probe (login shell, a fixed list, /etc/shells) rewritten
/// independently. Windows keeps the fixture test above; its live check is the one under
/// `cfg(windows)`.
#[cfg(unix)]
#[tokio::test]
async fn live_shell_probe_reports_the_installed_shells_paths_and_versions() {
    let _ = live_shell_comparison("/etc/shells", None).await;
}

/// The same comparison with a shells file that lists programs which exit at once (smrsh
/// among them, as an executable file of its own). The
/// probe reads the path given here instead of /etc/shells (the script text is replaced,
/// so production keeps no test seam), and the test's own expectation omits them.
#[cfg(unix)]
#[tokio::test]
async fn live_shell_probe_omits_non_interactive_entries_of_a_shells_file() {
    let file = std::env::temp_dir().join(format!("tauminus-etc-shells-{}", std::process::id()));
    // An executable smrsh of its own, since the system rarely has one to list.
    let tools = std::env::temp_dir().join(format!("tauminus-smrsh-{}", std::process::id()));
    stub_shells(&tools, &[("smrsh", "#!/bin/sh\nexit 0\n")]);
    std::fs::write(
        &file,
        format!(
            "/bin/bash\n/usr/sbin/nologin\n/bin/false\n/usr/bin/git-shell\n/bin/sync\n/bin/true\n{}\n",
            tools.join("smrsh").display()
        ),
    )
    .unwrap();
    let _ = live_shell_comparison(file.to_str().unwrap(), None).await;
    std::fs::remove_file(&file).unwrap();
    std::fs::remove_dir_all(&tools).unwrap();
}

/// The shells this machine has, by the test's own rule and independent of the probe.
#[cfg(unix)]
async fn expected_shells(shells_file: &str, path_env: Option<&str>) -> Shells {
    let with_path = |command: &mut tokio::process::Command| {
        if let Some(path) = &path_env {
            command.env("PATH", path);
        }
    };
    let sh = |script: &str, arg: &str| {
        let (script, arg) = (script.to_owned(), arg.to_owned());
        let mut command = tokio::process::Command::new("sh");
        command.args(["-c", &script, "sh", &arg]);
        with_path(&mut command);
        async move {
            let out = command.output().await.unwrap();
            out.status
                .success()
                .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
        }
    };
    // The account shell, looked up the way the platform keeps it: getent on Linux,
    // dscl on macOS, $SHELL only when neither exists. It may sit outside PATH and
    // /etc/shells, and then it still counts as installed.
    let uid = sh("id -u", "").await.unwrap();
    let user = sh("id -un", "").await.unwrap();
    let account_shell = if let Some(entry) = sh("getent passwd \"$1\"", &uid).await {
        entry.rsplit(':').next().unwrap_or("").to_owned()
    } else if let Some(entry) = sh("dscl . -read \"/Users/$1\" UserShell", &user).await {
        entry.trim_start_matches("UserShell:").trim().to_owned()
    } else {
        std::env::var("SHELL").unwrap_or_default()
    };
    let mut candidates: Vec<String> = vec![account_shell];
    candidates.extend(known_shell_names().map(String::from));
    if let Ok(list) = std::fs::read_to_string(shells_file) {
        candidates.extend(
            list.lines()
                .filter(|l| l.starts_with('/'))
                .map(String::from),
        );
    }
    let mut expected = Shells::new();
    for candidate in candidates.into_iter().filter(|c| !c.is_empty()) {
        let Some(path) = sh("command -v \"$1\"", &candidate).await else {
            continue;
        };
        let meta = std::fs::metadata(&path);
        let executable = meta.is_ok_and(|m| {
            use std::os::unix::fs::PermissionsExt;
            m.is_file() && m.permissions().mode() & 0o111 != 0
        });
        let name = path.rsplit('/').next().unwrap_or("");
        if !path.starts_with('/')
            || !executable
            || expected.contains_key(&path)
            || EXITS_AT_ONCE.contains(&name)
        {
            continue;
        }
        // The test's own rule: every installed shell it knows by name is asked for
        // `--version` with stdin closed, and a version counts when it exits 0 with text.
        // Other programs listed in /etc/shells (tmux, nologin) get none.
        let base = path.rsplit('/').next().unwrap_or("");
        let version = if known_shell_names().any(|name| name == base) {
            let out = tokio::process::Command::new(&path)
                .arg("--version")
                .stdin(std::process::Stdio::null())
                .output()
                .await
                .unwrap();
            let both = [out.stdout.clone(), out.stderr.clone()].concat();
            let text = String::from_utf8_lossy(&both).replace('\r', "");
            (out.status.success() && !text.trim().is_empty())
                .then(|| independent_version(base, &text))
                .flatten()
        } else {
            None
        };
        expected.insert(path, version);
    }
    assert!(!expected.is_empty(), "this machine has no shell at all");
    expected
}

#[cfg(unix)]
async fn live_shell_comparison(shells_file: &str, stubs: Option<&std::path::Path>) -> Shells {
    // With stubs, a directory of stub shells goes first on the PATH of the test's own lookups
    // and of the probe, so recognized banners of shells this machine lacks are compared too.
    let path_env = stubs.map(|dir| {
        format!(
            "{}:{}",
            dir.display(),
            std::env::var("PATH").unwrap_or_default()
        )
    });
    let expected = expected_shells(shells_file, path_env.as_deref()).await;

    let argv = scripts::argv(OsFamily::Posix, "shells");
    let script = argv[2].replace("/etc/shells", shells_file);
    let mut probe = tokio::process::Command::new(&argv[0]);
    probe.args(["-c", &script]);
    if let Some(path) = &path_env {
        probe.env("PATH", path);
    }
    let output = probe.output().await.unwrap();
    assert!(output.status.success());
    let (status, _, shells) = parse("shells", &output.stdout).unwrap();
    assert_eq!(status, CheckStatus::Found);
    let actual: Shells = shells
        .into_iter()
        .map(|s| (s.path, s.version.map(|v| v.trim().to_owned())))
        .collect();
    let differences = shell_differences(&expected, &actual);
    assert!(differences.is_empty(), "{differences:#?}");
    for path in actual.keys() {
        let name = path.rsplit('/').next().unwrap_or("");
        assert!(
            !EXITS_AT_ONCE.contains(&name),
            "{path} cannot host a terminal"
        );
    }
    expected
}

#[cfg(windows)]
#[tokio::test]
async fn posix_shell_script_executes_with_git_sh_on_windows_when_available() {
    let git_sh = std::path::Path::new("C:/Program Files/Git/bin/sh.exe");
    if !git_sh.is_file() {
        return;
    }
    let argv = scripts::argv(OsFamily::Posix, "shells");
    let output = tokio::process::Command::new(git_sh)
        .args(&argv[1..])
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let (status, _, shells) = parse("shells", &output.stdout).unwrap();
    assert_eq!(status, CheckStatus::Found);
    assert!(
        shells
            .iter()
            .any(|shell| shell.name == "sh" || shell.name == "bash")
    );
}

#[tokio::test]
async fn rebinding_an_inventory_clears_previous_account_shell_preference() {
    let fixture = "found\tfish\t/bin/fish\t4\tunknown\tyes\n";
    let mut responses = round(fixture);
    responses.extend(round(""));
    let (preflight, _, bind) = setup_bound(responses);
    bind.set("account-a");
    preflight
        .run_bound(
            &HostRef::Local,
            OsFamily::Posix,
            1,
            Some("account-a".into()),
        )
        .await
        .unwrap();
    preflight
        .set_default_shell(&HostRef::Local, "/bin/fish", 2)
        .await
        .unwrap();
    bind.set("account-b");
    let inventory = preflight
        .run_bound(
            &HostRef::Local,
            OsFamily::Posix,
            3,
            Some("account-b".into()),
        )
        .await
        .unwrap();
    assert!(inventory.default_shell.is_none());
    assert_eq!(inventory.host_binding.as_deref(), Some("account-b"));
}
#[tokio::test]
async fn transport_failure_is_persisted_without_erasing_last_success_or_preference() {
    let (preflight, fake) = setup(round("found\tfish\t/bin/fish\t4\tunknown\tyes\n"));
    let before = preflight
        .preflight_run(&HostRef::Local, OsFamily::Posix, 10)
        .await
        .unwrap();
    preflight
        .set_default_shell(&HostRef::Local, "/bin/fish", 11)
        .await
        .unwrap();
    let failed = preflight
        .failed(&HostRef::Local, Reason::NotConnected, 20, Ok(None))
        .await
        .unwrap();
    assert_eq!(
        preflight.inventory_get(&HostRef::Local).await.unwrap(),
        failed
    );
    assert_eq!(
        failed.probe("shells").unwrap().data,
        before.probe("shells").unwrap().data
    );
    assert_eq!(failed.probe("shells").unwrap().observed_ms, Some(10));
    assert_eq!(failed.default_shell.as_deref(), Some("/bin/fish"));
    assert_eq!(
        fake.requests.lock().unwrap().len(),
        8,
        "cache reads execute nothing"
    );
}
#[cfg(windows)]
#[tokio::test]
async fn real_posix_version_and_auth_producers_do_not_mask_over_cap_output() {
    let git_sh = std::path::Path::new("C:/Program Files/Git/bin/sh.exe");
    if !git_sh.is_file() {
        return;
    }
    let directory = std::env::temp_dir().join(format!("tauminus-probe-cap-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let program = directory.join("codex");
    for oversized_auth in [false, true] {
        let body = if oversized_auth {
            "#!/bin/sh\nif [ \"$1\" = --version ]; then echo codex; else head -c 1100000 /dev/zero | tr '\\0' x; fi\n"
        } else {
            "#!/bin/sh\nhead -c 1100000 /dev/zero | tr '\\0' x\n"
        };
        std::fs::write(&program, body).unwrap();
        let argv = scripts::argv(OsFamily::Posix, "codex");
        let directory_text = directory.to_string_lossy().replace('\\', "/");
        let output = tokio::process::Command::new(git_sh)
            .args(&argv[1..])
            .env(
                "PATH",
                format!("{directory_text};C:/Program Files/Git/usr/bin"),
            )
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            output.stdout.len() > EXEC_OUTPUT,
            "producer must not silently cut: {}",
            output.stdout.len()
        );
    }
    std::fs::remove_file(program).unwrap();
    std::fs::remove_dir(directory).unwrap();
}

fn saved() -> HostRef {
    HostRef::Saved(tauminus_domain::HostId::parse("prod").unwrap())
}
async fn checked_under(preflight: &Preflight, binding: &str, at: i64) -> HostInventory {
    preflight
        .run_bound(&saved(), OsFamily::Posix, at, Some(binding.into()))
        .await
        .unwrap()
}

#[tokio::test]
async fn saved_host_checks_the_live_server_separately_from_the_installed_tmux_client() {
    let cases = [
        (
            "3.1c\n",
            0,
            true,
            Some(tauminus_domain::preflight::TMUX_SERVER_TOO_OLD),
        ),
        (
            "unreadable\n",
            0,
            false,
            Some(tauminus_domain::preflight::TMUX_SERVER_UNVERIFIED),
        ),
        (
            "no server running on /tmp/tmux-1000/default\n",
            1,
            false,
            None,
        ),
        ("3.4\n", 0, false, None),
    ];
    let mut responses = Vec::new();
    for (server, code, _, _) in cases {
        let mut scan = round("found\tfish\t/bin/fish\t4\tunknown\tyes\n");
        scan[7] = output("found\ttmux\t/usr/bin/tmux\ttmux 3.2\tunknown\tno\n");
        responses.extend(scan);
        let mut reply = output(server).unwrap();
        reply.code = Some(code);
        responses.push(Ok(reply));
    }
    let (preflight, exec, bind) = setup_bound(responses);
    bind.set("endpoint");
    for (at, (_, _, needs_update, note)) in cases.into_iter().enumerate() {
        let inventory = checked_under(&preflight, "endpoint", i64::try_from(at).unwrap()).await;
        let runtimes = inventory.probe("runtimes").unwrap();
        assert_eq!(runtimes.data[0].version.as_deref(), Some("3.2"));
        assert_eq!(runtimes.reason.as_deref(), note);
        assert_eq!(inventory.tmux_control().needs_update, needs_update);
        assert_eq!(
            exec.requests.lock().unwrap().last().unwrap().argv,
            crate::host_access::server_version_request().argv
        );
    }
}

#[tokio::test]
async fn a_repointed_host_returns_no_facts_from_its_previous_endpoint() {
    let mut responses = round("found\tfish\t/bin/fish\t4\tunknown\tyes\n");
    responses.extend(round("found\tzsh\t/bin/zsh\t5\tunknown\tyes\n"));
    let (preflight, _, bind) = setup_bound(responses);
    bind.set("endpoint-a");
    checked_under(&preflight, "endpoint-a", 1).await;
    preflight
        .set_default_shell(&saved(), "/bin/fish", 2)
        .await
        .unwrap();
    assert_eq!(
        preflight
            .inventory_get(&saved())
            .await
            .unwrap()
            .default_shell
            .as_deref(),
        Some("/bin/fish")
    );

    bind.set("endpoint-b");
    let cached = preflight.inventory_get(&saved()).await.unwrap();
    assert!(
        cached.probes.is_empty(),
        "endpoint A tools and access facts"
    );
    assert!(cached.default_shell.is_none());
    assert!(
        preflight
            .set_default_shell(&saved(), "/bin/fish", 3)
            .await
            .is_err(),
        "a shell from endpoint A cannot be chosen for endpoint B"
    );

    let after = checked_under(&preflight, "endpoint-b", 4).await;
    assert!(after.shell("/bin/zsh").is_some() && after.shell("/bin/fish").is_none());
}

#[tokio::test]
async fn a_failed_lease_for_a_repointed_host_drops_the_old_endpoint_facts() {
    let (preflight, _, bind) = setup_bound(round("found\tfish\t/bin/fish\t4\tunknown\tyes\n"));
    bind.set("endpoint-a");
    checked_under(&preflight, "endpoint-a", 1).await;
    bind.set("endpoint-b");
    let failed = preflight
        .failed(
            &saved(),
            Reason::ConnectFailed,
            5,
            Ok(Some("endpoint-b".into())),
        )
        .await
        .unwrap();
    assert!(failed.default_shell.is_none());
    for probe in &failed.probes {
        assert_eq!(probe.status, CheckStatus::Failed);
        assert!(
            probe.data.is_empty(),
            "{} kept endpoint A data",
            probe.group
        );
        assert_eq!(probe.observed_ms, None);
    }
    assert_eq!(failed.host_binding.as_deref(), Some("endpoint-b"));
    assert_eq!(preflight.inventory_get(&saved()).await.unwrap(), failed);
}

#[tokio::test]
async fn a_lease_that_finishes_after_the_endpoint_was_edited_writes_nothing() {
    let mut responses = round("found\tzsh\t/bin/zsh\t5\tunknown\tyes\n");
    responses.extend(round("found\tfish\t/bin/fish\t4\tunknown\tyes\n"));
    let (preflight, fake, bind) = setup_bound(responses);
    // Endpoint A's lease is acquired, the host is repointed to B, and the
    // refresh for B saves and gets a default before A's lease reaches the store.
    bind.set("endpoint-b");
    checked_under(&preflight, "endpoint-b", 2).await;
    let chosen = preflight
        .set_default_shell(&saved(), "/bin/zsh", 3)
        .await
        .unwrap();
    let late = preflight
        .run_bound(&saved(), OsFamily::Posix, 4, Some("endpoint-a".into()))
        .await;
    assert!(late.is_err(), "the old lease must be discarded");
    assert_eq!(fake.requests.lock().unwrap().len(), 8, "no probe ran for A");
    let now = preflight.inventory_get(&saved()).await.unwrap();
    assert_eq!(now, chosen);
    assert_eq!(now.default_shell.as_deref(), Some("/bin/zsh"));
}

/// Repoints the host while the first probe is running.
struct Repoints {
    bind: Arc<Bind>,
}
impl HostExec for Repoints {
    fn run<'a>(
        &'a self,
        _: &'a HostRef,
        _: ExecRequest,
    ) -> BoxFuture<'a, Result<ExecOutput, ExecError>> {
        self.bind.set("endpoint-b");
        Box::pin(async { output("found\tfish\t/bin/fish\t4\tunknown\tyes\n") })
    }
}
#[tokio::test]
async fn an_endpoint_edit_during_a_refresh_discards_that_refresh() {
    let bind = Arc::new(Bind::default());
    bind.set("endpoint-a");
    let preflight = Preflight::new(
        Arc::new(Repoints { bind: bind.clone() }),
        Arc::new(Memory::default()),
        bind.clone(),
    );
    let result = preflight
        .run_bound(&saved(), OsFamily::Posix, 1, Some("endpoint-a".into()))
        .await;
    assert!(result.is_err());
    assert!(
        preflight
            .store
            .get(&saved())
            .await
            .unwrap()
            .probes
            .is_empty(),
        "nothing was stored for the superseded binding"
    );
}

#[test]
fn windows_scripts_bound_native_bytes_before_any_line_parsing() {
    for group in scripts::GROUPS {
        let script = scripts::windows(group);
        // A native command piped into a cmdlet is line-buffered by PowerShell first.
        for forbidden in ["2>&1", "| ForEach-Object { [Console]::Write"] {
            assert!(!script.contains(forbidden), "{group}: {forbidden}");
        }
        for required in [
            "Process]::Start",
            "BaseStream",
            "ReadAsync",
            "WaitAny",
            "$limit = 4000",
            "$process.Kill()",
            "'over-cap'",
        ] {
            assert!(script.contains(required), "{group}: {required}");
        }
        // Every native call goes through the bounded reader.
        assert!(!script.contains("& $path"), "{group}");
    }
}

#[test]
fn a_tool_over_the_capture_limit_fails_the_group_instead_of_reporting_a_version() {
    let over = scripts::OVER_CAP;
    let version = format!(
        "found\tcodex\tC:\\codex.exe\t{}\u{1f}{over}\u{1f}\tunknown\tno\n",
        "x".repeat(4000)
    );
    assert_eq!(parse("codex", version.as_bytes()).unwrap_err(), TOOL_CAP);
    let auth = format!(
        "found\tcodex\tC:\\codex.exe\t1\u{1f}0\u{1f}\tunknown\tno\nauth\tcodex\t{}\u{1f}{over}\u{1f}\n",
        "x".repeat(4000)
    );
    assert_eq!(parse("codex", auth.as_bytes()).unwrap_err(), TOOL_CAP);
}

#[tokio::test]
async fn an_over_cap_report_from_a_windows_host_is_failed_with_its_reason() {
    let report = format!(
        "found\tcodex\tC:\\codex.exe\t{}\u{1f}over-cap\u{1f}\tunknown\tno\n",
        "x".repeat(4000)
    );
    let mut responses = round("");
    responses[4] = output(&report);
    let (preflight, _) = setup(responses);
    let result = preflight
        .preflight_run(&HostRef::Local, OsFamily::Windows, 1)
        .await
        .unwrap();
    let probe = result.probe("codex").unwrap();
    assert_eq!(probe.status, CheckStatus::Failed);
    assert_eq!(probe.reason.as_deref(), Some(TOOL_CAP));
}

/// Runs the real helper when a PowerShell is installed; on a machine without one the
/// regression above is structural only. The producer is PowerShell itself, which
/// writes megabytes and no newline.
#[tokio::test]
async fn the_windows_helper_stops_a_newline_free_producer_at_its_limit() {
    let mut found = None;
    for name in ["pwsh", "powershell"] {
        let probe = tokio::process::Command::new(name)
            .args(["-NoLogo", "-NoProfile", "-Command", "exit 0"])
            .output()
            .await;
        if probe.is_ok_and(|out| out.status.success()) {
            found = Some(name);
            break;
        }
    }
    let Some(shell) = found else {
        return;
    };
    let script = format!(
        "{}\n$r = Native ((Get-Command '{shell}' -CommandType Application | Select-Object -First 1).Source) @('-NoLogo','-NoProfile','-Command','[Console]::Out.Write([string]::new([char]120,3000000)); Start-Sleep 30')\n[Console]::Write($r)\n",
        scripts::windows_prelude()
    );
    let started = std::time::Instant::now();
    let out = tokio::process::Command::new(shell)
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            &script,
        ])
        .output()
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "waited for the producer"
    );
    assert!(text.len() < 4200, "{} bytes reached the caller", text.len());
    assert!(
        text.ends_with(&format!("\u{1f}{}\u{1f}", scripts::OVER_CAP)),
        "{text}"
    );
}

#[tokio::test]
async fn a_failure_for_a_superseded_endpoint_leaves_the_new_inventory_intact() {
    let mut responses = round("found\tfish\t/bin/fish\t4\tunknown\tyes\n");
    responses.extend(round("found\tzsh\t/bin/zsh\t5\tunknown\tyes\n"));
    let (preflight, _, bind) = setup_bound(responses);
    bind.set("endpoint-a");
    // The check for A starts: its binding is captured, then the host is repointed to B
    // and B gets a successful inventory and a chosen default.
    let attempted = Ok(Some("endpoint-a".to_owned()));
    bind.set("endpoint-b");
    checked_under(&preflight, "endpoint-b", 2).await;
    let chosen = preflight
        .set_default_shell(&saved(), "/bin/fish", 3)
        .await
        .unwrap();
    // A's connection then fails.
    let late = preflight
        .failed(&saved(), Reason::ConnectFailed, 9, attempted)
        .await;
    assert!(late.is_err(), "A's error must not be recorded under B");
    let now = preflight.inventory_get(&saved()).await.unwrap();
    assert_eq!(now, chosen);
    assert!(now.probes.iter().all(|p| p.status != CheckStatus::Failed));
    assert_eq!(now.probe("shells").unwrap().observed_ms, Some(2));
    // A new default is still allowed without a recheck.
    preflight
        .set_default_shell(&saved(), "/bin/fish", 10)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_failure_for_b_after_an_a_to_b_to_a_edit_leaves_a_intact() {
    let (preflight, _, bind) = setup_bound(round("found\tfish\t/bin/fish\t4\tunknown\tyes\n"));
    bind.set("endpoint-a");
    checked_under(&preflight, "endpoint-a", 1).await;
    let chosen = preflight
        .set_default_shell(&saved(), "/bin/fish", 2)
        .await
        .unwrap();
    // The acquisition resolved endpoint B and failed; the host is back at A when the
    // failure is saved. A second lookup would say "endpoint-a" and accept it.
    let late = preflight
        .failed(
            &saved(),
            Reason::ConnectFailed,
            9,
            Ok(Some("endpoint-b".into())),
        )
        .await;
    assert!(late.is_err(), "B's error must not be recorded against A");
    let now = preflight.inventory_get(&saved()).await.unwrap();
    assert_eq!(now, chosen);
    assert!(now.probes.iter().all(|p| p.status != CheckStatus::Failed));
    preflight
        .set_default_shell(&saved(), "/bin/fish", 10)
        .await
        .unwrap();
}

/// The machine the fixture test describes, as the raw inputs a person would collect:
/// installed shell, and what its version command printed (`None` when it has none).
/// The expected set below is derived from these and from nothing the probe printed.
const RAW_MACHINE: [(&str, Option<&str>); 16] = [
    ("/bin/sh", None),
    (
        "/bin/bash",
        Some("GNU bash, version 5.2.21(1)-release (x86_64-pc-linux-gnu)\n"),
    ),
    ("/bin/dash", None),
    ("/usr/bin/zsh", Some("zsh 5.9 (x86_64-ubuntu-linux-gnu)\n")),
    ("/usr/bin/fish", Some("fish, version 4.0.2\n")),
    (
        "/usr/bin/ksh",
        Some("  version         sh (AT&T Research) 93u+m/1.0.8\n"),
    ),
    (
        "/bin/csh",
        Some(
            "tcsh 6.24.10 (Astron) 2023-03-14 (x86_64-unknown-linux) options wide,nls,dl,al,kan,sm,rh,nd,color,filec\n",
        ),
    ),
    (
        "/bin/tcsh",
        Some(
            "tcsh 6.24.10 (Astron) 2023-03-14 (x86_64-unknown-linux) options wide,nls,dl,al,kan,sm,rh,nd,color,filec\n",
        ),
    ),
    (
        "/bin/rbash",
        Some("GNU bash, version 5.2.21(1)-release (x86_64-pc-linux-gnu)\n"),
    ),
    ("/usr/bin/nu", Some("0.99.1\n")),
    ("/usr/bin/elvish", Some("0.21.0\n")),
    ("/usr/bin/xonsh", Some("xonsh/0.18.4\n")),
    ("/usr/bin/pwsh", Some("PowerShell 7.4.5\n")),
    ("/bin/mksh", Some("@(#)MIRBSD KSH R59 2020/10/31\n")),
    ("/bin/pdksh", Some("@(#)PD KSH v5.2.14 99/07/13.2\n")),
    ("/bin/oksh", Some("oksh 7.5\n")),
];

/// The versions a person reads off the raw outputs above, written by hand and in the same
/// order. They are not derived by any rule, so a rule that drops part of one fails here.
const EXPECTED_VERSIONS: [Option<&str>; 16] = [
    None,
    Some("5.2.21"),
    None,
    Some("5.9"),
    Some("4.0.2"),
    Some("93u+m/1.0.8"),
    Some("6.24.10"),
    Some("6.24.10"),
    Some("5.2.21"),
    Some("0.99.1"),
    Some("0.21.0"),
    Some("0.18.4"),
    Some("7.4.5"),
    Some("R59"),
    Some("5.2.14"),
    Some("7.5"),
];

fn expected_from_raw() -> Shells {
    RAW_MACHINE
        .iter()
        .zip(EXPECTED_VERSIONS)
        .map(|((path, _), version)| ((*path).to_owned(), version.map(str::to_owned)))
        .collect()
}

/// What the probe printed for that machine, one record per shell.
fn probe_text(machine: &[(&str, Option<&str>)]) -> String {
    use std::fmt::Write as _;
    let mut text = String::new();
    for (path, raw) in machine {
        let name = path.rsplit('/').next().unwrap();
        let version = raw.map_or(String::new(), |out| {
            format!("{}\u{1f}0\u{1f}", out.replace('\n', "\u{1e}"))
        });
        writeln!(text, "found\t{name}\t{path}\t{version}\tunknown\tno").unwrap();
    }
    text
}

fn reported(text: &str) -> Shells {
    let (status, _, shells) = parse("shells", text.as_bytes()).unwrap();
    assert_eq!(status, CheckStatus::Found);
    shells
        .into_iter()
        .map(|s| (s.path, s.version.map(|v| v.trim().to_owned())))
        .collect()
}

#[test]
fn fixture_shells_match_the_raw_inputs_and_fail_when_the_probe_drops_data() {
    let expected = expected_from_raw();
    assert_eq!(
        shell_differences(&expected, &reported(&probe_text(&RAW_MACHINE))),
        Vec::<String>::new()
    );
    // A probe that drops the version of any one shell, or of every shell.
    for dropped in RAW_MACHINE.iter().filter(|(_, raw)| raw.is_some()) {
        let machine: Vec<_> = RAW_MACHINE
            .iter()
            .map(|(p, raw)| (*p, if p == &dropped.0 { None } else { *raw }))
            .collect();
        assert_eq!(
            shell_differences(&expected, &reported(&probe_text(&machine))).len(),
            1,
            "{}",
            dropped.0
        );
    }
    let versionless: Vec<_> = RAW_MACHINE.iter().map(|(p, _)| (*p, None)).collect();
    assert_eq!(
        shell_differences(&expected, &reported(&probe_text(&versionless))).len(),
        RAW_MACHINE.iter().filter(|(_, raw)| raw.is_some()).count()
    );
    // A probe that omits an installed shell.
    let missing = &RAW_MACHINE[1..];
    assert_eq!(
        shell_differences(&expected, &reported(&probe_text(missing))).len(),
        1
    );
}

/// Windows: the expected shells come from `where.exe` and each shell's own version
/// command run here, with the exclusions of the probe (the `WindowsApps` stubs and the
/// WSL launcher) written out again. Paths compare without case. Not run on this
/// machine's CI lane unless it is a Windows one.
#[cfg(windows)]
#[tokio::test]
async fn live_windows_shell_probe_reports_the_installed_shells_paths_and_versions() {
    let mut expected = Shells::new();
    for name in [
        "cmd.exe",
        "powershell.exe",
        "pwsh.exe",
        "bash.exe",
        "zsh.exe",
        "fish.exe",
    ] {
        let listed = tokio::process::Command::new("where.exe")
            .arg(name)
            .output()
            .await
            .unwrap();
        let listing = String::from_utf8_lossy(&listed.stdout).into_owned();
        let Some(path) = listing.lines().map(str::trim).find(|path| {
            let lower = path.to_ascii_lowercase();
            let store_stub = lower.contains("\\appdata\\local\\microsoft\\windowsapps\\");
            let wsl_launcher = name == "bash.exe" && lower.ends_with("\\system32\\bash.exe");
            !path.is_empty() && !store_stub && !wsl_launcher
        }) else {
            continue;
        };
        let mut command = tokio::process::Command::new(path);
        match name {
            "cmd.exe" => {
                command.args(["/d", "/c", "ver"]);
            }
            "powershell.exe" => {
                command.args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    "$PSVersionTable.PSVersion.ToString()",
                ]);
            }
            _ => {
                command.arg("--version");
            }
        }
        let out = command.output().await.unwrap();
        let both = [out.stdout, out.stderr].concat();
        let version = String::from_utf8_lossy(&both).replace('\r', "");
        expected.insert(
            path.to_ascii_lowercase(),
            independent_version(name, &version),
        );
    }
    assert!(!expected.is_empty(), "this machine has no shell at all");
    let argv = scripts::argv(OsFamily::Windows, "shells");
    let output = tokio::process::Command::new(&argv[0])
        .args(&argv[1..])
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let (status, _, shells) = parse("shells", &output.stdout).unwrap();
    assert_eq!(status, CheckStatus::Found);
    let actual: Shells = shells
        .into_iter()
        .map(|s| {
            (
                s.path.to_ascii_lowercase(),
                s.version.map(|v| v.trim().to_owned()),
            )
        })
        .collect();
    let differences = shell_differences(&expected, &actual);
    assert!(differences.is_empty(), "{differences:#?}");
}

/// A PATH-only layout: one stub for every shell name the test knows, none of them the
/// login shell or listed in /etc/shells. The real probe must report every stub, with the
/// version it answers.
/// The PATH a stub test runs the probe with: the stub directory and a directory of
/// symlinks to the few tools the script calls. Nothing is read from the inherited PATH,
/// and `getent` and `dscl` exist only when a test stubs them.
#[cfg(unix)]
fn controlled_path(dir: &std::path::Path) -> String {
    let tools = dir.join("tools");
    std::fs::create_dir_all(&tools).unwrap();
    for tool in ["id", "uname", "tr", "dd", "head", "cat"] {
        let source = ["/usr/bin", "/bin"]
            .iter()
            .map(|root| std::path::PathBuf::from(root).join(tool))
            .find(|candidate| candidate.is_file())
            .unwrap_or_else(|| panic!("{tool} is not installed"));
        std::os::unix::fs::symlink(source, tools.join(tool)).unwrap();
    }
    format!("{}:{}", dir.display(), tools.display())
}

/// What each stub shell prints for `--version`, and the version a person reads from it. Shells
/// whose real banner is not a recognized one print an unrecognized line, so their version stays
/// unknown. A shell with no entry rejects the flag, as dash does.
#[cfg(unix)]
const STUB_BANNERS: [(&str, &str, Option<&str>); 20] = [
    (
        "sh",
        "GNU bash, version 5.2.21(1)-release (x86_64-pc-linux-gnu)",
        Some("5.2.21"),
    ),
    (
        "bash",
        "GNU bash, version 5.2.21(1)-release (x86_64-pc-linux-gnu)",
        Some("5.2.21"),
    ),
    (
        "rbash",
        "GNU bash, version 5.2.21(1)-release (x86_64-pc-linux-gnu)",
        Some("5.2.21"),
    ),
    ("zsh", "zsh 5.9 (x86_64-ubuntu-linux-gnu)", Some("5.9")),
    ("fish", "fish, version 3.7.1", Some("3.7.1")),
    (
        "csh",
        "tcsh 6.24.10 (Astron) 2023-03-14 (x86_64-unknown-linux) options wide,nls,dl,al,kan,sm,rh,nd,color,filec",
        Some("6.24.10"),
    ),
    (
        "tcsh",
        "tcsh 6.24.10 (Astron) 2023-03-14 (x86_64-unknown-linux) options wide,nls,dl,al,kan,sm,rh,nd,color,filec",
        Some("6.24.10"),
    ),
    (
        "ksh",
        "  version         sh (AT&T Research) 93u+m/1.0.8",
        Some("93u+m/1.0.8"),
    ),
    ("mksh", "@(#)MIRBSD KSH R59 2020/10/31", Some("R59")),
    ("pdksh", "@(#)PD KSH v5.2.14 99/07/13.2", Some("5.2.14")),
    ("oksh", "oksh 7.5", Some("7.5")),
    ("nu", "0.99.1", Some("0.99.1")),
    ("elvish", "0.21.0", Some("0.21.0")),
    ("xonsh", "xonsh/0.18.4", Some("0.18.4")),
    ("yash", "Yet another shell, version 2.57", Some("2.57")),
    ("pwsh", "PowerShell 7.4.5", Some("7.4.5")),
    ("posh", "posh 9.9", None),
    ("es", "es 9.9", None),
    ("rc", "rc 9.9", None),
    ("scsh", "scsh 9.9", None),
];

#[cfg(unix)]
fn stub_banner(name: &str) -> Option<(&'static str, Option<&'static str>)> {
    STUB_BANNERS
        .iter()
        .find(|(stub, _, _)| *stub == name)
        .map(|(_, banner, version)| (*banner, *version))
}

#[cfg(unix)]
fn stub_shells(dir: &std::path::Path, extra: &[(&str, &str)]) {
    use std::os::unix::fs::PermissionsExt;
    fn write_exec(dir: &std::path::Path, name: &str, body: &str) {
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).unwrap();
    for name in known_shell_names() {
        let body = match stub_banner(name) {
            None => "#!/bin/sh\nexit 2\n".to_owned(),
            Some((banner, _)) => format!(
                "#!/bin/sh\nif [ \"$1\" = --version ]; then echo '{banner}'; else exit 2; fi\n"
            ),
        };
        write_exec(dir, name, &body);
    }
    for (name, body) in extra {
        write_exec(dir, name, body);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn the_probe_reports_every_path_only_shell_with_the_version_it_answers() {
    let dir = std::env::temp_dir().join(format!("tauminus-shell-stubs-{}", std::process::id()));
    stub_shells(&dir, &[]);
    let argv = scripts::argv(OsFamily::Posix, "shells");
    let output = tokio::process::Command::new("/bin/sh")
        .args(&argv[1..])
        .env_clear()
        .env("PATH", controlled_path(&dir))
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let (_, _, shells) = parse("shells", &output.stdout).unwrap();
    let prefix = dir.to_string_lossy().into_owned();
    for name in known_shell_names() {
        let found = shells
            .iter()
            .find(|s| s.path.starts_with(&prefix) && s.name == name)
            .unwrap_or_else(|| panic!("{name} was not discovered"));
        let expected = stub_banner(name).and_then(|(_, version)| version);
        assert_eq!(found.version.as_deref(), expected, "{name}");
        let login_flag = if ["elvish", "scsh"].contains(&name) {
            Vec::new()
        } else {
            vec!["-l".to_owned()]
        };
        assert_eq!(found.args, login_flag, "{name}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
#[cfg(unix)]
fn every_independently_known_shell_is_in_the_probe_list_or_justified() {
    for name in known_shell_names() {
        assert!(
            scripts::POSIX_SHELLS.contains(&name),
            "{name} is not discovered"
        );
    }
    // The one exclusion, justified at the constant: not a shell.
    assert!(!scripts::POSIX_SHELLS.contains(&"busybox"));
}

/// Runs the real script like `HostExec` does: its stdout is cut at the cap and flagged.
#[cfg(unix)]
struct ScriptExec {
    path: Mutex<String>,
}
#[cfg(unix)]
impl HostExec for ScriptExec {
    fn run<'a>(
        &'a self,
        _: &'a HostRef,
        request: ExecRequest,
    ) -> BoxFuture<'a, Result<ExecOutput, ExecError>> {
        let path = self.path.lock().unwrap().clone();
        Box::pin(async move {
            let out = tokio::process::Command::new("/bin/sh")
                .args(&request.argv[1..])
                .env_clear()
                .env("PATH", path)
                .output()
                .await
                .map_err(|e| ExecError::Spawn(e.to_string()))?;
            let truncated = out.stdout.len() > request.max_output;
            let mut stdout = out.stdout;
            stdout.truncate(request.max_output);
            Ok(ExecOutput {
                post_pin_error: None,
                code: out.status.code(),
                stdout,
                stderr: Vec::new(),
                stopped_at_cap: false,
                truncated,
            })
        })
    }
}

/// For every command of the POSIX probe whose output is read or judged, a producer that
/// writes over the cap and then exits 0, and then nonzero. The group must fail with the
/// cap reason, never report Found.
#[cfg(unix)]
#[tokio::test]
async fn an_oversized_producer_fails_its_group_whatever_its_exit_status() {
    let flood = "head -c 1100000 /dev/zero | tr '\\0' x";
    for (stub, group) in [
        ("tcsh", "shells"),
        ("bash", "shells"),
        ("codex", "codex"),
        ("tmux", "runtimes"),
    ] {
        for exit in [0, 3] {
            let dir = std::env::temp_dir().join(format!(
                "tauminus-flood-{}-{stub}-{exit}",
                std::process::id()
            ));
            stub_shells(
                &dir,
                &[(stub, &format!("#!/bin/sh\n{flood}\nexit {exit}\n"))],
            );
            let exec = Arc::new(ScriptExec {
                path: Mutex::new(controlled_path(&dir)),
            });
            let preflight =
                Preflight::new(exec, Arc::new(Memory::default()), Arc::new(Bind::default()));
            let result = preflight
                .preflight_run(&HostRef::Local, OsFamily::Posix, 1)
                .await
                .unwrap();
            let probe = result.probe(group).unwrap();
            assert_eq!(probe.status, CheckStatus::Failed, "{stub} exit {exit}");
            assert_eq!(
                probe.reason.as_deref(),
                Some("probe output exceeded 1 MiB"),
                "{stub} exit {exit}"
            );
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }
}

/// What one cell of the account lookup matrix must produce.
#[cfg(unix)]
#[derive(Clone, Copy, Debug)]
enum Cell {
    /// Verified login shell: the new one replaces the old.
    Found,
    /// No entry: found, but the login shell is unverified and the old one stays.
    Missing,
    /// The group fails with this reason and keeps the last facts and their time.
    Failed(&'static str),
}

/// Runs the real shells probe twice over stub PATHs: a clean run whose account entry names
/// the stub bash, then a run where `tool` is stubbed with `script`. `{zsh}` in the script is
/// the path of the stub zsh.
#[cfg(unix)]
async fn account_cell(tool: &str, good: &str, script: &str, cell: Cell, label: &str) {
    let clean =
        std::env::temp_dir().join(format!("tauminus-acct-ok-{}-{label}", std::process::id()));
    let case = std::env::temp_dir().join(format!("tauminus-acct-{}-{label}", std::process::id()));
    stub_shells(&clean, &[]);
    stub_shells(&case, &[]);
    let at = |dir: &std::path::Path, name: &str| dir.join(name).display().to_string();
    let body = |text: &str, dir: &std::path::Path| {
        format!(
            "#!/bin/sh\n{}\n",
            text.replace("{zsh}", &at(dir, "zsh"))
                .replace("{bash}", &at(dir, "bash"))
        )
    };
    let write = |dir: &std::path::Path, text: &str| {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(tool);
        std::fs::write(&path, body(text, dir)).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    write(&clean, good);
    write(&case, script);
    let exec = Arc::new(ScriptExec {
        path: Mutex::new(controlled_path(&clean)),
    });
    let preflight = Preflight::new(
        exec.clone(),
        Arc::new(Memory::default()),
        Arc::new(Bind::default()),
    );
    let before = preflight
        .preflight_run(&HostRef::Local, OsFamily::Posix, 10)
        .await
        .unwrap();
    let before_shells = before.probe("shells").unwrap().clone();
    assert_eq!(before_shells.status, CheckStatus::Found, "{label}");
    let login_of = |probe: &ProbeResult, dir: &std::path::Path, name: &str| {
        probe
            .data
            .iter()
            .find(|s| s.path == at(dir, name))
            .map(|s| s.login)
    };
    assert_eq!(
        login_of(&before_shells, &clean, "bash"),
        Some(true),
        "{label}: verified baseline"
    );
    *exec.path.lock().unwrap() = controlled_path(&case);
    // The stub shells of the second run live in another directory: the facts compared are
    // the ones of the first run, carried by path.
    let after = preflight
        .preflight_run(&HostRef::Local, OsFamily::Posix, 20)
        .await
        .unwrap();
    let shells = after.probe("shells").unwrap();
    match cell {
        Cell::Failed(reason) => {
            assert_eq!(shells.status, CheckStatus::Failed, "{label}");
            assert!(
                shells.reason.as_deref().unwrap().contains(reason),
                "{label}: {:?}",
                shells.reason
            );
            assert_eq!(shells.data, before_shells.data, "{label}: facts kept");
            assert_eq!(shells.observed_ms, Some(10), "{label}");
            assert_eq!(shells.checked_ms, 20, "{label}");
        }
        Cell::Found => {
            assert_eq!(shells.status, CheckStatus::Found, "{label}");
            assert_eq!(shells.reason, None, "{label}");
            assert_eq!(login_of(shells, &case, "zsh"), Some(true), "{label}");
            assert_eq!(login_of(shells, &case, "bash"), Some(false), "{label}");
        }
        Cell::Missing => {
            assert_eq!(shells.status, CheckStatus::Found, "{label}");
            assert_eq!(shells.reason.as_deref(), Some(ACCOUNT_MISSING), "{label}");
            // No entry in this run: nothing new is verified, and no stub of this run is
            // the login shell.
            assert_eq!(login_of(shells, &case, "zsh"), Some(false), "{label}");
        }
    }
    std::fs::remove_dir_all(&clean).unwrap();
    std::fs::remove_dir_all(&case).unwrap();
}

#[cfg(unix)]
const FLOOD: &str = "head -c 1100000 /dev/zero | tr '\\0' x";

#[cfg(unix)]
#[tokio::test]
async fn every_getent_outcome_is_found_missing_failed_or_overflow() {
    let good = "echo 'dev:x:1:1::/home/dev:{bash}'; exit 0";
    let entry = "echo 'dev:x:1:1::/home/dev:{zsh}'";
    let failed = "account lookup failed";
    let cap = "account lookup output exceeded the capture limit";
    let flood = |exit: i32| format!("{FLOOD}\nexit {exit}");
    for (label, script, cell) in [
        ("found", format!("{entry}; exit 0"), Cell::Found),
        ("exit0-empty", "exit 0".to_owned(), Cell::Failed(failed)),
        ("exit2-empty", "exit 2".to_owned(), Cell::Missing),
        (
            "exit2-entry",
            format!("{entry}; exit 2"),
            Cell::Failed(failed),
        ),
        (
            "exit1-entry",
            format!("{entry}; exit 1"),
            Cell::Failed(failed),
        ),
        ("exit1-empty", "exit 1".to_owned(), Cell::Failed(failed)),
        (
            "exit0-noncolon",
            "echo garbage; exit 0".to_owned(),
            Cell::Failed(failed),
        ),
        ("flood-exit0", flood(0), Cell::Failed(cap)),
        ("flood-exit3", flood(3), Cell::Failed(cap)),
    ] {
        account_cell("getent", good, &script, cell, &format!("getent-{label}")).await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn every_dscl_outcome_is_found_missing_failed_or_overflow() {
    // No getent on the controlled PATH, so the script takes the dscl branch.
    let good = "echo 'UserShell: {bash}'; exit 0";
    let entry = "echo 'UserShell: {zsh}'";
    let failed = "account lookup failed";
    let cap = "account lookup output exceeded the capture limit";
    let flood = |exit: i32| format!("{FLOOD}\nexit {exit}");
    for (label, script, cell) in [
        ("found", format!("{entry}; exit 0"), Cell::Found),
        ("exit0-empty", "exit 0".to_owned(), Cell::Failed(failed)),
        (
            "exit0-noprefix",
            "echo '/bin/zsh'; exit 0".to_owned(),
            Cell::Failed(failed),
        ),
        (
            "missing-record",
            "echo '<dscl_cmd> DS Error: -14136 (eDSRecordNotFound)'; exit 56".to_owned(),
            Cell::Missing,
        ),
        (
            "missing-key",
            "echo 'No such key: UserShell'; exit 56".to_owned(),
            Cell::Missing,
        ),
        (
            "exit1-entry",
            format!("{entry}; exit 1"),
            Cell::Failed(failed),
        ),
        (
            "exit1-other",
            "echo 'permission denied'; exit 1".to_owned(),
            Cell::Failed(failed),
        ),
        ("exit1-empty", "exit 1".to_owned(), Cell::Failed(failed)),
        ("flood-exit0", flood(0), Cell::Failed(cap)),
        ("flood-exit3", flood(3), Cell::Failed(cap)),
    ] {
        account_cell("dscl", good, &script, cell, &format!("dscl-{label}")).await;
    }
}

const NON_INTERACTIVE_REPORT: &str = "found\tbash\t/bin/bash\tbash 5\tunknown\tyes\nfound\tfalse\t/bin/false\t\tunknown\tno\nfound\tnologin\t/usr/sbin/nologin\t\tunknown\tno\nfound\tgit-shell\t/usr/bin/git-shell\t\tunknown\tno\n";

#[test]
fn the_probe_output_drops_programs_that_cannot_host_a_terminal() {
    let (status, _, shells) = parse("shells", NON_INTERACTIVE_REPORT.as_bytes()).unwrap();
    assert_eq!(status, CheckStatus::Found);
    assert_eq!(
        shells.iter().map(|s| s.path.as_str()).collect::<Vec<_>>(),
        ["/bin/bash"]
    );
    // Only listed shells are judged: the same names are fine in another group.
    assert!(parse("codex", b"found\tcodex\t/opt/true\t1\tunknown\tno\n").is_ok());
}

#[tokio::test]
async fn a_non_interactive_entry_cannot_be_saved_as_the_default_shell() {
    let (preflight, _) = setup(round(NON_INTERACTIVE_REPORT));
    preflight
        .preflight_run(&HostRef::Local, OsFamily::Posix, 1)
        .await
        .unwrap();
    // An inventory an older build stored: the entry is in the facts.
    let mut stored = preflight.store.get(&HostRef::Local).await.unwrap();
    let shells = stored
        .probes
        .iter_mut()
        .find(|p| p.group == "shells")
        .unwrap();
    shells.data.push(Discovery {
        name: "false".into(),
        path: "/bin/false".into(),
        version: None,
        signed_in: SignIn::Unknown,
        login: false,
        args: vec!["-l".into()],
        observed_ms: None,
    });
    preflight
        .store
        .put(&HostRef::Local, &stored, 2)
        .await
        .unwrap();
    for path in ["/bin/false", "/usr/sbin/nologin"] {
        let error = preflight
            .set_default_shell(&HostRef::Local, path, 3)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("cannot host a terminal"),
            "{error}"
        );
    }
    assert!(
        preflight
            .inventory_get(&HostRef::Local)
            .await
            .unwrap()
            .default_shell
            .is_none()
    );
    assert!(
        preflight
            .set_default_shell(&HostRef::Local, "/bin/bash", 4)
            .await
            .is_ok()
    );
}

#[test]
fn every_windows_tool_launch_goes_through_one_launcher_that_knows_command_shims() {
    for group in scripts::GROUPS {
        let script = scripts::windows(group);
        // One launcher: the only place a process is started, and the only quoting.
        assert_eq!(script.matches("Process]::Start").count(), 1, "{group}");
        assert_eq!(script.matches("& $path").count(), 0, "{group}");
        // Each extension has its branch, and the shim branch goes through cmd.exe /d /s /c.
        for branch in [
            "$extension -eq '.exe'",
            "$extension -eq '.com'",
            "$extension -eq '.cmd'",
            "$extension -eq '.bat'",
            "$extension -eq '.ps1'",
            "'/d /s /c '",
            "$env:ComSpec",
            "-NoLogo -NoProfile -NonInteractive -File ",
        ] {
            assert!(script.contains(branch), "{group}: {branch}");
        }
        // Any other file type is reported as not runnable, and a path cmd.exe would expand
        // is refused instead of quoted.
        assert!(script.contains("'not-runnable'"), "{group}");
        assert!(script.contains("-match '[%\\r\\n]'"), "{group}");
        // The cap and the deadline apply to every branch: they sit in the shared read loop.
        for bound in [
            "$limit = 4000",
            "WaitAny($tasks, $left)",
            "$deadline",
            "'timed-out'",
            "'over-cap'",
            "$process.Kill()",
        ] {
            assert!(script.contains(bound), "{group}: {bound}");
        }
        // The argument vector is fixed: only literal arrays reach the launcher, and the
        // one environment value used is the interpreter's own path.
        assert_eq!(
            script.matches("$env:").count(),
            script.matches("$env:ComSpec").count()
                + script.matches("$env:PROCESSOR_ARCHITECTURE").count()
                + script.matches("$env:COMSPEC").count(),
            "{group}"
        );
    }
    let gemini = scripts::windows("gemini");
    assert!(gemini.contains("Discover gemini --version"));
    assert!(gemini.contains("-CommandType Application,ExternalScript"));
}

#[test]
fn a_launcher_refusal_deadline_or_spawn_failure_fails_the_group() {
    let record =
        |status: &str| format!("found\tgemini\tC:\\g.cmd\t\u{1f}{status}\u{1f}\tunknown\tno\n");
    for (status, reason) in [
        (
            "not-runnable",
            "tool cannot be run: unsupported file type or path",
        ),
        ("timed-out", "tool did not answer within the 10 s deadline"),
        ("spawn-failed", "tool could not be started"),
        ("over-cap", TOOL_CAP),
    ] {
        assert_eq!(
            parse("gemini", record(status).as_bytes()).unwrap_err(),
            reason
        );
    }
    let auth = "found\tcodex\tC:\\c.cmd\t1\u{1f}0\u{1f}\tunknown\tno\nauth\tcodex\t\u{1f}timed-out\u{1f}\n";
    assert_eq!(
        parse("codex", auth.as_bytes()).unwrap_err(),
        "tool did not answer within the 10 s deadline"
    );
    // A signed-out CLI exits nonzero and is not a launch failure.
    let out = "found\tcodex\tC:\\c.cmd\t1\u{1f}0\u{1f}\tunknown\tno\nauth\tcodex\tNot logged in \u{1f}1\u{1f}\n";
    assert!(parse("codex", out.as_bytes()).is_ok());
}

/// With a PowerShell on PATH, runs the real launcher on paths it must refuse. No Windows
/// host runs it; the cmd.exe branch is checked structurally above.
#[tokio::test]
async fn the_windows_launcher_refuses_unknown_types_and_unsafe_shim_paths() {
    let mut found = None;
    for name in ["pwsh", "powershell"] {
        let probe = tokio::process::Command::new(name)
            .args(["-NoLogo", "-NoProfile", "-Command", "exit 0"])
            .output()
            .await;
        if probe.is_ok_and(|out| out.status.success()) {
            found = Some(name);
            break;
        }
    }
    let Some(shell) = found else {
        return;
    };
    // An existing file with an unknown extension must be refused as well as a missing one.
    let existing = std::env::temp_dir().join(format!("tauminus-x-{}.txt", std::process::id()));
    std::fs::write(&existing, "x").unwrap();
    let script = format!(
        "{}\n[Console]::Write((Native 'x.txt' @('--version')))\n[Console]::Write((Native '{}' @('--version')))\n[Console]::Write((Native '/nonexistent/tauminus-x' @('--version')))\n[Console]::Write((Native 'C:\\tmp\\%PATH%.cmd' @('--version')))\n",
        scripts::windows_prelude(),
        existing.display()
    );
    let out = tokio::process::Command::new(shell)
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            &script,
        ])
        .output()
        .await
        .unwrap();
    std::fs::remove_file(&existing).unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        text.matches("\u{1f}not-runnable\u{1f}").count(),
        4,
        "{text}"
    );
}

#[test]
fn a_tool_with_several_installed_forms_is_chosen_by_a_fixed_preference() {
    let script = scripts::windows("gemini");
    assert!(
        script
            .contains("Get-Command ($name + $wanted) -All -CommandType Application,ExternalScript")
    );
    let order = ["'.exe'", "'.com'", "'.cmd'", "'.bat'", "'.ps1'"];
    let list = script
        .lines()
        .find(|line| line.contains("foreach ($wanted in @("))
        .expect("the preference loop");
    let positions: Vec<_> = order
        .iter()
        .map(|ext| list.find(ext).expect("extension"))
        .collect();
    assert!(positions.windows(2).all(|pair| pair[0] < pair[1]), "{list}");
    // A script is never run with a bypassed policy, and the policy is never predicted:
    // PowerShell enforces it, and a refusal is recognized from its own message.
    assert!(!script.contains(" -ExecutionPolicy "));
    assert!(!script.contains("Get-ExecutionPolicy"));
    assert!(script.contains("'blocked-by-policy'"));
    // Only PowerShell's own security exception counts as a policy refusal. A shim that
    // fails with UnauthorizedAccess while reading its own files is an ordinary failure.
    assert!(script.contains("$text -match 'PSSecurityException'"));
    assert!(!script.contains("UnauthorizedAccess"));
    assert!(!script.contains("running scripts is disabled"));
    // PowerShell on another system runs a native program by its extensionless path.
    // and only for an existing, extensionless, executable file: x.txt is not runnable.
    assert!(script.contains(
        "$extension -eq '' -and $PSVersionTable.PSEdition -eq 'Core' -and -not $IsWindows -and (Test-Path -LiteralPath $path -PathType Leaf)"
    ));
    assert!(script.contains("UnixFileMode"));
}

#[test]
fn a_policy_that_refuses_scripts_fails_the_group_with_a_fixed_reason() {
    let record = "found\tgemini\tC:\\g.ps1\tFile g.ps1 cannot be loaded token=abc \u{1f}blocked-by-policy\u{1f}\tunknown\tno\n";
    let error = parse("gemini", record.as_bytes()).unwrap_err();
    assert_eq!(error, Reason::PolicyRefused.message());
    assert!(!error.contains("token"), "{error}");
}

/// Windows only: an npm install gives gemini.ps1 and gemini.cmd side by side. The probe
/// must pick the .cmd shim and report its version, whatever the execution policy says of
/// scripts. This fixture runs the exact probe on Windows.
#[cfg(windows)]
#[tokio::test]
async fn a_windows_install_with_ps1_and_cmd_shims_reports_the_cmd_version() {
    let dir = std::env::temp_dir().join(format!("tauminus-shims-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("gemini.cmd"), "@echo off\r\necho gemini 9.9\r\n").unwrap();
    std::fs::write(dir.join("gemini.ps1"), "Write-Output 'ps1 shim ran'\r\n").unwrap();
    // A controlled environment: only the fixture directory and the system directories,
    // built from SystemRoot. A native gemini.exe on the machine's own PATH would be
    // preferred over the fixture's gemini.cmd, so the inherited PATH is never used.
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_owned());
    let system32 = format!("{root}\\System32");
    let powershell = format!("{system32}\\WindowsPowerShell\\v1.0");
    let argv = scripts::argv(OsFamily::Windows, "gemini");
    let output = tokio::process::Command::new(format!("{powershell}\\powershell.exe"))
        .args(&argv[1..])
        .env_clear()
        .env("SystemRoot", &root)
        .env("ComSpec", format!("{system32}\\cmd.exe"))
        .env(
            "PATH",
            format!("{};{system32};{root};{powershell}", dir.display()),
        )
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let (status, _, found) = parse("gemini", &output.stdout).unwrap();
    assert_eq!(status, CheckStatus::Found);
    assert_eq!(
        found[0].version.as_deref(),
        Some("9.9"),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(found[0].path.to_ascii_lowercase().ends_with("gemini.cmd"));
    std::fs::remove_dir_all(&dir).unwrap();
}

fn fact(
    name: &str,
    path: &str,
    version: Option<&str>,
    signed_in: SignIn,
    login: bool,
) -> Discovery {
    Discovery {
        name: name.into(),
        path: path.into(),
        version: version.map(Into::into),
        signed_in,
        login,
        args: Vec::new(),
        observed_ms: Some(10),
    }
}

fn parsed(
    status: CheckStatus,
    note: Option<Reason>,
    data: Vec<Discovery>,
    cached: Option<bool>,
) -> Parsed {
    Parsed {
        status,
        note,
        data,
        cached,
    }
}

fn verified(group: &str, data: Vec<Discovery>) -> ProbeResult {
    ProbeResult {
        group: group.into(),
        status: CheckStatus::Found,
        reason: None,
        checked_ms: 10,
        observed_ms: Some(10),
        data,
    }
}

/// The verified facts of each group, as a previous check left them (observed at 10).
fn known(group: &str) -> Vec<Discovery> {
    match group {
        "shells" => vec![
            fact("zsh", "/opt/x/zsh", Some("5.9"), SignIn::Unknown, true),
            fact("bash", "/bin/bash", Some("5.2"), SignIn::Unknown, false),
        ],
        "claude" | "codex" | "opencode" | "gemini" => {
            vec![fact(
                group,
                "/usr/bin/tool",
                Some("1.0"),
                SignIn::SignedIn,
                false,
            )]
        }
        "runtimes" => vec![fact(
            "tmux",
            "/usr/bin/tmux",
            Some("3.4"),
            SignIn::Unknown,
            false,
        )],
        "access" => vec![fact("dev", "1000", Some("1000 4"), SignIn::Unknown, false)],
        _ => vec![fact(
            "Linux",
            "x86_64",
            Some("6.8.0"),
            SignIn::Unknown,
            false,
        )],
    }
}

/// The merge table, one cell per group and reading. A check that did not conclude keeps the
/// old facts with their own old times; a value the current check read, even an unknown one,
/// is shown as read and is never put back; only a conclusive check drops a fact.
#[test]
fn the_merge_table_has_one_answer_for_every_reading_of_every_group() {
    for group in scripts::GROUPS {
        let before = verified(group, known(group));
        // Inconclusive reading: the old facts stay, each with its own old observation time.
        for (label, outcome) in [
            ("failed", Err(Reason::BadRecord)),
            ("overflow", Err(Reason::Overflow)),
            ("tool overflow", Err(Reason::ToolOverflow)),
            ("timeout", Err(Reason::Timeout)),
            ("account failed", Err(Reason::AccountFailed)),
            ("account overflow", Err(Reason::AccountOverflow)),
            (
                "empty scan, unverified account",
                Err(Reason::NoShellsUnverified),
            ),
            (
                "unsupported",
                Ok(parsed(CheckStatus::Unsupported, None, Vec::new(), None)),
            ),
        ] {
            let after = merge_probe(group, Some(&before), outcome, 20);
            assert_eq!(
                after.data, before.data,
                "{group} {label}: facts and their times kept"
            );
            assert_eq!(after.observed_ms, Some(10), "{group} {label}");
            assert_eq!(after.checked_ms, 20, "{group} {label}");
            assert_ne!(after.status, CheckStatus::Found, "{group} {label}");
        }
        // Unknown by the answer: the check read no version and no sign-in state. That is the
        // current reading, shown as read, and the old values are not put back.
        let mut unknown = known(group);
        for f in &mut unknown {
            f.version = None;
            f.signed_in = SignIn::Unknown;
        }
        let after = merge_probe(
            group,
            Some(&before),
            Ok(parsed(CheckStatus::Found, None, unknown, None)),
            20,
        );
        for f in &after.data {
            assert_eq!(
                f.version, None,
                "{group}: an unreadable version stays unknown"
            );
            assert_eq!(
                f.signed_in,
                SignIn::Unknown,
                "{group}: an unreadable sign-in stays unknown"
            );
            assert_eq!(f.observed_ms, Some(20), "{group}: observed now");
        }
        assert_eq!(after.observed_ms, Some(20));
        // Found: replaced, every fact observed now.
        let changed = vec![fact(
            "new",
            "/usr/local/bin/new",
            Some("9.9"),
            SignIn::SignedOut,
            false,
        )];
        let after = merge_probe(
            group,
            Some(&before),
            Ok(parsed(CheckStatus::Found, None, changed, None)),
            20,
        );
        assert_eq!(after.data.len(), 1, "{group} found: replaced");
        assert_eq!(after.data[0].observed_ms, Some(20));
        // Confirmed absent by a clean check: dropped.
        let absent = parsed(
            CheckStatus::NotFound,
            Some(Reason::NotInstalled),
            Vec::new(),
            None,
        );
        let after = merge_probe(group, Some(&before), Ok(absent), 20);
        assert!(after.data.is_empty(), "{group} absent");
    }
}

/// The login shell under an unverified account lookup, by what the probe found of the cached
/// shell, and the record limit on the merged result.
#[test]
fn the_login_shell_cells_of_the_merge_table() {
    let before = verified("shells", known("shells"));
    let scan = || {
        vec![fact(
            "bash",
            "/bin/bash",
            Some("5.2"),
            SignIn::Unknown,
            false,
        )]
    };
    let logins = |probe: &ProbeResult| -> Vec<String> {
        probe
            .data
            .iter()
            .filter(|s| s.login)
            .map(|s| s.path.clone())
            .collect()
    };
    for (cached, kept) in [(Some(true), true), (None, true), (Some(false), false)] {
        let outcome = parsed(
            CheckStatus::Found,
            Some(Reason::AccountMissing),
            scan(),
            cached,
        );
        let after = merge_probe("shells", Some(&before), Ok(outcome), 20);
        assert_eq!(
            logins(&after),
            if kept {
                vec!["/opt/x/zsh".to_owned()]
            } else {
                vec![]
            },
            "{cached:?}"
        );
        if kept {
            let old = after.data.iter().find(|s| s.path == "/opt/x/zsh").unwrap();
            assert_eq!(old.observed_ms, Some(10), "a kept shell keeps its own time");
        }
        let listed = after.data.iter().find(|s| s.path == "/bin/bash").unwrap();
        assert_eq!(listed.observed_ms, Some(20));
    }
    // A full scan and a kept login shell: at most 64 facts, the login shell stays, and the
    // facts dropped are the last ones.
    let full: Vec<_> = (0..MAX_RECORDS)
        .map(|i| fact("s", &format!("/bin/s{i}"), None, SignIn::Unknown, false))
        .collect();
    let outcome = parsed(
        CheckStatus::Found,
        Some(Reason::AccountMissing),
        full,
        Some(true),
    );
    let after = merge_probe("shells", Some(&before), Ok(outcome), 20);
    assert_eq!(after.data.len(), MAX_RECORDS);
    assert_eq!(logins(&after), ["/opt/x/zsh"]);
    assert_eq!(after.data[0].path, "/bin/s0");
    assert!(
        after
            .data
            .iter()
            .all(|s| s.path != format!("/bin/s{}", MAX_RECORDS - 1))
    );
}

const VERIFIED_ROUND: &str = "account\tfound\tdev:x:1:1::/h:/opt/x/zsh\nfound\tzsh\t/opt/x/zsh\tzsh 5.9\tunknown\tyes\nfound\tbash\t/bin/bash\tbash 5\tunknown\tno\n";

/// Runs a verified round, picks the login shell as the default, then runs `second` and returns
/// the inventory before and after together with the requests the probe received.
async fn two_rounds(second: &str) -> (HostInventory, HostInventory, Arc<Fake>) {
    let mut responses = round(VERIFIED_ROUND);
    responses.extend(round(second));
    let (preflight, fake) = setup(responses);
    preflight
        .preflight_run(&HostRef::Local, OsFamily::Posix, 1)
        .await
        .unwrap();
    let before = preflight
        .set_default_shell(&HostRef::Local, "/opt/x/zsh", 2)
        .await
        .unwrap();
    let after = preflight
        .preflight_run(&HostRef::Local, OsFamily::Posix, 3)
        .await
        .unwrap();
    (before, after, fake)
}

#[tokio::test]
async fn an_unverified_login_lookup_keeps_the_shell_the_next_terminal_starts() {
    // The cached shell is still executable: it stays in the inventory, and the launch choice
    // and the chosen default are the same as before.
    let (before, after, fake) = two_rounds(
        "cached\tyes\naccount\tmissing\t\nfound\tbash\t/bin/bash\tbash 5\tunknown\tno\n",
    )
    .await;
    let choice = before.default_launch().map(|s| s.path.clone());
    assert_eq!(choice.as_deref(), Some("/opt/x/zsh"));
    assert!(
        after.shell("/opt/x/zsh").is_some(),
        "the original path stays"
    );
    assert_eq!(after.default_launch().map(|s| s.path.clone()), choice);
    assert_eq!(after.default_shell.as_deref(), Some("/opt/x/zsh"));
    // The second shells probe was handed the cached path as its own argument, not in its text.
    let requests = fake.requests.lock().unwrap();
    let shells = requests
        .iter()
        .filter(|r| r.argv[2].contains("lookup()"))
        .nth(1)
        .unwrap();
    assert_eq!(shells.argv[3..], ["tauminus", "/opt/x/zsh"]);
    assert!(!shells.argv[2].contains("/opt/x/zsh"));
}

#[tokio::test]
async fn an_empty_scan_with_an_inconclusive_account_is_not_a_proof_of_absence() {
    let (before, after, _) = two_rounds("cached\tyes\naccount\tmissing\t\n").await;
    let shells = after.probe("shells").unwrap();
    assert_eq!(shells.status, CheckStatus::Failed);
    assert_eq!(
        shells.reason.as_deref(),
        Some(Reason::NoShellsUnverified.message())
    );
    assert_eq!(shells.data, before.probe("shells").unwrap().data);
    assert_eq!(
        after.default_shell.as_deref(),
        Some("/opt/x/zsh"),
        "the default stays"
    );
    assert_eq!(
        after.default_launch().map(|s| s.path.clone()).as_deref(),
        Some("/opt/x/zsh")
    );
}

#[tokio::test]
async fn a_cached_shell_the_probe_proves_gone_is_dropped_and_bash_is_offered() {
    let (_, after, _) =
        two_rounds("cached\tno\naccount\tmissing\t\nfound\tbash\t/bin/bash\tbash 5\tunknown\tno\n")
            .await;
    assert!(
        after.shell("/opt/x/zsh").is_none(),
        "a removed shell is dropped"
    );
    assert_eq!(
        after.default_shell, None,
        "and so is the default that named it"
    );
    assert_eq!(
        after.default_launch().map(|s| s.path.clone()).as_deref(),
        Some("/bin/bash")
    );
}

/// Reasons are a closed set: every message is fixed, and none could carry host text.
#[test]
fn every_reason_is_a_fixed_message() {
    let mut seen = std::collections::BTreeSet::new();
    for reason in Reason::ALL {
        let message = reason.message();
        assert!(message.len() < 100 && message.is_ascii(), "{message}");
        assert!(!message.contains(['\n', '\u{1b}', '=']), "{message}");
        assert!(seen.insert(message), "duplicate {message}");
    }
}

/// Output a hostile program or host could print, through every probe group: none of it may
/// reach the persisted inventory, which is also what Settings and Host tools show.
#[tokio::test]
async fn hostile_output_never_reaches_the_inventory() {
    let secret = "token=abc";
    let big = "x".repeat(10_000);
    let bidi = "evil\u{202e}gpj.exe";
    let payloads: Vec<String> = vec![
        "found\t\u{1b}[31mred\t/bin/x\t\u{1b}[2J1.0\tunknown\tno\n".to_owned(),
        format!("found\tcodex\t/bin/codex\t{secret} Failed: boom 2.0 {big}\tunknown\tno\n"),
        format!(
            "found\tcodex\t/bin/codex\t1.0\u{1f}0\u{1f}\tunknown\tno\nauth\tcodex\t{secret} Failed: x \u{1f}1\u{1f}\n"
        ),
        format!("found\t{bidi}\t/bin/{bidi}\t1.0\tunknown\tno\n"),
        format!("found\tbash\t/bin/bash\t1.0\tunknown\tno\nunsupported\t{secret}\n"),
        format!("found\tuser\t{secret}\t1 2\tunknown\tno\n"),
        format!("account\tfailed\t{secret}\n"),
        format!("found\tfish\t/bin/fish\t{big}\u{1f}7\u{1f}\tunknown\tno\n"),
        format!("found\tgemini\tC:\\g.ps1\t{secret}\u{1f}blocked-by-policy\u{1f}\tunknown\tno\n"),
        format!("{secret}\nFailed: pretend\n"),
        // Valid name and path, hostile version text: only a version token may stay.
        format!("found\tbash\t/bin/bash\t\u{1b}[31m{secret} Failed: 1.0 {bidi}\tunknown\tno\n"),
        format!("found\tLinux\tx86_64\t{secret}\nFailed: 6.1\u{202e}\tunknown\tno\n"),
        format!(
            "found\tcodex\t/bin/codex\t{} 1.0\tunknown\tno\n",
            "a".repeat(3000)
        ),
        format!("found\ttmux\t/usr/bin/tmux\ttmux {secret}\u{1f}soft-3\u{1f}\tunknown\tno\n"),
    ];
    let allowed: std::collections::BTreeSet<_> = Reason::ALL.iter().map(|r| r.message()).collect();
    for payload in payloads {
        let responses = (0..8).map(|_| output(&payload)).collect();
        let (preflight, _) = setup(responses);
        let inventory = preflight
            .preflight_run(&HostRef::Local, OsFamily::Posix, 1)
            .await
            .unwrap();
        for probe in &inventory.probes {
            if let Some(reason) = &probe.reason {
                assert!(
                    allowed.contains(reason.as_str()),
                    "free-text reason {reason:?}"
                );
            }
            for d in &probe.data {
                for text in [Some(&d.name), Some(&d.path), d.version.as_ref()]
                    .into_iter()
                    .flatten()
                {
                    assert!(text.chars().count() <= 512, "{} is too long", probe.group);
                    assert!(
                        !text.chars().any(|c| c.is_control()
                            || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')),
                        "{}: {text:?}",
                        probe.group
                    );
                    assert!(
                        !text.contains(secret) && !text.contains("Failed:"),
                        "{text:?}"
                    );
                }
                if let Some(version) = &d.version {
                    assert!(version.chars().count() <= 64, "{version}");
                    assert!(
                        version
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || ".-+".contains(c)),
                        "{version}"
                    );
                }
            }
        }
    }
}

/// Versions come only from recognized banner lines: a warning line before the banner, even one
/// that starts with a digit, is discarded, and a token in the banner line that does not have the
/// version shape is not accepted.
#[test]
fn a_version_is_read_only_from_a_recognized_banner_line() {
    let credential = "1234abcd5678efgh9012";
    let read = |tool: &str, output: &str| parse_version(tool, output);
    // The complete ksh version stays whole.
    assert_eq!(
        read("ksh", "  version         sh (AT&T Research) 93u+m/1.0.8").as_deref(),
        Some("93u+m/1.0.8")
    );
    assert_eq!(
        read("mksh", "@(#)MIRBSD KSH R59 2020/10/31").as_deref(),
        Some("R59")
    );
    // A warning before the banner is discarded, whatever it starts with.
    for warning in [
        format!("warning: key {credential} expired"),
        format!("{credential} is deprecated"),
        credential.to_string(),
        format!("9.9.9.9 token={credential}"),
    ] {
        let output = format!("{warning}\u{1e}GNU bash, version 5.2.21(1)-release (x86_64)");
        assert_eq!(
            read("bash", &output).as_deref(),
            Some("5.2.21"),
            "{warning}"
        );
        // With no banner line at all the version is unknown, not the warning.
        assert_eq!(read("bash", &warning), None, "{warning}");
    }
    // A bare-version tool counts only when the version is the whole output.
    assert_eq!(read("nu", "0.99.1").as_deref(), Some("0.99.1"));
    assert_eq!(read("nu", &format!("{credential}.x\u{1e}0.99.1")), None);
    // A token in the banner line that lacks the version shape is not accepted.
    for banner in [
        "zsh ghp_abcDEF123456",
        "zsh 5.9=secret",
        "zsh 5.9\u{1b}[31m",
        &format!("zsh 5.{}", "9".repeat(70)),
    ] {
        assert_eq!(read("zsh", banner), None, "{banner:?}");
    }
    // A banner of another tool is not read.
    assert_eq!(read("zsh", "GNU bash, version 5.2.21(1)-release"), None);
}

fn parse_version(tool: &str, output: &str) -> Option<String> {
    outcome::version(tool, output)
}

#[tokio::test]
async fn an_unreadable_auth_answer_shows_unknown_with_the_current_time_not_the_old_signed_in() {
    let signed_in = "found\tcodex\t/usr/bin/codex\tcodex-cli 1.0\u{1f}0\u{1f}\tunknown\tno\nauth\tcodex\tLogged in using ChatGPT \u{1f}0\u{1f}\n";
    let unreadable = "found\tcodex\t/usr/bin/codex\tcodex-cli 1.0\u{1f}0\u{1f}\tunknown\tno\nauth\tcodex\tsomething unexpected \u{1f}1\u{1f}\n";
    let mut first = round("");
    first[4] = output(signed_in);
    let mut second = round("");
    second[4] = output(unreadable);
    first.extend(second);
    let (preflight, _) = setup(first);
    let before = preflight
        .preflight_run(&HostRef::Local, OsFamily::Posix, 1)
        .await
        .unwrap();
    assert_eq!(
        before.probe("codex").unwrap().data[0].signed_in,
        SignIn::SignedIn
    );
    let after = preflight
        .preflight_run(&HostRef::Local, OsFamily::Posix, 2)
        .await
        .unwrap();
    let codex = after.probe("codex").unwrap();
    assert_eq!(codex.status, CheckStatus::Found);
    assert_eq!(
        codex.data[0].signed_in,
        SignIn::Unknown,
        "the current reading is shown"
    );
    assert_eq!(
        codex.data[0].observed_ms,
        Some(2),
        "with the time it was read"
    );
    assert_eq!(codex.data[0].version.as_deref(), Some("1.0"));
}

/// A store whose row cannot be read until something is written over it.
struct Corrupt(Mutex<Option<HostInventory>>);
impl InventoryStore for Corrupt {
    fn get<'a>(&'a self, _: &'a HostRef) -> BoxFuture<'a, Result<HostInventory, StateError>> {
        Box::pin(async {
            self.0
                .lock()
                .unwrap()
                .clone()
                .ok_or_else(|| StateError::Corrupt("unreadable inventory".to_owned()))
        })
    }
    fn put<'a>(
        &'a self,
        _: &'a HostRef,
        inventory: &'a HostInventory,
        _: i64,
    ) -> BoxFuture<'a, Result<(), StateError>> {
        Box::pin(async move {
            *self.0.lock().unwrap() = Some(inventory.clone());
            Ok(())
        })
    }
}

#[tokio::test]
async fn an_unreadable_row_is_reported_by_reads_only_and_a_refresh_replaces_it() {
    let fake = Arc::new(Fake {
        responses: Mutex::new(round("found\tbash\t/bin/bash\tbash 5\tunknown\tyes\n").into()),
        requests: Mutex::new(Vec::new()),
    });
    let preflight = Preflight::new(
        fake,
        Arc::new(Corrupt(Mutex::new(None))),
        Arc::new(Bind::default()),
    );
    assert!(
        preflight.inventory_get(&HostRef::Local).await.is_err(),
        "reported by the read"
    );
    // A default change on an unreadable row finds no previous inventory and refuses cleanly.
    assert!(
        preflight
            .set_default_shell(&HostRef::Local, "/bin/bash", 1)
            .await
            .is_err()
    );
    // A refresh does not fail on the row: it counts as no previous inventory and replaces it.
    let refreshed = preflight
        .preflight_run(&HostRef::Local, OsFamily::Posix, 2)
        .await
        .unwrap();
    assert!(refreshed.shell("/bin/bash").is_some());
    assert_eq!(
        preflight.inventory_get(&HostRef::Local).await.unwrap(),
        refreshed
    );
    preflight
        .set_default_shell(&HostRef::Local, "/bin/bash", 3)
        .await
        .unwrap();
}

/// A store that holds one row, can fail its reads with a chosen error, and always writes.
struct Flaky {
    row: Mutex<HostInventory>,
    read_error: Mutex<Option<fn() -> StateError>>,
}
impl InventoryStore for Flaky {
    fn get<'a>(&'a self, _: &'a HostRef) -> BoxFuture<'a, Result<HostInventory, StateError>> {
        Box::pin(async {
            match *self.read_error.lock().unwrap() {
                Some(make) => Err(make()),
                None => Ok(self.row.lock().unwrap().clone()),
            }
        })
    }
    fn put<'a>(
        &'a self,
        _: &'a HostRef,
        inventory: &'a HostInventory,
        _: i64,
    ) -> BoxFuture<'a, Result<(), StateError>> {
        Box::pin(async move {
            *self.row.lock().unwrap() = inventory.clone();
            Ok(())
        })
    }
}

#[tokio::test]
async fn a_transient_read_failure_writes_nothing_and_a_repairable_row_is_replaced() {
    let verified = {
        let (p, _) = setup(round(VERIFIED_ROUND));
        let first = p
            .preflight_run(&HostRef::Local, OsFamily::Posix, 1)
            .await
            .unwrap();
        p.set_default_shell(&HostRef::Local, "/opt/x/zsh", 2)
            .await
            .unwrap();
        let _ = first;
        p.inventory_get(&HostRef::Local).await.unwrap()
    };
    let flaky = |error: Option<fn() -> StateError>| {
        Arc::new(Flaky {
            row: Mutex::new(verified.clone()),
            read_error: Mutex::new(error),
        })
    };
    // Transient failures: a refresh, a failed lease and a default change all return the read
    // error, and the stored row is untouched.
    for transient in [
        (|| StateError::Unavailable("locked".into())) as fn() -> StateError,
        || StateError::Busy,
        || StateError::Closed,
    ] {
        let store = flaky(Some(transient));
        let fake = Arc::new(Fake {
            responses: Mutex::new(round("found\tbash\t/bin/bash\tbash 5\tunknown\tno\n").into()),
            requests: Mutex::new(Vec::new()),
        });
        let preflight = Preflight::new(fake, store.clone(), Arc::new(Bind::default()));
        assert!(
            preflight
                .preflight_run(&HostRef::Local, OsFamily::Posix, 5)
                .await
                .is_err()
        );
        assert!(
            preflight
                .failed(&HostRef::Local, Reason::Unreachable, 6, Ok(None))
                .await
                .is_err()
        );
        assert!(
            preflight
                .set_default_shell(&HostRef::Local, "/bin/bash", 7)
                .await
                .is_err()
        );
        assert_eq!(
            *store.row.lock().unwrap(),
            verified,
            "the last successful facts survive"
        );
    }
    // A corrupt or newer-version row is repairable: the fresh result replaces it.
    for repairable in [
        (|| StateError::Corrupt("damaged".into())) as fn() -> StateError,
        || StateError::NewerVersion {
            found: 9,
            supported: 1,
        },
    ] {
        let store = flaky(Some(repairable));
        let fake = Arc::new(Fake {
            responses: Mutex::new(round("found\tbash\t/bin/bash\tbash 5\tunknown\tno\n").into()),
            requests: Mutex::new(Vec::new()),
        });
        let preflight = Preflight::new(fake, store.clone(), Arc::new(Bind::default()));
        let fresh = preflight
            .preflight_run(&HostRef::Local, OsFamily::Posix, 5)
            .await
            .unwrap();
        assert_eq!(*store.row.lock().unwrap(), fresh);
        assert!(fresh.shell("/bin/bash").is_some());
    }
}

/// One case per tool: the tool, a hostile line with the tool's own prefix, its real banner and
/// the version a person reads off the banner.
type BannerCase = (&'static str, String, &'static str, &'static str);

/// The shells' cases.
fn hostile_shell_cases(secret: &str) -> Vec<BannerCase> {
    vec![
        (
            "bash",
            format!("GNU bash, version warning: token={secret}"),
            "GNU bash, version 5.2.21(1)-release (x86_64-pc-linux-gnu)",
            "5.2.21",
        ),
        (
            "bash",
            format!("GNU bash, version {secret} was patched"),
            "GNU bash, version 3.2.57(1)-release (arm64-apple-darwin23)",
            "3.2.57",
        ),
        (
            "rbash",
            format!("GNU bash, version {secret} (x) extra"),
            "GNU bash, version 5.2.21(1)-release (x86_64-pc-linux-gnu)",
            "5.2.21",
        ),
        (
            "sh",
            format!("zsh {secret} extra"),
            "zsh 5.9 (x86_64-ubuntu-linux-gnu)",
            "5.9",
        ),
        (
            "zsh",
            format!("zsh {secret}=abc"),
            "zsh 5.9 (arm64-apple-darwin23.0)",
            "5.9",
        ),
        (
            "fish",
            format!("fish, version {secret} extra"),
            "fish, version 3.7.1",
            "3.7.1",
        ),
        (
            "tcsh",
            format!("tcsh {secret} options"),
            "tcsh 6.24.10 (Astron) 2023-03-14 (x86_64-unknown-linux) options wide,nls",
            "6.24.10",
        ),
        (
            "csh",
            format!("tcsh {secret} options"),
            "tcsh 6.24.10 (Astron) 2023-03-14 (x86_64-unknown-linux) options wide,nls",
            "6.24.10",
        ),
        (
            "ksh",
            format!("Version warning: token={secret}"),
            "Version AJM 93u+m/1.0.8 2020-06-26",
            "93u+m/1.0.8",
        ),
        (
            "ksh",
            format!("version: {secret}"),
            "  version         sh (AT&T Research) 93u+m/1.0.8",
            "93u+m/1.0.8",
        ),
        (
            "ksh",
            format!("version         sh (AT&T Research) {secret} extra"),
            "Version A 93u+ 2012-08-01",
            "93u+",
        ),
    ]
}

/// The other tools' cases.
fn hostile_tool_cases(secret: &str) -> Vec<BannerCase> {
    vec![
        (
            "mksh",
            format!("@(#)MIRBSD KSH {secret}"),
            "@(#)MIRBSD KSH R59 2020/10/31",
            "R59",
        ),
        (
            "pdksh",
            format!("@(#)PD KSH v{secret} extra"),
            "@(#)PD KSH v5.2.14 99/07/13.2",
            "5.2.14",
        ),
        ("oksh", format!("oksh {secret} extra"), "oksh 7.5", "7.5"),
        (
            "pwsh",
            format!("PowerShell {secret} extra"),
            "PowerShell 7.4.5",
            "7.4.5",
        ),
        (
            "xonsh",
            format!("xonsh/{secret} extra"),
            "xonsh/0.18.4",
            "0.18.4",
        ),
        (
            "yash",
            format!("Yet another shell, version {secret} extra"),
            "Yet another shell, version 2.57",
            "2.57",
        ),
        (
            "cmd.exe",
            format!("Microsoft Windows [Version {secret} extra]"),
            "Microsoft Windows [Version 10.0.19045.4651]",
            "10.0.19045.4651",
        ),
        (
            "claude",
            format!("{secret} (Claude Code) extra"),
            "1.0.30 (Claude Code)",
            "1.0.30",
        ),
        (
            "codex",
            format!("codex-cli {secret} extra"),
            "codex-cli 0.20.0",
            "0.20.0",
        ),
        ("tmux", format!("tmux {secret} extra"), "tmux 3.4", "3.4"),
    ]
}

fn hostile_banner_cases(secret: &str) -> Vec<BannerCase> {
    let mut cases = hostile_shell_cases(secret);
    cases.extend(hostile_tool_cases(secret));
    cases
}

/// Every version pattern is a whole-line pattern with the version in a capture. For each tool:
/// a hostile line that begins with the tool's own prefix and holds a digit-leading credential
/// is discarded, and the real banner after it gives exactly the version a person reads off it.
#[test]
fn a_hostile_line_with_a_tools_own_prefix_is_never_read_as_its_banner() {
    let secret = "1ghp_abcdefSECRETtoken";
    let cases = hostile_banner_cases(secret);
    for (tool, hostile, banner, expected) in cases {
        let output = format!("{hostile}\u{1e}{banner}");
        assert_eq!(
            parse_version(tool, &output).as_deref(),
            Some(expected),
            "{tool}: {hostile}"
        );
        assert_eq!(
            parse_version(tool, &hostile),
            None,
            "{tool}: {hostile} alone"
        );
    }
    // The whole-line rule: text after a complete banner is not part of it.
    assert_eq!(parse_version("zsh", "zsh 5.9 (x86_64) token=abc"), None);
    assert_eq!(parse_version("fish", "fish, version 3.7.1 token=abc"), None);
}

/// The live comparison again, with stub ksh and mksh printing their real banners first on the
/// PATH, so the Korn-shell versions a machine without them cannot show are compared as well.
#[cfg(unix)]
#[tokio::test]
async fn live_shell_probe_reports_korn_shell_versions_from_real_banners() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("tauminus-korn-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // Only Korn shells: a stub sh or bash first on the PATH would be run for the test's own
    // commands too.
    for name in ["ksh", "mksh"] {
        let (banner, _) = stub_banner(name).unwrap();
        let path = dir.join(name);
        std::fs::write(
            &path,
            format!(
                "#!/bin/sh\nif [ \"$1\" = --version ]; then echo '{banner}'; else exit 2; fi\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let expected = live_shell_comparison("/etc/shells", Some(&dir)).await;
    assert_eq!(
        expected.get(&dir.join("ksh").display().to_string()),
        Some(&Some("93u+m/1.0.8".to_owned()))
    );
    assert_eq!(
        expected.get(&dir.join("mksh").display().to_string()),
        Some(&Some("R59".to_owned()))
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Korn-shell banners are read only in their known forms and with the Korn version shape, so a
/// diagnostic that starts with `Version` can never become the version.
#[test]
fn korn_shell_banners_need_their_known_form_and_version_shape() {
    let real = "Version AJM 93u+m/1.0.8 2020-06-26";
    let secret = "1ghp_abcdefSECRETtoken";
    // A diagnostic before the genuine banner is discarded, and the banner gives exactly its version.
    let before = format!("Version warning {secret}\u{1e}{real}");
    assert_eq!(
        parse_version("ksh", &before).as_deref(),
        Some("93u+m/1.0.8")
    );
    // The shapes of the version and the date are enforced, in every position.
    for line in [
        format!("Version AJM {secret} 2020-06-26"),
        format!("Version AJM 93u+m/1.0.8 {secret}"),
        format!("Version AJM 93u+m/1.0.8 2020-06-26 {secret}"),
        format!("Version {secret} 93u+m/1.0.8 2020-06-26"),
        format!("Version warning: {secret} 2020-06-26"),
        format!("version: {secret}"),
        "Version AJM 93 2020-06-26".to_owned(),
        "Version AJM 1.0 2020-06-26".to_owned(),
        "Version AJM 93u+m/1.0 2020-06-26".to_owned(),
        "Version AJM 93u+m/1.0.8 20-06-26".to_owned(),
    ] {
        assert_eq!(parse_version("ksh", &line), None, "{line}");
    }
    // The known forms read.
    for (line, expected) in [
        ("Version A 93u+ 2012-08-01", "93u+"),
        ("Version JM 93t 08/01/12", "93t"),
        ("Version M 1.0.8 2020-06-26", "1.0.8"),
        (
            "  version         sh (AT&T Research) 93u+m/1.0.8",
            "93u+m/1.0.8",
        ),
        (
            "  version         sh (AT&T Research) 93u+m/1.0.8 2020-06-26",
            "93u+m/1.0.8",
        ),
    ] {
        assert_eq!(
            parse_version("ksh", line).as_deref(),
            Some(expected),
            "{line}"
        );
    }
    assert_eq!(
        parse_version("mksh", &format!("@(#)MIRBSD KSH R59 {secret}")),
        None
    );
    assert_eq!(
        parse_version("pdksh", &format!("@(#)PD KSH v5.2.14 {secret}")),
        None
    );
    // Two banner lines that disagree are unknown, never the first or the last.
    let two = "GNU bash, version 5.2.21(1)-release (x86_64-pc-linux-gnu)\u{1e}GNU bash, version 4.4.1(1)-release (x86_64-pc-linux-gnu)";
    assert_eq!(parse_version("bash", two), None);
    let same = "GNU bash, version 5.2.21(1)-release (x86_64-pc-linux-gnu)\u{1e}GNU bash, version 5.2.21(1)-release (x86_64-pc-linux-gnu)";
    assert_eq!(parse_version("bash", same).as_deref(), Some("5.2.21"));
}

/// The agent CLIs in the forms they print, prefixed and bare.
#[test]
fn agent_cli_versions_read_in_the_forms_the_tools_print() {
    for (tool, output, expected) in [
        ("gemini", "gemini 9.9", Some("9.9")),
        ("gemini", "9.9", Some("9.9")),
        ("gemini", "gemini 0.1.5", Some("0.1.5")),
        ("gemini", "gemini 1ghp_abcSECRET", None),
        ("gemini", "gemini 9.9 token=abc", None),
        ("gemini", "warning 1ghp_abc\u{1e}9.9", None),
        ("claude", "1.0.30 (Claude Code)", Some("1.0.30")),
        ("claude", "1ghp_abc (Claude Code)", None),
        ("codex", "codex-cli 0.20.0", Some("0.20.0")),
        ("codex", "codex-cli 1ghp_abc", None),
        ("opencode", "opencode 0.15.3", Some("0.15.3")),
        ("opencode", "0.15.3", Some("0.15.3")),
        ("opencode", "opencode 1ghp_abc", None),
    ] {
        assert_eq!(
            parse_version(tool, output).as_deref(),
            expected,
            "{tool}: {output}"
        );
    }
}

/// Property-style: for every tool, hostile lines of several credential shapes are placed
/// before, after and instead of its real banner. A credential never reaches the version, and the
/// genuine version is always found when the banner is present.
#[test]
fn no_hostile_line_ever_reaches_a_parsed_version() {
    let credentials = [
        "ghp_abcdefghijklmnopqrstuvwxyz0123456789",
        "sk-abcdefghijklmnopqrstuvwxyz0123456789",
        "AKIAIOSFODNN7EXAMPLE",
        "1abcdefghijklmnop",
        "3f2a9c7e1b4d8f60a5c3e9d2b7f41086",
        "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV",
    ];
    let mut fixtures: Vec<(&str, &str, &str)> = hostile_banner_cases("x")
        .into_iter()
        .map(|(tool, _, banner, expected)| (tool, banner, expected))
        .collect();
    fixtures.extend([
        ("gemini", "gemini 0.1.5", "0.1.5"),
        ("opencode", "opencode 0.15.3", "0.15.3"),
        ("ksh", "Version AJM 93u+m/1.0.8 2020-06-26", "93u+m/1.0.8"),
        (
            "tcsh",
            "tcsh 6.24.10 (Astron) 2023-03-14 (x86_64-unknown-linux) options wide,nls",
            "6.24.10",
        ),
    ]);
    for (tool, banner, expected) in fixtures {
        // The prefix is the banner's own text up to its version: what a hostile line imitates.
        let prefix = &banner[..banner.find(expected).unwrap()];
        for credential in credentials {
            let hostile = [
                format!("{prefix}{credential}"),
                format!(
                    "{prefix}{credential} {}",
                    &banner[prefix.len() + expected.len()..]
                ),
                format!("{prefix}warning {credential}"),
                format!("{prefix}{credential} token={credential}"),
                banner.replacen(expected, credential, 1),
                credential.to_owned(),
            ];
            for line in &hostile {
                for output in [
                    format!("{line}\u{1e}{banner}"),
                    format!("{banner}\u{1e}{line}"),
                    format!("{line}\u{1e}{line}\u{1e}{banner}"),
                ] {
                    let got = parse_version(tool, &output);
                    assert!(
                        got.as_deref() == Some(expected) || got.is_none(),
                        "{tool}: {output:?} read as {got:?}"
                    );
                    assert!(
                        !got.unwrap_or_default().contains(credential),
                        "{tool}: {output:?}"
                    );
                }
                // Instead of the banner, nothing is read.
                assert_eq!(parse_version(tool, line), None, "{tool}: {line:?}");
            }
            // The genuine banner alone, and before a hostile line that cannot match, is found.
            assert_eq!(
                parse_version(tool, banner).as_deref(),
                Some(expected),
                "{tool}"
            );
        }
    }
}

// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The scan script run by a real `sh`, against a stand-in `tmux` for every
//! way tmux can end, and against a real tmux on a socket of its own. Unix
//! only: the script is POSIX and needs `sh`.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::Stdio;

use std::sync::atomic::{AtomicU32, Ordering};
use tokio::process::Command;

use tauminus_app::inventory::{Reason, RuntimeState, ScanFacts, SessionScanner};
use tauminus_app::ports::ExecOutput;
use tauminus_domain::{HostId, HostRef, OsFamily};
use tauminus_runtime::{SCAN_SCRIPT, TmuxScanner};

const LISTING: &str = include_str!("fixtures/tmux-3.4.txt");

/// A scratch directory that is removed with its owner.
struct Scratch(PathBuf);

impl Scratch {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let path = std::env::temp_dir().join(format!(
            "tmx-rt-{label}-{}-{nanos}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn host() -> HostRef {
    HostRef::Saved(HostId::parse("web").unwrap())
}

/// Runs the script with `path` as the only place programs are found and
/// `tmpdir` as where tmux sockets live, as the host's shell would.
async fn run_script(path: &str, tmpdir: &Path) -> ExecOutput {
    run_shell(SCAN_SCRIPT, path, tmpdir).await
}

async fn run_shell(script: &str, path: &str, tmpdir: &Path) -> ExecOutput {
    let out = Command::new("/bin/sh")
        .arg("-c")
        .arg(script)
        .kill_on_drop(true)
        .env_clear()
        .env("PATH", path)
        .env("TMUX_TMPDIR", tmpdir)
        .stdin(Stdio::null())
        .output()
        .await
        .unwrap();
    ExecOutput {
        post_pin_error: None,
        code: out.status.code(),
        stdout: out.stdout,
        stderr: Vec::new(),
        stopped_at_cap: false,
        truncated: false,
    }
}

fn parse(output: &ExecOutput) -> Result<ScanFacts, Reason> {
    TmuxScanner.parse(&host(), OsFamily::Posix, output)
}

/// A directory holding a `tmux` that runs `body` with `-V` answered.
fn stand_in(scratch: &Scratch, body: &str) -> String {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch.path().join("bin");
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("tmux");
    std::fs::write(
        &file,
        format!("#!/bin/sh\nfor a in \"$@\"; do [ \"$a\" = -V ] && {{ echo 'tmux 3.4'; exit 0; }}; done\n{body}\n"),
    )
    .unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
    // The script needs id, head and tr as well.
    format!("{}:/usr/bin:/bin", dir.display())
}

fn listing_body() -> String {
    let mut lines = String::new();
    for line in LISTING.lines().filter(|l| !l.starts_with('#')) {
        lines.push_str(line);
        lines.push('\n');
    }
    format!("cat <<'EOF'\n{lines}EOF")
}

#[tokio::test]
async fn without_tmux_the_scan_says_absent() {
    let scratch = Scratch::new("absent");
    let empty = scratch.path().join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    let output = run_script(empty.to_str().unwrap(), scratch.path()).await;
    assert_eq!(output.code, Some(0));
    let facts = parse(&output).unwrap();
    assert_eq!(facts.runtimes[0].state, RuntimeState::Absent);
}

#[tokio::test]
async fn every_way_tmux_can_end_reads_as_what_it_is() {
    let cases: [(&str, String, Result<RuntimeState, Reason>); 8] = [
        (
            "no server",
            "echo 'no server running on /tmp/tmux-1000/default' >&2; exit 1".into(),
            Ok(RuntimeState::NotRunning),
        ),
        (
            "no socket",
            "echo 'error connecting to /tmp/tmux-1000/default (No such file or directory)' >&2; exit 1".into(),
            Ok(RuntimeState::NotRunning),
        ),
        (
            "permission denied",
            "echo 'error connecting to /tmp/tmux-1000/default (Permission denied)' >&2; exit 1".into(),
            Err(Reason::RuntimeFailed),
        ),
        (
            "the message on two lines",
            "printf 'no server running on /tmp/tmux-1000/default\\nsecond\\n' >&2; exit 1".into(),
            Err(Reason::RuntimeFailed),
        ),
        (
            "another socket",
            "echo 'no server running on /tmp/tmux-1000/other' >&2; exit 1".into(),
            Err(Reason::RuntimeFailed),
        ),
        ("exit 2", "echo 'usage: tmux' >&2; exit 2".into(), Err(Reason::RuntimeFailed)),
        (
            "an unbounded error stream",
            "head -c 5000000 /dev/zero | tr '\\0' x >&2; exit 1".into(),
            Err(Reason::RuntimeFailed),
        ),
        ("a good listing", listing_body(), Ok(RuntimeState::Running)),
    ];
    for (label, body, expected) in cases {
        let scratch = Scratch::new("shim");
        let path = stand_in(&scratch, &body);
        let output = run_script(&path, scratch.path()).await;
        assert!(
            output.stdout.len() < 4096,
            "{label}: an error stream must not reach the output"
        );
        let got = parse(&output).map(|facts| facts.runtimes[0].state);
        assert_eq!(got, expected, "{label}");
    }
}

#[tokio::test]
async fn the_stand_in_listing_reads_through_the_script_trailer() {
    let scratch = Scratch::new("listing");
    let path = stand_in(&scratch, &listing_body());
    let facts = parse(&run_script(&path, scratch.path()).await).unwrap();
    assert_eq!(facts.sessions.len(), 2);
    assert_eq!(facts.runtimes[0].version.as_deref(), Some("3.4"));
}

#[tokio::test]
async fn a_small_inventory_respects_lower_inherited_file_limits() {
    for limits in ["ulimit -f 16", "ulimit -S -f 16"] {
        let scratch = Scratch::new("file-limit");
        let body = format!(
            "[ \"$(ulimit -S -f)\" = 16 ] || exit 42\n{}",
            listing_body()
        );
        let path = stand_in(&scratch, &body);
        let script = format!("{limits} || exit 1\n{SCAN_SCRIPT}");
        let output = run_shell(&script, &path, scratch.path()).await;
        assert_eq!(output.code, Some(0), "{limits}");
        assert_eq!(parse(&output).unwrap().sessions.len(), 2);
    }
}

/// A regular file can accept exactly one session row, then reject every
/// later write while the client still reports success. Pipes have no such limit.
#[tokio::test]
async fn a_full_spool_cannot_hide_sessions_after_a_complete_row() {
    let scratch = Scratch::new("short-write");
    let first = "S 42 100 $0 101 1 0 ";
    let second = "S 42 100 $1 102 1 0 ";
    let body = format!(
        "trap '' XFSZ\nprintf '%s\\n' '{first}{}'\nprintf '%s\\n' '{second}{}' 'S 42 100 $2 103 1 0 later' '=W=' '=P='\nexit 0",
        "a".repeat(511 - first.len()),
        "b".repeat(511 - second.len())
    );
    let path = stand_in(&scratch, &body);
    // Either a 512-byte or a 1024-byte block ends on a complete session row.
    let script = format!("ulimit -f 1 || exit 1\n{SCAN_SCRIPT}");
    let output = run_shell(&script, &path, scratch.path()).await;
    let facts = parse(&output).unwrap();
    assert_eq!(facts.skipped, 0);
    assert_eq!(facts.sessions.len(), 3);
    assert_eq!(facts.sessions[2].session.name, "later");
}

#[tokio::test]
async fn a_marker_inside_a_name_cannot_hide_the_following_sessions() {
    let scratch = Scratch::new("marker-name");
    let body = listing_body().replace(" build\n", " build\n#client-exited\nrest of name\n");
    let path = stand_in(&scratch, &body);
    let output = run_script(&path, scratch.path()).await;
    let facts = parse(&output).unwrap();
    assert_eq!(facts.sessions.len(), 2);
    assert!(
        facts
            .sessions
            .iter()
            .any(|record| record.session.name == "notes and logs")
    );
    assert!(facts.skipped > 0, "an incomplete name must be reported");
}

/// A 3.1c server can keep the stdout fd handed to it by a 3.2+ client after the
/// client exits. The child retains just that descriptor until the test removes the flag.
#[tokio::test]
async fn a_retained_client_stdout_does_not_delay_the_scan() {
    let scratch = Scratch::new("held");
    let hold = scratch.path().join("hold");
    std::fs::write(&hold, []).unwrap();
    let body = format!(
        "{}\n(while [ -f \"$TMUX_TMPDIR/hold\" ]; do sleep 0.1; done) </dev/null 2>/dev/null 3>&- 4>&- &",
        listing_body()
    );
    let path = stand_in(&scratch, &body);
    let checked = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        run_script(&path, scratch.path()),
    )
    .await;
    std::fs::remove_file(hold).unwrap();
    let output = checked.expect("scan waited for EOF after the tmux client exited");
    assert_eq!(parse(&output).unwrap().sessions.len(), 2);
}

// ---- a real tmux, on a socket of its own ----

/// A tmux server in a scratch directory under the socket name `default`, so
/// the script reaches it through `TMUX_TMPDIR` and never the account's own.
/// Sessions are ended one by one, never the server by name.
struct Isolated {
    scratch: Scratch,
    ids: Vec<String>,
}

/// Says why a test did nothing, so a skip is visible in the output.
#[expect(clippy::print_stderr, reason = "names the skipped test's reason")]
fn skip(why: &str) {
    eprintln!("skipped: {why}");
}

/// The same tmux must create the fixture, run the scan and close its sessions.
fn tmux_path() -> String {
    std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into())
}

fn tmux_installed() -> bool {
    std::process::Command::new("tmux")
        .arg("-V")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

impl Isolated {
    fn new() -> Self {
        Self {
            scratch: Scratch::new("real"),
            ids: Vec::new(),
        }
    }

    async fn tmux(&self, args: &[&str]) -> String {
        let out = Command::new("tmux")
            .args(["-L", "default"])
            .args(args)
            .env_clear()
            .env("PATH", tmux_path())
            .env("TMUX_TMPDIR", self.scratch.path())
            .stdin(Stdio::null())
            .output()
            .await
            .unwrap();
        assert!(
            out.status.success(),
            "tmux {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    async fn session(&mut self, name: &str, dir: &Path) -> String {
        let id = self
            .tmux(&[
                "new-session",
                "-d",
                "-P",
                "-F",
                "#{session_id}",
                "-s",
                name,
                "-c",
                dir.to_str().unwrap(),
                "sleep",
                "600",
            ])
            .await;
        self.ids.push(id.clone());
        id
    }

    fn dir(&self, name: &str) -> PathBuf {
        let dir = self.scratch.path().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }
}

impl Drop for Isolated {
    fn drop(&mut self) {
        for id in &self.ids {
            // The last session ends the server too.
            let _ = std::process::Command::new("tmux")
                .args(["-L", "default", "kill-session", "-t", id])
                .env_clear()
                .env("PATH", tmux_path())
                .env("TMUX_TMPDIR", self.scratch.path())
                .stderr(Stdio::null())
                .status();
        }
    }
}

#[tokio::test]
async fn the_real_scan_keeps_an_empty_running_server_distinct_from_no_server() {
    if !tmux_installed() {
        skip("tmux is not installed");
        return;
    }
    let mut tmux = Isolated::new();
    let work = tmux.dir("empty");
    let id = tmux.session("last", &work).await;
    let pid = tmux.tmux(&["display-message", "-p", "#{pid}"]).await;
    let second = tmux.session("another", &work).await;
    let path = std::env::var("TAUMINUS_TEST_TMUX_CLIENT_PATH").unwrap_or_else(|_| tmux_path());
    let scan = async || {
        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            run_script(&path, tmux.scratch.path()),
        )
        .await
    };
    let both = parse(&scan().await.expect("two-session scan timed out")).unwrap();
    assert_eq!(both.sessions.len(), 2);
    tmux.tmux(&["kill-session", "-t", &second]).await;
    let one = parse(&scan().await.expect("one-session scan timed out")).unwrap();
    assert_eq!(one.sessions.len(), 1);
    tmux.tmux(&["set-option", "-s", "exit-empty", "off"]).await;
    tmux.tmux(&["kill-session", "-t", &id]).await;
    let output = scan().await;
    tmux.tmux(&["set-option", "-s", "exit-empty", "on"]).await;
    let output = output.expect("live empty server scan waited for pipe EOF");
    let witness = format!("E 0 {pid}");
    assert!(
        std::str::from_utf8(&output.stdout)
            .unwrap()
            .lines()
            .any(|line| line == witness)
    );
    let facts = parse(&output).unwrap();
    assert_eq!(facts.runtimes[0].state, RuntimeState::Running);
    assert_eq!(facts.sessions.len(), 0);
    assert_eq!(facts.skipped, 0);
}

fn assert_window_directories(
    record: &tauminus_app::inventory::SessionRecord,
    api: &Path,
    notes: &Path,
    paths: &str,
) {
    let api_dir = api.to_str().unwrap();
    let notes_dir = notes.to_str().unwrap();
    // 3.1c has neither start path, 3.2a has the session path, and newer
    // versions also report the pane's own path.
    let (first, second) = match paths {
        "00" => (None, None),
        "01" => (Some(api_dir), Some(api_dir)),
        "10" | "11" => (Some(api_dir), Some(notes_dir)),
        other => panic!("unexpected path capability flags {other}"),
    };
    assert_eq!(record.session.windows[0].start_dir.as_deref(), first);
    assert_eq!(record.session.windows[1].start_dir.as_deref(), second);
    assert_eq!(
        record.session.windows[1].current_dir.as_deref(),
        Some(notes_dir)
    );
}

async fn assert_tabbed_session_name(tmux: &Isolated, session_id: &str, scanned_name: &str) {
    // tmux versions differ in how they store and print a control character.
    let listing = tmux
        .tmux(&["-u", "list-sessions", "-F", "#{session_id} #{session_name}"])
        .await;
    let prefix = format!("{session_id} ");
    let reported = listing
        .lines()
        .find_map(|line| line.strip_prefix(&prefix))
        .unwrap();
    assert_eq!(scanned_name, reported.replace('\t', ""));
}

#[tokio::test]
async fn a_real_tmux_with_odd_names_and_splits_reads_into_sessions_windows_and_panes() {
    if !tmux_installed() {
        skip("tmux is not installed");
        return;
    }
    let mut tmux = Isolated::new();
    let api = tmux.dir("api");
    let notes = tmux.dir("notes dir");
    let long = "n".repeat(300);
    let build = tmux.session("build", &api).await;
    let tabbed = tmux.session("tab\there", &notes).await;
    tmux.session("quote\"s'", &notes).await;
    tmux.session("dự án", &api).await;
    tmux.session(&long, &api).await;
    tmux.session("bell\u{7}", &api).await;
    let notes_pane = tmux
        .tmux(&[
            "new-window",
            "-d",
            "-P",
            "-F",
            "#{pane_id}",
            "-t",
            &build,
            "-c",
            notes.to_str().unwrap(),
            "sleep",
            "600",
        ])
        .await;
    tmux.tmux(&[
        "split-window",
        "-t",
        &build,
        "-c",
        api.to_str().unwrap(),
        "sleep",
        "600",
    ])
    .await;

    let output = run_script(&tmux_path(), tmux.scratch.path()).await;
    assert_eq!(
        output.code,
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let facts = parse(&output).unwrap();
    assert_eq!(facts.skipped, 0);
    assert_eq!(facts.sessions.len(), 6);
    assert_eq!(facts.runtimes[0].state, RuntimeState::Running);

    let names: Vec<&str> = facts
        .sessions
        .iter()
        .map(|s| s.session.name.as_str())
        .collect();
    assert!(
        names.contains(&"build") && names.contains(&"dự án"),
        "{names:?}"
    );
    assert!(
        names
            .iter()
            .all(|n| n.chars().count() <= 128 && !n.chars().any(char::is_control))
    );

    let record = facts
        .sessions
        .iter()
        .find(|s| s.session.name == "build")
        .unwrap();
    assert_eq!(record.session.key.runtime_id.as_str(), build);
    assert_eq!(record.session.windows.len(), 2, "two windows");
    assert_eq!(record.panes.len(), 3, "the first window has two panes");
    let paths = tmux
        .tmux(&[
            "display-message",
            "-p",
            "-t",
            &notes_pane,
            "#{?pane_start_path,1,0}#{?session_path,1,0}",
        ])
        .await;
    assert_window_directories(record, &api, &notes, &paths);
    let notes_dir = notes.to_str().unwrap();
    // The version of the script's own line is the one tmux reports.
    let reported = tmux.tmux(&["-V"]).await;
    assert_eq!(
        format!("tmux {}", facts.runtimes[0].version.as_deref().unwrap()),
        reported
    );
    let tabbed_record = facts
        .sessions
        .iter()
        .find(|s| s.session.key.runtime_id.as_str() == tabbed)
        .unwrap();
    assert_tabbed_session_name(&tmux, &tabbed, &tabbed_record.session.name).await;
    assert_eq!(
        tabbed_record.session.windows[0].start_dir.as_deref(),
        (paths != "00").then_some(notes_dir)
    );
}

#[tokio::test]
async fn a_scan_never_starts_a_server_and_a_missing_one_is_not_running() {
    if !tmux_installed() {
        skip("tmux is not installed");
        return;
    }
    let scratch = Scratch::new("none");
    let output = run_script(&tmux_path(), scratch.path()).await;
    let facts = parse(&output).unwrap();
    assert_eq!(facts.runtimes[0].state, RuntimeState::NotRunning);
    assert_eq!(facts.sessions.len(), 0);
    // No socket or socket directory was made for a listing.
    let made: Vec<_> = std::fs::read_dir(scratch.path())
        .unwrap()
        .flatten()
        .map(|e| e.file_name())
        .collect();
    assert!(made.is_empty(), "the scan created {made:?}");
}

#[tokio::test]
async fn a_window_linked_into_another_session_and_at_a_second_index_is_listed_under_each() {
    if !tmux_installed() {
        skip("tmux is not installed");
        return;
    }
    let mut tmux = Isolated::new();
    let dir = tmux.dir("shared");
    let first = tmux.session("first", &dir).await;
    let second = tmux.session("second", &dir).await;
    // `first`'s window 0 goes into `second` at index 5, and into `first`
    // itself at index 7: one window id, three memberships, one pane id.
    let source = format!("{first}:0");
    tmux.tmux(&["link-window", "-s", &source, "-t", &format!("{second}:5")])
        .await;
    tmux.tmux(&["link-window", "-s", &source, "-t", &format!("{first}:7")])
        .await;
    let output = run_script(&tmux_path(), tmux.scratch.path()).await;
    assert_eq!(output.code, Some(0));
    let facts = parse(&output).unwrap();
    assert_eq!(facts.skipped, 0, "tmux's own output skips nothing");
    assert_eq!(facts.sessions.len(), 2);
    let find = |id: &str| {
        facts
            .sessions
            .iter()
            .find(|s| s.session.key.runtime_id.as_str() == id)
            .unwrap()
    };
    let indices =
        |id: &str| -> Vec<u32> { find(id).session.windows.iter().map(|w| w.index).collect() };
    assert_eq!(indices(&first), [0, 7]);
    assert_eq!(indices(&second), [0, 5]);
    // The shared pane is under both memberships of `first` and one of `second`.
    let shared: Vec<(u32, &str)> = find(&first)
        .panes
        .iter()
        .map(|p| (p.window, p.id.as_str()))
        .collect();
    assert_eq!(shared.len(), 2);
    assert_eq!(shared[0].1, shared[1].1);
    let available = tmux
        .tmux(&[
            "display-message",
            "-p",
            "-t",
            shared[0].1,
            "#{?pane_start_path,1,0}#{?session_path,1,0}",
        ])
        .await;
    let start = match available.as_str() {
        "00" => None,
        "01" | "10" | "11" => Some(dir.to_str().unwrap()),
        other => panic!("unexpected path capability flags {other}"),
    };
    for record in &facts.sessions {
        for pane in &record.panes {
            assert_eq!(pane.start_dir.as_deref(), start);
        }
        for window in &record.session.windows {
            assert_eq!(window.start_dir.as_deref(), start);
        }
    }
    assert_eq!(find(&second).panes.len(), 2);
}

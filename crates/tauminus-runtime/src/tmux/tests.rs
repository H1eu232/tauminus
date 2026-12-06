// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use tauminus_app::inventory::{MAX_LINES, MAX_NAME_CHARS, MAX_OUTPUT, RuntimeState};
use tauminus_domain::HostId;

use super::*;

const TMUX_32: &str = include_str!("../../tests/fixtures/tmux-3.2.txt");
const TMUX_34: &str = include_str!("../../tests/fixtures/tmux-3.4.txt");
const TMUX_35: &str = include_str!("../../tests/fixtures/tmux-3.5.txt");

fn host() -> HostRef {
    HostRef::Saved(HostId::parse("web").unwrap())
}

fn run(text: &str, code: Option<i32>) -> Result<ScanFacts, Reason> {
    let output = ExecOutput {
        post_pin_error: None,
        code,
        stdout: text.as_bytes().to_vec(),
        stderr: Vec::new(),
        stopped_at_cap: false,
        truncated: false,
    };
    TmuxScanner.parse(&host(), OsFamily::Posix, &output)
}

fn ok(text: &str) -> ScanFacts {
    run(text, Some(0)).unwrap()
}

/// The sessions of a listing with one server, built from lines.
fn listing(lines: &[&str]) -> String {
    let mut text = String::from("#version\ttmux 3.4\n");
    for line in lines {
        text.push_str(line);
        text.push('\n');
    }
    text.push_str("#end\t0\tok\n");
    text
}

/// One session `$0` with one window and one pane, with `name` as its name.
fn named(name: &str) -> String {
    listing(&[
        &format!("S 10 20 $0 30 1 0 {name}"),
        "D $0 /srv",
        "=W=",
        "W $0 @0 0 1 sh",
        "=P=",
        "P $0 @0 0 0 %0 40 0 /srv",
        "Q %0 /srv",
    ])
}

#[test]
fn a_live_empty_server_requires_an_explicit_zero_count_and_pid() {
    let empty = ok(&listing(&["E 0 321"]));
    assert_eq!(empty.sessions.len(), 0);
    assert_eq!(empty.runtimes[0].state, RuntimeState::Running);
    for bad in [
        vec!["E 1 321"],
        vec!["E 0 0"],
        vec!["E 0 321", "S 321 20 $0 30 1 0 one"],
    ] {
        assert_eq!(run(&listing(&bad), Some(0)), Err(Reason::BadOutput));
    }
}

#[test]
fn a_successful_client_status_cannot_complete_a_session_prefix() {
    for sections in [vec![], vec!["=W="], vec!["=W=", "W $0 @0 0 1 sh"]] {
        let mut rows = vec!["S 10 20 $0 30 1 0 build"];
        rows.extend(sections);
        assert_eq!(run(&listing(&rows), Some(0)), Err(Reason::BadOutput));
    }
}

#[test]
fn a_window_keeps_its_stable_id_apart_from_its_index() {
    let facts = ok(&listing(&[
        "S 10 20 $0 30 1 0 build",
        "D $0 /srv",
        "=W=",
        "W $0 @7 0 1 sh",
        "=P=",
        "P $0 @7 0 0 %0 40 0 /srv",
        "Q %0 /srv",
    ]));
    let window = &facts.sessions[0].session.windows[0];
    assert_eq!(window.index, 0);
    assert_eq!(window.id, Some(7));
}

#[test]
fn listings_of_tmux_3_2_3_4_and_3_5_parse_into_the_same_records() {
    let (a, b, c) = (ok(TMUX_32), ok(TMUX_34), ok(TMUX_35));
    assert_eq!(a.sessions.len(), 2);
    assert_eq!(a.sessions, b.sessions, "3.2 and 3.4");
    assert_eq!(b.sessions, c.sessions, "3.4 and 3.5");
    assert_eq!((a.skipped, b.skipped, c.skipped), (0, 0, 0));
    let versions: Vec<_> = [&a, &b, &c]
        .iter()
        .map(|facts| facts.runtimes[0].version.clone())
        .collect();
    assert_eq!(
        versions,
        [Some("3.2a".into()), Some("3.4".into()), Some("3.5a".into())]
    );
    assert!(
        [&a, &b, &c]
            .iter()
            .all(|f| f.runtimes[0].state == RuntimeState::Running)
    );
}

#[test]
fn a_session_keeps_the_start_and_current_directory_of_each_pane_and_window() {
    let facts = ok(TMUX_34);
    let build = &facts.sessions[0];
    assert_eq!(build.session.name, "build");
    assert_eq!(build.witness, 1_796_350_630);
    assert_eq!(build.attached, 1);
    assert_eq!(
        build.session.key.instance,
        tauminus_domain::RuntimeInstance::tmux(4_174_166, 1_796_350_630)
    );
    assert_eq!(build.session.key.runtime_id.as_str(), "$0");
    let editor = &build.session.windows[0];
    assert_eq!(editor.name, "editor");
    // A window shows the first pane: it started in /srv/api and sits in src.
    assert_eq!(editor.start_dir.as_deref(), Some("/srv/api"));
    assert_eq!(editor.current_dir.as_deref(), Some("/srv/api/src"));
    let dirs: Vec<_> = build
        .panes
        .iter()
        .map(|p| {
            (
                p.window,
                p.id.as_str(),
                p.start_dir.as_deref(),
                p.current_dir.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        dirs,
        [
            (0, "%0", Some("/srv/api"), Some("/srv/api/src")),
            (0, "%1", Some("/srv/api"), Some("/srv/api")),
            (1, "%2", Some("/srv/api"), Some("/srv/api")),
        ]
    );
    assert_eq!(facts.sessions[1].session.name, "notes and logs");
}

#[test]
fn the_pane_start_directory_falls_back_to_the_session_directory() {
    let text = listing(&[
        "S 10 20 $0 30 1 0 a",
        "D $0 /srv/a",
        "=W=",
        "W $0 @0 0 1 sh",
        "=P=",
        "P $0 @0 0 0 %0 40 0 /tmp",
        "Q %0 ",
    ]);
    let facts = ok(&text);
    let window = &facts.sessions[0].session.windows[0];
    assert_eq!(window.start_dir.as_deref(), Some("/srv/a"));
    assert_eq!(window.current_dir.as_deref(), Some("/tmp"));
}

#[test]
fn a_session_name_with_odd_characters_parses_and_never_breaks_the_list() {
    let long = "n".repeat(10_240);
    let cases: Vec<(&str, String, &str)> = vec![
        // tmux prints a tab, a newline and ESC as escapes, which are plain text.
        ("escaped tab", r"a\tb".into(), r"a\tb"),
        ("escaped newline", r"a\nb".into(), r"a\nb"),
        ("escaped ESC", r"x\033[31mred".into(), r"x\033[31mred"),
        ("double quote", "say \"hi\"".into(), "say \"hi\""),
        ("single quote", "it's".into(), "it's"),
        (
            "a shell word",
            "$(reboot) `id` ;rm".into(),
            "$(reboot) `id` ;rm",
        ),
        ("a raw ESC", "x\u{1b}[31mred".into(), "x[31mred"),
        ("a raw tab", "a\tb".into(), "ab"),
        ("bidi override", "ab\u{202e}cd".into(), "abcd"),
        ("zero width", "a\u{200b}b\u{feff}c".into(), "abc"),
        (
            "a name in another script",
            "dự án 日本語".into(),
            "dự án 日本語",
        ),
        ("10 KB", long.clone(), &long[..MAX_NAME_CHARS]),
        (
            "a credential",
            "https://ops:hunter2@git.example/x".into(),
            "https://ops:hunter2@git.example/x",
        ),
        ("only hidden characters", "\u{200b}\u{202e}".into(), "$0"),
    ];
    for (label, name, shown) in cases {
        let facts = ok(&named(&name));
        assert_eq!(facts.sessions.len(), 1, "{label}");
        let session = &facts.sessions[0].session;
        assert_eq!(session.name, shown, "{label}");
        assert!(
            !session.name.chars().any(char::is_control)
                && session.name.chars().count() <= MAX_NAME_CHARS,
            "{label}"
        );
        assert_eq!(facts.sessions[0].session.windows.len(), 1, "{label}");
    }
}

#[test]
fn a_raw_newline_in_a_name_cannot_forge_a_record() {
    // tmux escapes a newline. If an output had one, the forged line must not
    // become a session, a window or a pane.
    let forged_session = listing(&[
        "S 10 20 $0 30 1 0 x",
        "S 10 20 $9 30 1 0 forged",
        "D $0 /srv",
        "=W=",
        "W $0 @0 0 1 sh",
        "=P=",
        "P $0 @0 0 0 %0 40 0 /srv",
    ]);
    // A second session is a listing; the scan cannot tell it from a real one,
    // and `session_windows` says the first has no window for the `$9` line.
    assert_eq!(ok(&forged_session).sessions.len(), 2);
    let forged_window = listing(&[
        "S 10 20 $0 30 1 0 one",
        "D $0 /srv",
        "=W=",
        "W $0 @0 0 1 sh",
        "W $0 @9 9 1 forged",
        "=P=",
        "P $0 @0 0 0 %0 40 0 /srv",
    ]);
    // More windows than tmux counted: the extra one is dropped and counted.
    let facts = ok(&forged_window);
    assert_eq!(facts.sessions[0].session.windows.len(), 1);
    assert_eq!(facts.sessions[0].session.windows[0].name, "sh");
    assert_eq!(facts.skipped, 1);
    let forged_pane = listing(&[
        "S 10 20 $0 30 1 0 one",
        "=W=",
        "W $0 @0 0 1 sh",
        "=P=",
        "P $0 @0 0 0 %0 40 0 /srv",
        "P $0 @0 0 1 %9 41 0 /etc",
    ]);
    let facts = ok(&forged_pane);
    assert_eq!(facts.sessions[0].panes.len(), 1);
    assert_eq!(facts.sessions[0].panes[0].id, "%0");
    assert_eq!(facts.skipped, 1);
    // A record in the wrong section is a line with no place: skipped and counted.
    let misplaced = listing(&["S 10 20 $0 30 1 0 one", "W $0 @0 0 1 sh", "=W=", "=P="]);
    let facts = ok(&misplaced);
    assert_eq!((facts.sessions.len(), facts.skipped), (1, 1));
}

#[test]
fn lines_without_a_valid_shape_are_skipped_and_counted() {
    let text = listing(&[
        "S 10 20 $0 30 1 0 good",
        "S 0 20 $1 30 1 0 pid-zero",
        "S 010 20 $2 30 1 0 leading-zero",
        "S 10 20 3 30 1 0 id-without-dollar",
        "S 10 20 $4 30 1 x name",
        "S 10 20 $5 30 1",
        "garbage",
        "S",
        "=W=",
        "W $0 @0 0 1 sh",
        "W $7 @1 0 1 orphan-window",
        "W $0 1 0 1 bad-window-id",
        "=P=",
        "P $0 @0 0 0 %0 40 0 /srv",
        "P $0 @0 0 1 %1 40 maybe /srv",
        "P $0 @8 8 0 %2 40 0 /srv",
        "Q %9 /srv",
    ]);
    let facts = ok(&text);
    assert_eq!(facts.sessions.len(), 1);
    assert_eq!(facts.sessions[0].session.windows.len(), 1);
    assert_eq!(facts.sessions[0].panes.len(), 1);
    assert_eq!(facts.skipped, 12);
}

#[test]
fn excess_child_panes_leave_the_session_list_complete() {
    let mut rows = vec![
        "S 10 20 $0 30 1 0 other".to_owned(),
        "=W=".to_owned(),
        "W $0 @0 0 65 sh".to_owned(),
        "=P=".to_owned(),
    ];
    rows.extend((0..65).map(|i| format!("P $0 @0 0 {i} %{i} 40 0 /srv")));
    let lines: Vec<_> = rows.iter().map(String::as_str).collect();
    let facts = ok(&listing(&lines));
    assert_eq!((facts.sessions[0].panes.len(), facts.skipped), (64, 1));
    assert_eq!(facts.runtimes[0].session_list_complete, Some(true));
    for invalid in ["S malformed", "corrupt row"] {
        let facts = ok(&named("live").replace("=W=", &format!("{invalid}\n=W=")));
        assert_eq!(facts.runtimes[0].session_list_complete, Some(false));
    }
}

#[test]
fn an_invalid_utf8_line_is_skipped_and_the_rest_is_read() {
    let mut bytes = b"#version\ttmux 3.4\nS 10 20 $0 30 1 0 ok\n".to_vec();
    bytes.extend_from_slice(b"S 10 20 $1 30 1 0 \xff\xfe\n=W=\n=P=\n#end\t0\tok\n");
    let output = ExecOutput {
        post_pin_error: None,
        code: Some(0),
        stdout: bytes,
        stderr: Vec::new(),
        stopped_at_cap: false,
        truncated: false,
    };
    let facts = TmuxScanner
        .parse(&host(), OsFamily::Posix, &output)
        .unwrap();
    assert_eq!(facts.runtimes[0].session_list_complete, Some(false));
    assert_eq!((facts.sessions.len(), facts.skipped), (1, 1));
}

#[test]
fn a_path_that_is_too_long_or_hides_text_is_left_out_not_shown() {
    let long = format!("/{}", "d".repeat(tauminus_domain::MAX_PATH));
    for (label, path) in [
        ("too long", long.as_str()),
        ("bidi", "/srv/\u{202e}evil"),
        ("a raw ESC", "/srv/\u{1b}[2J"),
        ("trailing space", "/srv/a "),
        ("empty", ""),
    ] {
        let text = listing(&[
            "S 10 20 $0 30 1 0 one",
            &format!("D $0 {path}"),
            "=W=",
            "W $0 @0 0 1 sh",
            "=P=",
            &format!("P $0 @0 0 0 %0 40 0 {path}"),
        ]);
        let facts = ok(&text);
        let window = &facts.sessions[0].session.windows[0];
        assert_eq!(
            (&window.start_dir, &window.current_dir),
            (&None, &None),
            "{label}"
        );
    }
}

#[test]
fn a_record_that_contradicts_another_is_skipped_and_counted_and_the_first_stays() {
    let cases: [(&str, Vec<&str>, usize); 8] = [
        (
            "one session id twice",
            vec!["S 10 20 $0 30 1 0 a", "S 10 20 $0 30 1 0 b", "=W=", "=P="],
            1,
        ),
        (
            "two server instances",
            vec!["S 10 20 $0 30 1 0 a", "S 11 20 $1 30 1 0 b", "=W=", "=P="],
            1,
        ),
        (
            "one membership twice",
            vec![
                "S 10 20 $0 30 2 0 a",
                "=W=",
                "W $0 @0 0 1 a",
                "W $0 @5 0 1 b",
                "=P=",
            ],
            1,
        ),
        (
            "one window id with two names",
            vec![
                "S 10 20 $0 30 2 0 a",
                "=W=",
                "W $0 @0 0 1 a",
                "W $0 @0 1 1 b",
                "=P=",
            ],
            1,
        ),
        (
            "one pane twice in a membership",
            vec![
                "S 10 20 $0 30 1 0 a",
                "=W=",
                "W $0 @0 0 2 a",
                "=P=",
                "P $0 @0 0 0 %0 1 0 /a",
                "P $0 @0 0 1 %0 1 0 /a",
            ],
            1,
        ),
        (
            "one pane with two processes",
            vec![
                "S 10 20 $0 30 2 0 a",
                "=W=",
                "W $0 @0 0 1 a",
                "W $0 @0 1 1 a",
                "=P=",
                "P $0 @0 0 0 %0 1 0 /a",
                "P $0 @0 1 0 %0 2 0 /a",
            ],
            1,
        ),
        (
            "one session path twice",
            vec!["S 10 20 $0 30 1 0 a", "D $0 /a", "D $0 /b", "=W=", "=P="],
            1,
        ),
        (
            "two start paths for one pane",
            vec![
                "S 10 20 $0 30 1 0 a",
                "=W=",
                "W $0 @0 0 1 a",
                "=P=",
                "P $0 @0 0 0 %0 1 0 /a",
                "Q %0 /a",
                "Q %0 /b",
            ],
            1,
        ),
    ];
    for (label, lines, skipped) in cases {
        let facts = ok(&listing(&lines));
        assert_eq!(facts.skipped, u32::try_from(skipped).unwrap(), "{label}");
        let first = &facts.sessions[0];
        assert_eq!(first.session.key.runtime_id.as_str(), "$0", "{label}");
        assert!(matches!(first.session.name.as_str(), "a"), "{label}");
    }
}

#[test]
fn output_that_is_not_a_listing_still_fails_the_scan() {
    for (label, lines) in [
        (
            "a marker twice",
            vec!["S 10 20 $0 30 1 0 a", "=W=", "=W=", "=P="],
        ),
        (
            "markers out of order",
            vec!["S 10 20 $0 30 1 0 a", "=P=", "=W="],
        ),
    ] {
        assert_eq!(
            run(&listing(&lines), Some(0)),
            Err(Reason::BadOutput),
            "{label}"
        );
    }
    // Too many broken lines is not a listing either; just under the bound is.
    let mut lines = vec!["S 10 20 $0 30 1 0 a".to_owned()];
    lines.extend((0..1000).map(|i| format!("S {i}")));
    lines.extend(["=W=".to_owned(), "=P=".to_owned()]);
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    assert_eq!(ok(&listing(&refs)).skipped, 1000);
    lines.insert(1, "S x".to_owned());
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    assert_eq!(run(&listing(&refs), Some(0)), Err(Reason::BadOutput));
}

#[test]
fn a_listing_with_no_session_line_is_not_an_empty_list() {
    assert_eq!(
        run(&listing(&["=W=", "=P="]), Some(0)),
        Err(Reason::BadOutput)
    );
}

#[test]
fn output_over_8_mib_or_20_000_lines_or_truncated_ends_the_scan_as_failed() {
    let lines = |n: usize| "S 10 20 $0 30 1 0 x\n".repeat(n);
    let cases = [
        ("20 001 lines", lines(MAX_LINES + 1).into_bytes(), false),
        ("8 MiB and one byte", vec![b'a'; MAX_OUTPUT + 1], false),
        ("marked truncated", b"#end\t0\tok\n".to_vec(), true),
    ];
    for code in [Some(0), Some(1), Some(2), None] {
        for (label, stdout, truncated) in &cases {
            let output = ExecOutput {
                post_pin_error: None,
                code,
                stdout: stdout.clone(),
                stderr: Vec::new(),
                stopped_at_cap: false,
                truncated: *truncated,
            };
            assert_eq!(
                TmuxScanner.parse(&host(), OsFamily::Posix, &output),
                Err(Reason::Overflow),
                "{label}, exit {code:?}"
            );
        }
    }
}

/// A label, the output, the exit status and what the scan must make of them.
type Case = (
    &'static str,
    String,
    Option<i32>,
    Result<RuntimeState, Reason>,
);

#[test]
fn the_exit_status_and_the_trailer_decide_what_the_output_means() {
    let none = "#version\ttmux 3.4\n";
    let cases: [Case; 14] = [
        (
            "absent",
            "#end\t0\tabsent\n".into(),
            Some(0),
            Ok(RuntimeState::Absent),
        ),
        (
            "no server with its clean marker",
            format!("{none}#end\t1\tnoserver\n"),
            Some(1),
            Ok(RuntimeState::NotRunning),
        ),
        (
            "no server but a record",
            format!("{none}S 10 20 $0 30 1 0 a\n#end\t1\tnoserver\n"),
            Some(1),
            Err(Reason::BadOutput),
        ),
        (
            "exit 1 for another reason",
            format!("{none}#end\t1\terror\n"),
            Some(1),
            Err(Reason::RuntimeFailed),
        ),
        (
            "exit 1 and no trailer",
            "boom\n".into(),
            Some(1),
            Err(Reason::RuntimeFailed),
        ),
        (
            "exit 2 with the no-server marker",
            format!("{none}#end\t2\tnoserver\n"),
            Some(2),
            Err(Reason::RuntimeFailed),
        ),
        (
            "exit 127",
            "sh: tmux: not found\n".into(),
            Some(127),
            Err(Reason::RuntimeFailed),
        ),
        (
            "killed by a signal",
            format!("{none}#end\t0\tok\n"),
            None,
            Err(Reason::RuntimeFailed),
        ),
        (
            "the trailer says 0 and the process 1",
            format!("{none}#end\t0\tok\n"),
            Some(1),
            Err(Reason::BadOutput),
        ),
        (
            "exit 0 and no trailer",
            format!("{none}S 10 20 $0 30 1 0 a\n=W=\n=P=\n"),
            Some(0),
            Err(Reason::BadOutput),
        ),
        (
            "a line after the trailer",
            format!("{none}#end\t0\tabsent\nextra\n"),
            Some(0),
            Err(Reason::BadOutput),
        ),
        (
            "an unknown kind",
            format!("{none}#end\t0\tfine\n"),
            Some(0),
            Err(Reason::BadOutput),
        ),
        (
            "absent but a record",
            "S 10 20 $0 30 1 0 a\n#end\t0\tabsent\n".into(),
            Some(0),
            Err(Reason::BadOutput),
        ),
        (
            "two trailers",
            format!("{none}#end\t0\tabsent\n#end\t0\tabsent\n"),
            Some(0),
            Err(Reason::BadOutput),
        ),
    ];
    for (label, text, code, expected) in cases {
        let got = run(&text, code).map(|facts| {
            assert!(facts.sessions.is_empty(), "{label}");
            facts.runtimes[0].state
        });
        assert_eq!(got, expected, "{label}");
    }
}

#[test]
fn a_runtime_that_is_absent_or_stopped_is_a_fact_and_not_a_failed_scan() {
    let absent = run("#end\t0\tabsent\n", Some(0)).unwrap();
    assert_eq!(absent.runtimes[0].version, None);
    let stopped = run("#version\ttmux 3.4\n#end\t1\tnoserver\n", Some(1)).unwrap();
    assert_eq!(stopped.runtimes[0].version.as_deref(), Some("3.4"));
}

#[test]
fn only_a_plain_version_token_is_kept() {
    for (line, expected) in [
        ("tmux 3.4", Some("3.4")),
        ("tmux next-3.6", Some("next-3.6")),
        ("tmux 3.2a", Some("3.2a")),
        ("tmux 3.4; rm -rf /", None),
        ("tmux ", None),
        ("tmux \u{202e}3.4", None),
        ("screen 4.9", None),
        ("tmux garbage", None),
        (&format!("tmux 3.{}", "9".repeat(40)), None),
    ] {
        let text = format!("#version\t{line}\n#end\t1\tnoserver\n");
        let facts = run(&text, Some(1)).unwrap();
        assert_eq!(facts.runtimes[0].version.as_deref(), expected, "{line}");
    }
}

#[test]
fn a_failure_never_carries_text_from_the_host() {
    let secret = "hunter2";
    for text in [
        format!("S 10 20 $0 30 1 0 {secret}\nS 10 20 $0 30 1 0 {secret}\n#end\t0\tok\n"),
        format!("#end\t1\terror\n{secret}\n"),
        format!("{secret}\n"),
    ] {
        for code in [Some(0), Some(1), Some(2)] {
            if let Err(reason) = run(&text, code) {
                assert!(!reason.message().contains(secret));
                assert!(!format!("{reason:?}").contains(secret));
            }
        }
    }
}

#[test]
fn the_command_is_one_fixed_posix_script_and_windows_has_none() {
    let argv = TmuxScanner.argv(OsFamily::Posix).unwrap();
    assert_eq!(argv, ["sh", "-c", SCAN_SCRIPT]);
    assert_eq!(TmuxScanner.argv(OsFamily::Windows), None);
    // The script names the formats this parser reads, and no other.
    for format in [
        FORMAT_SESSIONS,
        FORMAT_SESSION_PATHS,
        FORMAT_WINDOWS,
        FORMAT_PANES,
        FORMAT_PANE_STARTS,
    ] {
        assert!(SCAN_SCRIPT.contains(&format!("-F '{format}'")), "{format}");
    }
    // One tmux invocation: every listing is joined by ';' in one command.
    assert_eq!(SCAN_SCRIPT.matches("tmux -u -S").count(), 1);
    // The environment that redirects tmux is cleared first, and the script
    // never reads a name from the host to build a command.
    let first_command = SCAN_SCRIPT.lines().find(|l| !l.starts_with('#')).unwrap();
    assert_eq!(
        first_command,
        "unset TMUX TMUX_PANE HC_SESSION HC_SOCKET HC_TERMINAL_ID"
    );
    assert!(!SCAN_SCRIPT.contains("$1") && !SCAN_SCRIPT.contains("$@"));
}

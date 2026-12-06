// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::fmt::Write as _;

use super::*;

fn id(text: &str) -> RuntimeId {
    RuntimeId::parse(text).unwrap()
}

const GOOD: &str = "P 4242 1700000000 $3 1700000005\nV 3.4\nW @1 1\nW @2 2\n";

/// The canonical text of a probe, written without the parser's code.
fn render(probe: &Probe, version: &str, window_ids: &[&str]) -> String {
    let instance = probe.instance.as_str().strip_prefix("tmux:").unwrap();
    let (pid, start) = instance.split_once(':').unwrap();
    let mut text = format!(
        "P {pid} {start} {} {}\nV {version}\n",
        probe.id, probe.created
    );
    for (window, panes) in window_ids.iter().zip(&probe.window_panes) {
        writeln!(text, "W {window} {panes}").unwrap();
    }
    text
}

#[test]
fn a_session_name_is_the_set_the_adr_allows() {
    for ok in ["a", "work", "a.b_c-d", "0", "x".repeat(64).as_str()] {
        assert!(SessionName::parse(ok).is_ok(), "{ok}");
    }
    for bad in [
        "",
        "-a",
        "a b",
        "a:b",
        "a#b",
        "a'b",
        "a\"b",
        "a;b",
        "a\nb",
        "a$b",
        "é",
        "a\u{202e}b",
        "x".repeat(65).as_str(),
    ] {
        assert!(SessionName::parse(bad).is_err(), "{bad:?}");
    }
    // Every other single byte is refused, so no quoting is ever needed.
    for byte in 0u8..=255 {
        let text = String::from_utf8_lossy(&[b'a', byte]).into_owned();
        let allowed = byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-');
        assert_eq!(SessionName::parse(&text).is_ok(), allowed, "byte {byte:#x}");
    }
}

#[test]
fn a_probe_reads_the_one_shape_the_command_prints() {
    let probe = read_probe(&id("$3"), Some(0), GOOD).unwrap();
    assert_eq!(probe.instance, RuntimeInstance::tmux(4242, 1_700_000_000));
    assert_eq!(probe.created, 1_700_000_005);
    assert_eq!(probe.version, TmuxVersion::parse("3.4"));
    assert_eq!(probe.window_panes, vec![1, 2]);
    assert_eq!(render(&probe, "3.4", &["@1", "@2"]), GOOD);
}

#[test]
fn only_the_documented_absences_read_as_gone_or_not_running() {
    let wanted = id("$9");
    let server = "P 4242 1700000000  \nV 3.4\ncan't find session: $9\n";
    assert_eq!(
        read_probe(&wanted, Some(1), server),
        Err(ProbeError::Gone(Some(RuntimeInstance::tmux(
            4242,
            1_700_000_000
        ))))
    );
    assert_eq!(
        read_probe(&wanted, Some(1), "can't find session: $9\n"),
        Err(ProbeError::Gone(None))
    );
    for text in [
        "no server running on /tmp/tmux-1000/default\n",
        "error connecting to /tmp/tmux-1000/default (No such file or directory)\n",
    ] {
        assert_eq!(
            read_probe(&wanted, Some(1), text),
            Err(ProbeError::NotRunning),
            "{text}"
        );
    }
    assert_eq!(
        read_probe(&wanted, Some(127), "sh: tmux: not found\n"),
        Err(ProbeError::NotInstalled)
    );
    // Lookalikes, other sockets, other sessions, extra text, other codes.
    for (code, text) in [
        (1, "no server running on /tmp/tmux-1000/other\n"),
        (1, "no server running on relative/default\n"),
        (
            1,
            "error connecting to /tmp/x/default (Permission denied)\n",
        ),
        (1, "can't find session: $8\n"),
        (1, "can't find session: $9\nand more\n"),
        (1, "can't find session: $9 \n"),
        (1, ""),
        (1, "P 4242 1700000000  \nV 3.4\ncan't find session: $8\n"),
        (1, "P 4242 1700000000 $9 5\nV 3.4\ncan't find session: $9\n"),
        (2, "can't find session: $9\n"),
        (0, "can't find session: $9\n"),
        (126, "no server running on /tmp/tmux-1000/default\n"),
    ] {
        assert_eq!(
            read_probe(&wanted, Some(code), text),
            Err(ProbeError::Unreadable),
            "{code} {text:?}"
        );
    }
    assert_eq!(
        read_probe(&wanted, None, "no server running on /tmp/t/default\n"),
        Err(ProbeError::Unreadable)
    );
}

#[test]
fn a_probe_accepts_nothing_but_its_own_canonical_text() {
    // Mutate the good reply in every single-line and single-byte way. A
    // reply that still reads must be the canonical text of what it gave.
    let wanted = id("$3");
    let lines: Vec<&str> = GOOD.split_inclusive('\n').collect();
    let mut mutants: Vec<String> = Vec::new();
    for i in 0..lines.len() {
        let mut gone = lines.clone();
        gone.remove(i);
        mutants.push(gone.concat());
        let mut twice = lines.clone();
        twice.insert(i, lines[i]);
        mutants.push(twice.concat());
        for j in 0..lines.len() {
            let mut swapped = lines.clone();
            swapped.swap(i, j);
            mutants.push(swapped.concat());
        }
    }
    for i in 0..GOOD.len() {
        let mut gone = GOOD.to_owned();
        gone.remove(i);
        mutants.push(gone);
        for c in ['0', '9', ' ', '$', '@', '\r', '\t', 'x', '-', '+'] {
            let mut changed = GOOD.to_owned();
            changed.replace_range(i..=i, &c.to_string());
            mutants.push(changed);
        }
    }
    let mut accepted = 0;
    for text in &mutants {
        if let Ok(probe) = read_probe(&wanted, Some(0), text) {
            accepted += 1;
            let version = text.lines().nth(1).unwrap().strip_prefix("V ").unwrap();
            let ids: Vec<&str> = text
                .lines()
                .skip(2)
                .map(|l| l.split(' ').nth(1).unwrap())
                .collect();
            assert_eq!(&render(&probe, version, &ids), text, "{text:?}");
        }
    }
    // The unchanged text and the swaps that cannot matter still read.
    assert!(accepted >= 1);
}

#[test]
fn a_reply_for_another_session_or_with_crowded_windows_is_refused() {
    let wanted = id("$3");
    for text in [
        "P 4242 1700000000 $4 1700000005\nV 3.4\nW @1 1\n",
        "P 4242 1700000000 $3 1700000005\nV 3.4\n",
        "P 4242 1700000000 $3 1700000005\nV 3.4\nW @1 0\n",
        "P 4242 1700000000 $3 1700000005\nV 3.4\nW @1 1\nW @1 1\n",
        "P 04242 1700000000 $3 1700000005\nV 3.4\nW @1 1\n",
        "P 4242 1700000000 $03 1700000005\nV 3.4\nW @1 1\n",
        "P 4242 1700000000 $3 1700000005 x\nV 3.4\nW @1 1\n",
        "P 4242 1700000000 $3 1700000005\nV \nW @1 1\n",
        "P 4242 1700000000 $3 1700000005\nV 3.4\x1b[0m\nW @1 1\n",
        "P 4242 1700000000 $3 1700000005\nV 3.4\nW @1 1\nextra\n",
        "P 4242 1700000000 $3 1700000005\nV 3.4\nW @1 x\n",
        "P 99999999999 1700000000 $3 1700000005\nV 3.4\nW @1 1\n",
        "",
    ] {
        assert_eq!(
            read_probe(&wanted, Some(0), text),
            Err(ProbeError::Unreadable),
            "{text:?}"
        );
    }
    let mut many = String::from("P 1 2 $3 4\nV 3.4\n");
    for n in 0..=MAX_PROBE_WINDOWS {
        writeln!(many, "W @{n} 1").unwrap();
    }
    assert_eq!(
        read_probe(&wanted, Some(0), &many),
        Err(ProbeError::Unreadable)
    );
    many.truncate(many.rfind("W @").unwrap());
    assert!(
        read_probe(&wanted, Some(0), &many).is_ok(),
        "the bound is inclusive"
    );
}

#[test]
fn judge_matches_an_independent_model_over_every_combination() {
    let stored = RuntimeInstance::tmux(10, 20);
    let others = [
        RuntimeInstance::tmux(11, 20),
        RuntimeInstance::tmux(10, 21),
        RuntimeInstance::tmux(10, 20),
    ];
    for answering in &others {
        for created in [1_u64, 2] {
            for witness in [None, Some(1), Some(2), Some(3)] {
                let probe = Probe {
                    instance: answering.clone(),
                    id: id("$1"),
                    created,
                    version: None,
                    window_panes: vec![1],
                };
                // Model: the server first, then the witness when there is one.
                let same_server = answering.as_str() == stored.as_str();
                let expected = if same_server {
                    match witness {
                        Some(w) if w != created => SessionVerdict::WitnessChanged,
                        _ => SessionVerdict::Match,
                    }
                } else {
                    SessionVerdict::InstanceChanged
                };
                assert_eq!(judge(&stored, witness, &probe), expected);
            }
        }
    }
}

#[test]
fn the_attach_path_matches_an_independent_model_over_every_input() {
    let versions = [
        None,
        TmuxVersion::parse("2.9"),
        TmuxVersion::parse("3.1c"),
        TmuxVersion::parse("3.2"),
        TmuxVersion::parse("3.4"),
        TmuxVersion::parse("4.0"),
        TmuxVersion::parse("next-3.6"),
        TmuxVersion::parse("openbsd-7.4"),
    ];
    // Every window list of 0 to 3 windows, each with 0 to 3 panes.
    let mut lists: Vec<Vec<u32>> = vec![vec![]];
    for len in 1..=3 {
        let count = 4_usize.pow(len);
        for n in 0..count {
            lists.push(
                (0..len)
                    .map(|k| u32::try_from((n / 4_usize.pow(k)) % 4).unwrap())
                    .collect(),
            );
        }
    }
    for version in versions {
        for utf8 in [false, true] {
            for panes in &lists {
                let model_version = match version {
                    None => false,
                    Some(v) => (v.major, v.minor) >= (3, 2),
                };
                let mut model_panes = !panes.is_empty();
                for p in panes {
                    if *p != 1 {
                        model_panes = false;
                    }
                }
                let expected = if model_version && utf8 && model_panes {
                    AttachPath::Control
                } else {
                    AttachPath::Pty
                };
                assert_eq!(
                    choose_path(version, utf8, panes),
                    expected,
                    "{version:?} {utf8} {panes:?}"
                );
            }
        }
    }
}

#[test]
fn windows_lay_out_as_one_pane_panes_or_a_bar() {
    let table = [
        (0, WindowLayout::Single),
        (1, WindowLayout::Single),
        (2, WindowLayout::Panes),
        (4, WindowLayout::Panes),
        (5, WindowLayout::Bar),
        (6, WindowLayout::Bar),
        (1000, WindowLayout::Bar),
    ];
    for (n, layout) in table {
        assert_eq!(window_layout(n), layout, "{n}");
    }
}

#[test]
fn a_guarded_command_is_read_from_the_one_reply_each_outcome_prints() {
    let socket = "no server running on /tmp/tmux-1000/default\n";
    assert_eq!(read_action(Some(0), ""), Acted::Done);
    assert_eq!(read_action(Some(0), "MISMATCH\n"), Acted::Mismatch);
    assert_eq!(read_action(Some(1), socket), Acted::NoServer);
    // Everything else is unclear, and an unclear end is never repeated.
    for (code, text) in [
        (Some(0), "MISMATCH"),
        (Some(0), "MISMATCH\n\n"),
        (Some(0), "mismatch\n"),
        (Some(0), "MISMATCH\nMISMATCH\n"),
        (Some(0), "x\n"),
        (Some(0), "\n"),
        (Some(1), ""),
        (Some(1), "MISMATCH\n"),
        (Some(1), "no server running on /tmp/tmux-1000/other\n"),
        (Some(1), "no server running on /tmp/tmux-1000/default"),
        (Some(1), "no server running on /tmp/tmux-1000/default\nx\n"),
        (Some(2), ""),
        (Some(255), "MISMATCH\n"),
        (None, ""),
        (None, "MISMATCH\n"),
    ] {
        assert_eq!(read_action(code, text), Acted::Unclear, "{code:?} {text:?}");
    }
}

#[test]
fn a_created_session_is_read_from_exactly_one_line() {
    let name = SessionName::parse("work").unwrap();
    let (instance, id, created) =
        read_created(&name, Some(0), "P 4242 1700000000 $7 1700000009\n").unwrap();
    assert_eq!(instance, RuntimeInstance::tmux(4242, 1_700_000_000));
    assert_eq!(id.as_str(), "$7");
    assert_eq!(created, 1_700_000_009);
    assert_eq!(
        read_created(&name, Some(1), "duplicate session: work\n"),
        Err(CreateError::Duplicate)
    );
    for (code, text) in [
        (Some(0), ""),
        (Some(0), "P 4242 1700000000 $7 1700000009"),
        (Some(0), "P 4242 1700000000 $7 1700000009\nP 1 2 $3 4\n"),
        (Some(0), "4242 1700000000 $7 1700000009\n"),
        (Some(0), "P 4242 1700000000  \n"),
        (Some(0), "P 4242 1700000000 $07 1700000009\n"),
        (Some(1), "duplicate session: other\n"),
        (Some(1), "duplicate session: work\nmore\n"),
        (Some(1), "duplicate session: work"),
        (Some(0), "duplicate session: work\n"),
        (Some(2), "duplicate session: work\n"),
        (None, "P 4242 1700000000 $7 1700000009\n"),
        (Some(1), "P 4242 1700000000 $7 1700000009\n"),
    ] {
        assert_eq!(
            read_created(&name, code, text),
            Err(CreateError::Refused),
            "{code:?} {text:?}"
        );
    }
}

#[test]
fn a_created_session_with_its_pane_is_read_from_one_line_and_nothing_else() {
    let name = SessionName::parse("work").unwrap();
    let (instance, id, created, pane) =
        read_created_with_pane(&name, Some(0), "P 4242 1700000000 $7 1700000009 %12 3301\n")
            .unwrap();
    assert_eq!(instance, RuntimeInstance::tmux(4242, 1_700_000_000));
    assert_eq!((id.as_str(), created), ("$7", 1_700_000_009));
    assert_eq!(
        pane,
        LaunchPane {
            id: PaneId(12),
            pid: 3301
        }
    );
    assert_eq!(
        read_created_with_pane(&name, Some(1), "duplicate session: work\n"),
        Err(CreateError::Duplicate)
    );
    for (code, text) in [
        (Some(0), "P 4242 1700000000 $7 1700000009\n"),
        // The pane without its pid.
        (Some(0), "P 4242 1700000000 $7 1700000009 %12\n"),
        (Some(0), "P 4242 1700000000 $7 1700000009 12 3301\n"),
        (Some(0), "P 4242 1700000000 $7 1700000009 % 3301\n"),
        (Some(0), "P 4242 1700000000 $7 1700000009 %012 3301\n"),
        (Some(0), "P 4242 1700000000 $7 1700000009 %-1 3301\n"),
        (Some(0), "P 4242 1700000000 $7 1700000009 %1 %2 3301\n"),
        (Some(0), "P 4242 1700000000 $7 1700000009 %12 0\n"),
        (Some(0), "P 4242 1700000000 $7 1700000009 %12 03301\n"),
        (Some(0), "P 4242 1700000000 $7 1700000009 %12 -5\n"),
        (Some(0), "P 4242 1700000000 $7 1700000009 %12 x\n"),
        (Some(0), "P 4242 1700000000 $7 1700000009 %12 3301"),
        (
            Some(0),
            "P 4242 1700000000 $7 1700000009 %12 3301\nP 1 2 $3 4 %5 6\n",
        ),
        (Some(1), "P 4242 1700000000 $7 1700000009 %12 3301\n"),
        (None, "P 4242 1700000000 $7 1700000009 %12 3301\n"),
    ] {
        assert_eq!(
            read_created_with_pane(&name, code, text),
            Err(CreateError::Refused),
            "{code:?} {text:?}"
        );
    }
}

#[test]
fn a_tmux_session_id_is_a_dollar_and_a_canonical_decimal() {
    for ok in ["$0", "$7", "$12345", "$18446744073709551615"] {
        assert_eq!(tmux_session_id(ok).unwrap().as_str(), ok);
    }
    for bad in [
        "",
        "$",
        "0",
        "work",
        "t7",
        "$01",
        "$00",
        "$+1",
        "$-1",
        "$1 ",
        " $1",
        "$1\n",
        "$1a",
        "$٣",
        "$18446744073709551616",
        "@1",
        "%1",
    ] {
        assert!(tmux_session_id(bad).is_none(), "{bad:?}");
    }
}

const NO_SERVER: &str = "no server running on /tmp/tmux-1000/default\n";
const TOKEN: &str = "0123456789abcdef0123456789abcdef";

#[test]
fn a_session_is_found_by_its_token_whatever_its_name_and_only_in_a_reply_that_reads() {
    let listing = format!(
        "S 4242 1700000000 $0 1700000001 \nS 4242 1700000000 $3 1700000005 {TOKEN}\nS 4242 1700000000 $4 1700000006 other\n"
    );
    assert_eq!(
        read_by_token(TOKEN, Some(0), &listing).unwrap(),
        Some((
            RuntimeInstance::tmux(4242, 1_700_000_000),
            id("$3"),
            1_700_000_005
        ))
    );
    // Absent: a server that answers without the token, and no server at all.
    assert_eq!(
        read_by_token("f".repeat(32).as_str(), Some(0), &listing).unwrap(),
        None
    );
    assert_eq!(read_by_token(TOKEN, Some(1), NO_SERVER).unwrap(), None);
    // A value with spaces on another session cannot pose as the token or move a field.
    let spaced = format!("S 1 2 $0 3 {TOKEN} extra\nS 1 2 $1 3 {TOKEN}\n");
    assert_eq!(
        read_by_token(TOKEN, Some(0), &spaced).unwrap().unwrap().1,
        id("$1")
    );
    // Two sessions with the token are not told apart.
    let twice = format!("S 1 2 $0 3 {TOKEN}\nS 1 2 $1 3 {TOKEN}\n");
    assert_eq!(
        read_by_token(TOKEN, Some(0), &twice),
        Err(ProbeError::Unreadable)
    );
    // Anything else is never "absent".
    for (code, text) in [
        (Some(0), "S 4242 1700000000 $0 1700000001 a\nsurprise\n"),
        (Some(0), "S 4242 1700000000 $0 1700000001 "),
        (Some(0), "S 4242 1700000000 0 1700000001 x\n"),
        (Some(0), "S 04242 1700000000 $0 1700000001 x\n"),
        (Some(0), "S 4242 1700000000 $0\n"),
        (Some(0), ""),
        (Some(1), "server exited unexpectedly\n"),
        (Some(1), "no server running on /tmp/x\n"),
        (Some(1), "no server running on /tmp/tmux-1/default\nextra\n"),
        (Some(2), NO_SERVER),
        (None, NO_SERVER),
    ] {
        assert_eq!(
            read_by_token(TOKEN, code, text),
            Err(ProbeError::Unreadable),
            "{code:?} {text:?}"
        );
    }
    assert_eq!(
        read_by_token(TOKEN, Some(127), "sh: tmux: not found\n"),
        Err(ProbeError::NotInstalled)
    );
}

// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;
use crate::agent_status::HostTime;

fn status(state: StatusState) -> OscSignal {
    OscSignal::Status(StatusReport {
        state,
        app: None,
        id: None,
    })
}

fn report(pairs: &str) -> Option<OscSignal> {
    parse_osc(format!("7501;{pairs}").as_bytes())
}

fn scan(bytes: &[u8]) -> Vec<OscSignal> {
    OscScanner::new().feed(bytes)
}

#[test]
fn osc_7501_states_and_kinds_parse() {
    let states = [
        ("idle", StatusState::Idle),
        ("working", StatusState::Working),
        ("done", StatusState::Done),
        ("blocked", StatusState::Blocked(None)),
        ("error", StatusState::Error),
        ("clear", StatusState::Clear),
    ];
    for (text, state) in states {
        assert_eq!(
            report(&format!("state={text}")),
            Some(status(state)),
            "{text}"
        );
    }
    let kinds = [
        ("permission", InputKind::Permission),
        ("question", InputKind::Question),
        ("auth", InputKind::SignIn),
    ];
    for (text, kind) in kinds {
        assert_eq!(
            report(&format!("state=blocked:kind={text}")),
            Some(status(StatusState::Blocked(Some(kind)))),
            "{text}"
        );
    }
}

#[test]
fn a_kind_counts_only_with_blocked_and_only_when_known() {
    assert_eq!(
        report("state=working:kind=permission"),
        Some(status(StatusState::Working))
    );
    assert_eq!(
        report("state=blocked:kind=sudo"),
        Some(status(StatusState::Blocked(None)))
    );
    assert_eq!(
        report("kind=question:state=blocked"),
        Some(status(StatusState::Blocked(Some(InputKind::Question))))
    );
}

#[test]
fn pairs_follow_the_protocol() {
    // Whitespace around keys and values is removed.
    assert_eq!(
        report(" state = blocked : kind = auth "),
        Some(status(StatusState::Blocked(Some(InputKind::SignIn))))
    );
    // The last of a repeated key wins.
    assert_eq!(
        report("state=working:state=idle"),
        Some(status(StatusState::Idle))
    );
    // Unknown keys, a malformed pair and a known key with a bad value are
    // skipped; the rest applies.
    assert_eq!(
        report("future=1:junk:Upper=x:state=done:progress=50:kind=a b"),
        Some(status(StatusState::Done))
    );
    assert_eq!(
        report("state=done:state=bad value"),
        Some(status(StatusState::Done))
    );
    // app and id are kept; an app outside its set is none.
    assert_eq!(
        report("state=working:app=claude-code:id=main/sub_1"),
        Some(OscSignal::Status(StatusReport {
            state: StatusState::Working,
            app: Some("claude-code".to_owned()),
            id: Some("main/sub_1".to_owned()),
        }))
    );
    assert_eq!(
        report(&format!("state=idle:app={}", "a".repeat(33))),
        Some(status(StatusState::Idle))
    );
    assert_eq!(
        report("state=idle:app=a,b"),
        Some(status(StatusState::Idle))
    );
    // An empty id is the root record.
    assert_eq!(report("state=clear:id="), Some(status(StatusState::Clear)));
    // title and msg are base64 of UTF-8, padded or not, and are dropped.
    assert_eq!(
        report("state=blocked:title=SGk=:msg=Q2FuIEkgcnVuIGxzPw"),
        Some(status(StatusState::Blocked(None)))
    );
}

#[test]
fn malformed_osc_7501_parses_to_nothing() {
    let cases = [
        "",
        "kind=permission",
        "state",
        "state=",
        "state=Idle",
        "state=IDLE",
        "state=paused",
        "state=idle!",
        "?",
        "?:states=idle,working",
        // A key over 16 bytes discards the report.
        "state=idle:abcdefghijklmnopq=1",
        // An id over its bounds or with a bad byte.
        &format!("state=idle:id={}", "a".repeat(129)),
        &format!("state=idle:id={}", ["a"; 9].join("/")),
        &format!("state=idle:id={}", "a".repeat(33)),
        "state=idle:id=a b",
        "state=idle:id=a;b",
        // title and msg that are not base64, too long, or hold a control.
        "state=idle:msg=@@@",
        "state=idle:msg=S",
        &format!("state=idle:title={}", "A".repeat(260)),
        // "a\nb" in base64.
        "state=idle:msg=YQpi",
        // Invalid UTF-8 (0xff) in base64.
        "state=idle:title=/w==",
    ];
    for case in cases {
        assert_eq!(report(case), None, "{case:?}");
    }
    // Other command numbers and shapes.
    for payload in [
        &b"7501"[..],
        b"07501;state=idle",
        b"75010;state=idle",
        b" 7501;state=idle",
        b"0;title",
        b"52;c;aGk=",
    ] {
        assert_eq!(parse_osc(payload), None, "{payload:?}");
    }
    let oversize = format!("7501;state=idle:x={}", "a".repeat(MAX_OSC_PAYLOAD));
    assert_eq!(parse_osc(oversize.as_bytes()), None);
}

#[test]
fn id_bounds_are_inclusive() {
    let longest_segments = vec!["a".repeat(32); 4].join("/");
    assert_eq!(longest_segments.len(), 131);
    assert_eq!(report(&format!("state=idle:id={longest_segments}")), None);
    let fits = format!("{}/{}/{}/a", "a".repeat(32), "a".repeat(32), "a".repeat(32));
    assert_eq!(fits.len(), 100);
    assert!(report(&format!("state=idle:id={fits}")).is_some());
    let eight = ["a"; 8].join("/");
    assert!(report(&format!("state=idle:id={eight}")).is_some());
}

#[test]
fn notifications_are_osc_9_and_osc_777_notify_only() {
    assert_eq!(
        parse_osc(b"9;Approve the edit?"),
        Some(OscSignal::Notification(Notifier::Osc9))
    );
    assert_eq!(
        parse_osc(b"9;"),
        Some(OscSignal::Notification(Notifier::Osc9))
    );
    assert_eq!(
        parse_osc(b"9;4 files changed"),
        Some(OscSignal::Notification(Notifier::Osc9))
    );
    // ConEmu commands: progress, working folder.
    assert_eq!(parse_osc(b"9;4;1;50"), None);
    assert_eq!(parse_osc(b"9;9;/home/ops"), None);
    assert_eq!(parse_osc(b"9;4"), None);
    assert_eq!(parse_osc(b"9"), None);

    assert_eq!(
        parse_osc(b"777;notify;Codex;Approval needed"),
        Some(OscSignal::Notification(Notifier::Osc777))
    );
    assert_eq!(
        parse_osc(b"777;notify"),
        Some(OscSignal::Notification(Notifier::Osc777))
    );
    assert_eq!(parse_osc(b"777;preexec"), None);
    assert_eq!(parse_osc(b"777;notifyx;a;b"), None);
}

#[test]
fn both_terminators_end_an_osc() {
    let expected = vec![status(StatusState::Working)];
    assert_eq!(scan(b"\x1b]7501;state=working\x07"), expected);
    assert_eq!(scan(b"\x1b]7501;state=working\x1b\\"), expected);
    // The BEL that ends an OSC is not a bell.
    assert!(!scan(b"\x1b]0;title\x07").contains(&OscSignal::Bell));
}

#[test]
fn a_bell_in_text_is_weak_evidence_and_runs_count_once() {
    assert_eq!(scan(b"done\x07"), vec![OscSignal::Bell]);
    assert_eq!(scan(b"\x07\x07\x07"), vec![OscSignal::Bell]);
    assert_eq!(
        scan(b"\x07\x1b]9;hi\x07\x07"),
        vec![
            OscSignal::Bell,
            OscSignal::Notification(Notifier::Osc9),
            OscSignal::Bell,
        ]
    );
    // A BEL inside CSI parameters runs, as in a terminal.
    assert_eq!(scan(b"\x1b[1\x07m"), vec![OscSignal::Bell]);
    assert_eq!(
        OscSignal::Bell.evidence(Stamp {
            seq: 1,
            at: HostTime(0)
        }),
        Some(Evidence::Weak(Stamp {
            seq: 1,
            at: HostTime(0)
        }))
    );
}

#[test]
fn a_sequence_split_at_any_byte_parses_once() {
    let stream: &[u8] =
        b"ab\x1b]7501;state=blocked:kind=permission:app=codex\x1b\\cd\x1b]9;hey\x07ef";
    let whole = scan(stream);
    assert_eq!(whole.len(), 2);
    for cut in 0..=stream.len() {
        let mut scanner = OscScanner::new();
        let mut found = scanner.feed(&stream[..cut]);
        found.extend(scanner.feed(&stream[cut..]));
        assert_eq!(found, whole, "cut at {cut}");
    }
    // One byte at a time.
    let mut scanner = OscScanner::new();
    let found: Vec<_> = stream
        .iter()
        .flat_map(|byte| scanner.feed(std::slice::from_ref(byte)))
        .collect();
    assert_eq!(found, whole);
}

#[test]
fn random_chunking_finds_the_same_signals() {
    let pieces: [&[u8]; 9] = [
        b"plain text ",
        b"\x07",
        b"\x1b]7501;state=working\x07",
        b"\x1b]7501;state=done\x1b\\",
        b"\x1b]9;note\x1b\\",
        b"\x1b[31mred\x1b[0m",
        b"\x1bP1$r\x07q\x1b\\",
        b"\x1b]7501;state=idle\x1b]7501;state=error\x07",
        b"\x1b]777;notify;t;b\x07",
    ];
    let mut seed = 0x0dd5_eed5_u64;
    let mut next = |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        usize::try_from(seed % n as u64).unwrap_or(0)
    };
    for _ in 0..1_000 {
        let mut stream = Vec::new();
        for _ in 0..next(12) {
            stream.extend_from_slice(pieces[next(pieces.len())]);
        }
        let whole = scan(&stream);
        let mut scanner = OscScanner::new();
        let mut found = Vec::new();
        let mut at = 0;
        while at < stream.len() {
            let end = (at + 1 + next(16)).min(stream.len());
            found.extend(scanner.feed(&stream[at..end]));
            at = end;
        }
        // A run of bells split across chunks counts once per chunk.
        found.dedup_by(|a, b| *a == OscSignal::Bell && *b == OscSignal::Bell);
        assert_eq!(found, whole, "{stream:?}");
    }
}

#[test]
fn an_oversize_payload_is_dropped_whole_and_the_stream_goes_on() {
    let fits = format!(
        "7501;state=idle:x={}",
        "a".repeat(MAX_OSC_PAYLOAD - "7501;state=idle:x=".len())
    );
    assert_eq!(fits.len(), MAX_OSC_PAYLOAD);
    // Revision 0.4 bounds the whole sequence, introducer and ST included.
    let whole = format!("\x1b]{fits}\x1b\\");
    assert_eq!(whole.len(), 4096);
    for sequence in [whole, format!("\x1b]{fits}\x07")] {
        assert_eq!(scan(sequence.as_bytes()), vec![status(StatusState::Idle)]);
    }
    assert_eq!(parse_osc(fits.as_bytes()), Some(status(StatusState::Idle)));
    assert_eq!(parse_osc(format!("{fits}a").as_bytes()), None);

    let over = format!("{fits}a");
    for terminator in ["\x07", "\x1b\\"] {
        let stream = format!("\x1b]{over}{terminator}\x07\x1b]7501;state=done\x07");
        // The BEL after the dropped OSC is a bell; the BEL or ST that ended
        // the dropped OSC is not.
        assert_eq!(
            scan(stream.as_bytes()),
            vec![OscSignal::Bell, status(StatusState::Done)],
            "{terminator:?}"
        );
        // Split inside the oversize payload, the scanner holds no more than
        // the cap.
        let mut scanner = OscScanner::new();
        let bytes = stream.as_bytes();
        let mut found = Vec::new();
        for chunk in bytes.chunks(1000) {
            found.extend(scanner.feed(chunk));
            assert!(scanner.payload.capacity() <= MAX_OSC_PAYLOAD);
        }
        assert_eq!(found, vec![OscSignal::Bell, status(StatusState::Done)]);
    }
}

#[test]
fn an_unterminated_osc_is_dropped_by_the_next_escape() {
    // A missing terminator: the next ESC ] abandons the first OSC.
    assert_eq!(
        scan(b"\x1b]7501;state=working\x1b]7501;state=idle\x07"),
        vec![status(StatusState::Idle)]
    );
    // Any other escape abandons it as well.
    assert_eq!(
        scan(b"\x1b]7501;state=working\x1b[0m\x07"),
        vec![OscSignal::Bell]
    );
    // CAN and SUB abandon it.
    assert_eq!(
        scan(b"\x1b]7501;state=working\x18\x07"),
        vec![OscSignal::Bell]
    );
    assert_eq!(scan(b"\x1b]7501;state=working\x1a"), vec![]);
    // With no terminator at all, nothing is reported.
    let mut scanner = OscScanner::new();
    assert_eq!(scanner.feed(b"\x1b]7501;state=working"), vec![]);
    assert_eq!(scanner.feed(b" more text"), vec![]);
    // An ESC that ends a chunk inside an OSC is carried over.
    let mut scanner = OscScanner::new();
    assert_eq!(scanner.feed(b"\x1b]7501;state=done\x1b"), vec![]);
    assert_eq!(scanner.feed(b"\\"), vec![status(StatusState::Done)]);
}

#[test]
fn string_sequences_hide_their_content() {
    // A BEL inside DCS, SOS, PM or APC is not a bell.
    for intro in *b"PX^_" {
        let stream = [b"\x1b".as_slice(), &[intro], b"data\x07more\x1b\\"].concat();
        assert_eq!(scan(&stream), vec![], "{intro}");
    }
    // A DCS left open is abandoned by the next escape sequence.
    assert_eq!(
        scan(b"\x1bPq#0\x1b]7501;state=working\x07"),
        vec![status(StatusState::Working)]
    );
    // tmux's passthrough wrapper reaches the client unwrapped. Were it not,
    // the doubled ESC abandons the DCS and the OSC inside is read, as a VT
    // parser reads it.
    assert_eq!(
        scan(b"\x1bPtmux;\x1b\x1b]7501;state=idle\x07\x1b\\"),
        vec![status(StatusState::Idle)]
    );
}

#[test]
fn eight_bit_controls_are_text() {
    // 0x9d and 0x9c are C1 OSC and ST, and UTF-8 continuation bytes.
    assert_eq!(scan(b"\x9d7501;state=idle\x9c"), vec![]);
    // "Ŝ" is C5 9C: inside an OSC 9 it does not end the sequence.
    assert_eq!(
        scan("\x1b]9;Ŝ build ok\x07".as_bytes()),
        vec![OscSignal::Notification(Notifier::Osc9)]
    );
}

#[test]
fn a_status_signal_is_osc_7501_evidence() {
    let stamp = Stamp {
        seq: 3,
        at: HostTime(9),
    };
    let signal = status(StatusState::Blocked(Some(InputKind::Permission)));
    assert_eq!(
        signal.evidence(stamp),
        Some(Evidence::Osc7501(
            stamp,
            StatusState::Blocked(Some(InputKind::Permission))
        ))
    );
    assert_eq!(
        OscSignal::Notification(Notifier::Osc777).evidence(stamp),
        Some(Evidence::Weak(stamp))
    );
    // An empty `id` is the root record.
    let root = report("state=done:id=").and_then(|signal| signal.evidence(stamp));
    assert_eq!(root, Some(Evidence::Osc7501(stamp, StatusState::Done)));
}

#[test]
fn a_child_record_report_is_no_evidence_of_the_agent_status() {
    let stamp = Stamp {
        seq: 1,
        at: HostTime(0),
    };
    for state in [
        "working",
        "blocked:kind=permission",
        "done",
        "error",
        "clear",
    ] {
        for id in ["worker", "build/test"] {
            let signal = report(&format!("state={state}:id={id}"));
            assert!(signal.is_some(), "{state} {id}");
            assert_eq!(signal.and_then(|s| s.evidence(stamp)), None, "{state} {id}");
        }
    }
}

#[test]
fn a_child_done_or_clear_leaves_the_agent_turn_alone() {
    use crate::agent_status::{Activity, AgentState};
    let feed = |state: AgentState, seq: u64, bytes: &str| {
        let stamp = Stamp {
            seq,
            at: HostTime(seq),
        };
        OscScanner::new()
            .feed(bytes.as_bytes())
            .iter()
            .filter_map(|signal| signal.evidence(stamp))
            .fold(state, AgentState::apply)
    };
    let working = feed(
        AgentState::discovered(HostTime(0)),
        1,
        "\x1b]7501;state=working\x1b\\",
    );
    let done = feed(working, 2, "\x1b]7501;state=done:id=worker\x1b\\");
    assert_eq!(done.activity(), Activity::Working);
    assert_eq!(done.result(), None);
    let cleared = feed(done, 3, "\x1b]7501;state=clear:id=worker\x1b\\");
    assert_eq!(cleared.activity(), Activity::Working);
    assert_eq!(cleared, working);
}

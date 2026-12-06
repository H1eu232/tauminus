// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The built-in rule sets against real screens.
//!
//! Each agent directory under `tests/fixtures` holds `stream.bin`, the bytes
//! the agent wrote to a 200 x 50 tmux pane in one session, and one
//! `<state>.screen` file per moment captured: the byte offset reached, the
//! pane title, and the rows tmux showed. Captured from Claude Code 2.1.334
//! and codex-cli 0.173.0; paths were rewritten to equal-length stand-ins.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tauminus_agents::pane::{PaneScreen, Sequence};
use tauminus_agents::rules::{MAX_ROWS, Verdict};
use tauminus_agents::{RuleBook, Screen, Tail};
use tauminus_app::ports::PaneSignal;
use tauminus_domain::agent_gate::{Refusal, check};
use tauminus_domain::agent_status::{
    Activity, AgentState, Evidence, HostTime, InputKind, ScreenReport,
};
use tauminus_domain::osc_status::StatusState;
use tauminus_domain::{HostRef, TerminalSize};

const PERMISSION: ScreenReport = ScreenReport::NeedsInput(Some(InputKind::Permission));

/// The state, the rule expected to match, and its activity.
const CLAUDE: [(&str, &str, ScreenReport); 8] = [
    ("start", "folder-trust", PERMISSION),
    ("idle", "prompt", ScreenReport::Idle),
    ("typed", "prompt", ScreenReport::Idle),
    ("working", "working", ScreenReport::Working),
    ("permission", "tool-permission", PERMISSION),
    ("denied", "prompt", ScreenReport::Idle),
    ("working2", "working", ScreenReport::Working),
    ("answered", "prompt", ScreenReport::Idle),
];

const CODEX: [(&str, &str, ScreenReport); 6] = [
    ("start", "shortcuts-hint", ScreenReport::Idle),
    ("typed", "composer", ScreenReport::Idle),
    ("working", "working", ScreenReport::Working),
    ("permission", "command-approval", PERMISSION),
    ("denied", "shortcuts-hint", ScreenReport::Idle),
    ("answered", "shortcuts-hint", ScreenReport::Idle),
];

struct Fixture {
    name: String,
    screen: Screen,
    /// The rows tmux showed.
    rows: Vec<String>,
    title: String,
}

fn dir(agent: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(agent)
}

fn load(agent: &str, state: &str) -> Fixture {
    let stream = std::fs::read(dir(agent).join("stream.bin")).unwrap();
    let file = std::fs::read_to_string(dir(agent).join(format!("{state}.screen"))).unwrap();
    let mut lines = file.lines();
    let offset: usize = lines
        .next()
        .and_then(|l| l.strip_prefix("offset: "))
        .unwrap()
        .parse()
        .unwrap();
    let title = lines
        .next()
        .and_then(|l| l.strip_prefix("title: "))
        .unwrap();
    assert_eq!(lines.next(), Some(""));
    let rows = lines.map(|l| l.trim_end().to_owned()).collect();
    let mut screen = Screen::new(TerminalSize::new(200, 50).unwrap());
    screen.feed(&stream[..offset]);
    Fixture {
        name: format!("{agent}/{state}"),
        screen,
        rows,
        title: title.to_owned(),
    }
}

fn fixtures() -> Vec<(Fixture, &'static str, &'static str, ScreenReport)> {
    let claude = CLAUDE
        .map(|(state, rule, report)| (load("claude-code", state), "claude-code", rule, report));
    let codex = CODEX.map(|(state, rule, report)| (load("codex", state), "codex", rule, report));
    claude.into_iter().chain(codex).collect()
}

#[test]
fn the_grid_shows_what_tmux_showed() {
    for (fixture, ..) in fixtures() {
        for row in 0..50 {
            // tmux prints a no-break space as a space in some rows only.
            let ours = fixture.screen.row_text(row).replace('\u{a0}', " ");
            let ours = ours.trim_end();
            let theirs = fixture
                .rows
                .get(row)
                .map_or(String::new(), |r| r.replace('\u{a0}', " "));
            let theirs = theirs.trim_end();
            assert_eq!(ours, theirs, "{} row {row}", fixture.name);
        }
        assert_eq!(fixture.screen.title(), fixture.title, "{}", fixture.name);
    }
}

#[test]
fn saved_screens_match_the_expected_rule_and_activity() {
    let book = RuleBook::built_in();
    let mut tail = Tail::default();
    for (fixture, agent, rule, report) in fixtures() {
        let (set, _) = book.rules_for(&HostRef::Local, agent).unwrap();
        fixture.screen.tail(MAX_ROWS, &mut tail);
        match set.evaluate(fixture.screen.title(), &tail) {
            Verdict::Matched(found) => {
                assert_eq!(
                    (found.name(), found.report()),
                    (rule, report),
                    "{}",
                    fixture.name
                );
            }
            other => panic!("{}: {other:?}", fixture.name),
        }
    }
}

#[test]
fn a_shell_screen_matches_no_built_in_rule() {
    let book = RuleBook::built_in();
    let mut screen = Screen::new(TerminalSize::new(200, 50).unwrap());
    screen.feed(b"\x1b]2;user@host: ~\x07$ ls\r\nCargo.toml  src\r\n$ echo 'Do you want to proceed?'\r\nDo you want to proceed?\r\n$ ");
    let mut tail = Tail::default();
    screen.tail(MAX_ROWS, &mut tail);
    for agent in ["claude-code", "codex"] {
        let (set, _) = book.rules_for(&HostRef::Local, agent).unwrap();
        let verdict = set.evaluate(screen.title(), &tail);
        assert!(matches!(verdict, Verdict::NoMatch), "{agent}: {verdict:?}");
    }
}

/// The rule that matches a 200 x 50 screen showing `text`, and its report.
fn verdict_on(agent: &str, text: &str) -> (String, ScreenReport) {
    let book = RuleBook::built_in();
    let (set, _) = book.rules_for(&HostRef::Local, agent).unwrap();
    let mut screen = Screen::new(TerminalSize::new(200, 50).unwrap());
    screen.feed(text.as_bytes());
    let mut tail = Tail::default();
    screen.tail(MAX_ROWS, &mut tail);
    match set.evaluate(screen.title(), &tail) {
        Verdict::Matched(rule) => (rule.name().to_owned(), rule.report()),
        other => panic!("{agent}: {other:?}"),
    }
}

#[test]
fn a_permission_dialog_quoted_above_the_idle_box_is_idle() {
    let line = "─".repeat(200);
    let claude = format!(
        "❯ what does the permission dialog look like?\r\n● It looks like this:\r\n  Do you want to proceed?\r\n  ❯ 1. Yes\r\n    2. No\r\n  Esc to cancel\r\n\r\n{line}\r\n❯\u{a0}\r\n{line}\r\n  ? for shortcuts"
    );
    assert_eq!(verdict_on("claude-code", &claude).1, ScreenReport::Idle);
    // The input box alone, with no hint under it.
    let boxed = format!(
        "  Do you want to proceed?\r\n  ❯ 1. Yes\r\n    2. No\r\n  Esc to cancel\r\n\r\n{line}\r\n❯\u{a0}draft\r\n{line}"
    );
    assert_eq!(
        verdict_on("claude-code", &boxed),
        ("prompt".to_owned(), ScreenReport::Idle)
    );
    let codex = "• The approval dialog reads:\r\n  Would you like to run the following command?\r\n  $ ls\r\n  Press enter to confirm or esc to cancel\r\n\r\n› \r\n\r\n  ? for shortcuts";
    assert_eq!(
        verdict_on("codex", codex),
        ("shortcuts-hint".to_owned(), ScreenReport::Idle)
    );
    // The composer with a draft hides the hint; its status line remains.
    let drafted = "  Would you like to run the following command?\r\n  $ ls\r\n  Press enter to confirm or esc to cancel\r\n\r\n› run it\r\n  model low · ~/work";
    assert_eq!(
        verdict_on("codex", drafted),
        ("composer".to_owned(), ScreenReport::Idle)
    );
}

/// Needs input rules matched while the session replays, in order, with
/// repeats folded and other screens as "-". Evaluated after every 256
/// bytes.
fn outcomes(agent: &str) -> Vec<String> {
    let book = RuleBook::built_in();
    let (set, _) = book.rules_for(&HostRef::Local, agent).unwrap();
    let stream = std::fs::read(dir(agent).join("stream.bin")).unwrap();
    let mut screen = Screen::new(TerminalSize::new(200, 50).unwrap());
    let mut tail = Tail::default();
    let mut seen: Vec<String> = Vec::new();
    for chunk in stream.chunks(256) {
        screen.feed(chunk);
        screen.tail(MAX_ROWS, &mut tail);
        let now = match set.evaluate(screen.title(), &tail) {
            Verdict::Matched(rule) if matches!(rule.report(), ScreenReport::NeedsInput(_)) => {
                rule.name()
            }
            _ => "-",
        };
        if seen.last().map_or(now != "-", |last| last != now) {
            seen.push(now.to_owned());
        }
    }
    seen
}

#[test]
fn a_replayed_session_needs_input_only_while_a_dialog_is_up() {
    // Each run of Needs input in the recorded sessions, with the gaps
    // between them as "-": the live dialogs still match, and nothing else
    // does. Codex puts "Action Required" in the title a moment before it
    // draws the dialog.
    assert_eq!(
        outcomes("claude-code"),
        ["folder-trust", "-", "tool-permission", "-"]
    );
    assert_eq!(
        outcomes("codex"),
        ["action-required-title", "command-approval", "-"]
    );
}

#[test]
fn a_permission_dialog_quoted_in_the_transcript_is_no_prompt() {
    // The dialog text scrolled up into the transcript, and the footer below
    // says the turn runs: the rule needs the choices and the footer right
    // under the question.
    let book = RuleBook::built_in();
    let (set, _) = book.rules_for(&HostRef::Local, "claude-code").unwrap();
    let mut screen = Screen::new(TerminalSize::new(200, 50).unwrap());
    screen.feed(
        "❯ what does \"Do you want to proceed?\" mean\r\n● It is the permission dialog.\r\n· Thinking…\r\n  ⏸ manual mode on · esc to interrupt\r\n"
            .as_bytes(),
    );
    let mut tail = Tail::default();
    screen.tail(MAX_ROWS, &mut tail);
    let Verdict::Matched(rule) = set.evaluate("", &tail) else {
        panic!("no match");
    };
    assert_eq!(rule.report(), ScreenReport::Working);
}

/// Spec: evaluation takes under 1 ms on the fixture screens. Covers reading
/// the last 24 rows and every rule of the agent's set.
#[test]
#[expect(clippy::print_stderr, reason = "a measure to read")]
fn evaluation_takes_under_a_millisecond() {
    const RUNS: u32 = 200;
    let book = RuleBook::built_in();
    let mut tail = Tail::default();
    let mut slowest = (Duration::ZERO, String::new());
    for (fixture, agent, ..) in fixtures() {
        let (set, _) = book.rules_for(&HostRef::Local, agent).unwrap();
        let started = Instant::now();
        for _ in 0..RUNS {
            fixture.screen.tail(MAX_ROWS, &mut tail);
            std::hint::black_box(set.evaluate(fixture.screen.title(), &tail));
        }
        let each = started.elapsed() / RUNS;
        if each > slowest.0 {
            slowest = (each, fixture.name.clone());
        }
    }
    // Debug builds run the regex engine about 20 times slower.
    let bound = Duration::from_millis(if cfg!(debug_assertions) { 20 } else { 1 });
    eprintln!("slowest evaluation: {:?} on {}", slowest.0, slowest.1);
    assert!(slowest.0 < bound, "{slowest:?}");
}

/// The byte offset a saved screen was captured at.
fn offset(agent: &str, state: &str) -> usize {
    let file = std::fs::read_to_string(dir(agent).join(format!("{state}.screen"))).unwrap();
    file.lines()
        .next()
        .and_then(|l| l.strip_prefix("offset: "))
        .unwrap()
        .parse()
        .unwrap()
}

/// Pins a known limit: after a gap the rules wait for a full redraw with
/// the cursor and every mode set, and both agents clear their whole screen
/// only when they start and exit, with no DECSTR or RIS. A
/// gap mid-session silences the screen rules for the rest of it, until the
/// consumer asks the program to redraw (issue #153).
#[test]
fn after_a_gap_mid_session_the_rules_stay_quiet() {
    let book = RuleBook::built_in();
    for (agent, before, after) in [
        ("claude-code", "idle", ["working", "permission", "answered"]),
        ("codex", "start", ["working", "permission", "answered"]),
    ] {
        let rules = book.rules_for(&HostRef::Local, agent).unwrap();
        let stream = std::fs::read(dir(agent).join("stream.bin")).unwrap();
        let size = TerminalSize::new(200, 50).unwrap();
        let mut pane = PaneScreen::new(size, agent, Arc::new(Sequence::new(1)));
        let mut out = Vec::new();
        let mut at = offset(agent, before);
        pane.feed(&stream[..at], HostTime(1), &mut out);
        let now = tokio::time::Instant::now();
        assert!(
            pane.evaluate(now, HostTime(1), Some(&rules)).is_some(),
            "{agent}"
        );
        pane.gap(size);
        for state in after {
            let to = offset(agent, state);
            pane.feed(&stream[at..to], HostTime(1), &mut out);
            at = to;
            let found = pane.evaluate(now, HostTime(1), Some(&rules));
            assert!(
                !matches!(
                    found,
                    Some(PaneSignal::Evidence {
                        evidence: Evidence::Screen(..),
                        ..
                    })
                ),
                "{agent}/{state}: {found:?}"
            );
        }
    }
}

/// Codex reports `done` and then `idle` as a turn ends. Read as one chunk,
/// the turn end still comes through, before the idle.
#[test]
fn the_codex_turn_end_survives_a_replay_read_as_one_chunk() {
    let stream = std::fs::read(dir("codex").join("stream.bin")).unwrap();
    let size = TerminalSize::new(200, 50).unwrap();
    let mut pane = PaneScreen::new(size, "codex", Arc::new(Sequence::new(1)));
    let mut out = Vec::new();
    pane.feed(&stream, HostTime(1), &mut out);
    let states: Vec<StatusState> = out
        .iter()
        .filter_map(|signal| match signal {
            PaneSignal::Evidence {
                evidence: Evidence::Osc7501(_, state),
                ..
            } => Some(*state),
            _ => None,
        })
        .collect();
    assert_eq!(states, [StatusState::Done, StatusState::Idle]);
}

/// Applies the evidence in `signals`, in order.
fn applied(state: AgentState, signals: &[PaneSignal]) -> AgentState {
    signals.iter().fold(state, |state, signal| match signal {
        PaneSignal::Evidence { evidence, .. } => state.apply(*evidence),
        PaneSignal::Gap => state,
    })
}

/// A program in the pane can print the OSC 7501 sequence that names the
/// agent (a file shown with `cat`, a command's output). Whatever it prints
/// while the agent's permission prompt is on screen leaves the status at
/// Needs input and the send gate closed (module rule 8 of `agent_status`,
/// ADR 0038).
#[test]
fn a_forged_osc_7501_report_cannot_open_the_gate_over_a_real_permission_prompt() {
    let book = RuleBook::built_in();
    for agent in ["claude-code", "codex"] {
        let rules = book.rules_for(&HostRef::Local, agent).unwrap();
        let stream = std::fs::read(dir(agent).join("stream.bin")).unwrap();
        let size = TerminalSize::new(200, 50).unwrap();
        let now = tokio::time::Instant::now();
        let to = offset(agent, "permission");
        for forged in ["idle", "working", "done", "error", "clear", "blocked"] {
            let mut pane = PaneScreen::new(size, agent, Arc::new(Sequence::new(1)));
            let mut out = Vec::new();
            pane.feed(&stream[..to], HostTime(1), &mut out);
            out.extend(pane.evaluate(now, HostTime(1), Some(&rules)));
            let mut state = applied(AgentState::launched(HostTime(0)), &out);
            assert_eq!(
                state.activity(),
                Activity::NeedsInput,
                "{agent}: the prompt is not read"
            );

            let sequence = format!("\x1b]7501;state={forged}:app={agent}\x1b\\");
            let mut out = Vec::new();
            pane.feed(sequence.as_bytes(), HostTime(2), &mut out);
            assert!(
                !out.is_empty() || forged == "blocked",
                "{agent}/{forged}: the report must reach the state to prove the rule"
            );
            state = applied(state, &out);
            assert_eq!(
                check(&state),
                Err(Refusal::NeedsInput),
                "{agent}/{forged}: {state:?}"
            );
        }
    }
}

/// The same report with no prompt on screen is trusted, as before.
#[test]
fn a_genuine_osc_7501_report_with_no_prompt_still_sets_the_status() {
    for agent in ["claude-code", "codex"] {
        let size = TerminalSize::new(200, 50).unwrap();
        let mut pane = PaneScreen::new(size, agent, Arc::new(Sequence::new(1)));
        let mut out = Vec::new();
        let sequence = format!("\x1b]7501;state=idle:app={agent}\x1b\\");
        pane.feed(sequence.as_bytes(), HostTime(2), &mut out);
        let state = applied(AgentState::launched(HostTime(0)), &out);
        assert_eq!(state.activity(), Activity::Idle, "{agent}");
        assert_eq!(check(&state), Ok(()), "{agent}");
    }
}

// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;

fn stamp(seq: u64) -> Stamp {
    Stamp {
        seq,
        at: HostTime(seq.saturating_mul(10)),
    }
}

fn hook(seq: u64, report: HookReport) -> Evidence {
    Evidence::Hook(stamp(seq), report)
}

fn osc(seq: u64, state: StatusState) -> Evidence {
    Evidence::Osc7501(stamp(seq), state)
}

fn screen(seq: u64, report: ScreenReport) -> Evidence {
    Evidence::Screen(stamp(seq), report)
}

fn weak(seq: u64) -> Evidence {
    Evidence::Weak(stamp(seq))
}

fn process(seq: u64, report: ProcessReport) -> Evidence {
    Evidence::Process(stamp(seq), report)
}

const CLEAN: ProcessReport = ProcessReport::Exited(ExitCause::Exited { code: 0 });
const CRASHED: ProcessReport = ProcessReport::Exited(ExitCause::Exited { code: 1 });

fn run(state: AgentState, trace: &[Evidence]) -> AgentState {
    trace
        .iter()
        .fold(state, |state, &evidence| apply(state, evidence))
}

fn start() -> AgentState {
    AgentState::discovered(HostTime(0))
}

/// The attack on the hook source: a line numbered near `u64::MAX` is dropped
/// and never stored, so the next real line is still the next number. The
/// bounds are the last number and 1024 more, and a launch's first line is 1024
/// at most. Other sources number their own reports and are not bounded.
#[test]
fn a_hook_number_past_the_helpers_counting_changes_nothing_and_is_never_stored() {
    let working = run(start(), &[hook(1, HookReport::Working)]);
    for seq in [u64::MAX, u64::MAX - 1, 1 + MAX_SEQ_JUMP + 1, 1 << 40] {
        assert_eq!(
            apply(working, hook(seq, HookReport::Idle)),
            working,
            "{seq}"
        );
    }
    // Nothing was stored: a real needs-input at number 2 lands.
    let asked = apply(
        apply(
            working,
            hook(u64::MAX, HookReport::TurnEnded(Outcome::Completed)),
        ),
        hook(2, HookReport::NeedsInput(Some(InputKind::Permission))),
    );
    assert_eq!(asked.activity(), Activity::NeedsInput);
    // The bound is inclusive at the last number and 1024.
    let edge = apply(working, hook(1 + MAX_SEQ_JUMP, HookReport::Idle));
    assert_eq!(edge.activity(), Activity::Idle);
    assert_eq!(
        apply(working, hook(1 + MAX_SEQ_JUMP + 1, HookReport::Idle)),
        working
    );
    // A launch's first line: 1024 is the helper's, 1025 is not.
    assert_eq!(
        apply(start(), hook(MAX_FIRST_SEQ, HookReport::Working)).activity(),
        Activity::Working
    );
    assert_eq!(
        apply(start(), hook(MAX_FIRST_SEQ + 1, HookReport::Working)),
        start()
    );
    assert_eq!(apply(start(), hook(u64::MAX, HookReport::Working)), start());
    // The sources that number their own reports are not bounded.
    assert_eq!(
        apply(start(), screen(u64::MAX, ScreenReport::Working)).activity(),
        Activity::Working
    );
}

/// What the list shows is what makes a report a change: the numbers of the last
/// reports and `confirmed_at` move with every accepted line and show nothing.
#[test]
fn a_report_that_moves_only_the_numbers_shows_nothing_new() {
    let working = run(start(), &[hook(1, HookReport::Working)]);
    let again = apply(working, hook(2, HookReport::Working));
    assert_ne!(again, working, "the numbers and the confirmation moved");
    assert!(!again.shows_differently(&working));
    assert!(!working.shows_differently(&again));
    for next in [
        apply(working, hook(2, HookReport::Idle)),
        working.mark_stale(),
        apply(
            working,
            hook(2, HookReport::NeedsInput(Some(InputKind::Permission))),
        ),
    ] {
        assert!(next.shows_differently(&working));
    }
}

/// After a verified break the next hook report is the new baseline, at any
/// number, once; the bound applies again from it. Without the break the same
/// jump is refused, and a report of another source does not take the baseline.
#[test]
fn after_a_verified_break_the_next_hook_report_is_the_baseline_once() {
    let working = run(
        start(),
        &[hook(1, HookReport::Working), hook(2, HookReport::Idle)],
    );
    let jump = 5001;
    // No break: refused.
    assert_eq!(apply(working, hook(jump, HookReport::Working)), working);
    // A break, then a screen report: the baseline is still pending.
    let resync = working.resync_hook();
    let screened = apply(resync, screen(1, ScreenReport::Working));
    let asked = apply(
        screened,
        hook(jump, HookReport::NeedsInput(Some(InputKind::Permission))),
    );
    assert_eq!(asked.activity(), Activity::NeedsInput);
    // Once: the bound applies from the new baseline.
    assert_eq!(
        apply(asked, hook(jump + MAX_SEQ_JUMP + 1, HookReport::Idle)),
        asked
    );
    assert_eq!(
        apply(asked, hook(jump + MAX_SEQ_JUMP, HookReport::Idle)).activity(),
        Activity::Idle
    );
    // A forged number right after the baseline moves nothing more than the bound.
    assert_eq!(apply(asked, hook(u64::MAX, HookReport::Idle)), asked);
    // A baseline may be lower than the old last number: the numbers restarted.
    let lower = apply(resync, hook(1, HookReport::Working));
    assert_eq!(lower.activity(), Activity::Working);
    assert_eq!(
        apply(lower, hook(2, HookReport::Idle)).activity(),
        Activity::Idle
    );
    // The break shows nothing by itself.
    assert!(!resync.shows_differently(&working));
}

#[test]
fn an_older_or_equal_sequence_from_the_same_source_changes_nothing() {
    let working = run(start(), &[hook(5, HookReport::Working)]);
    let stale = working.mark_stale();
    for seq in [1, 4, 5] {
        for report in [
            HookReport::Idle,
            HookReport::TurnEnded(Outcome::Completed),
            HookReport::Cancelled,
            HookReport::SessionEnded,
        ] {
            assert_eq!(apply(working, hook(seq, report)), working);
            // A stale delivery is no sign of a fresh link either.
            assert_eq!(apply(stale, hook(seq, report)), stale);
        }
    }
    let idle = apply(working, hook(6, HookReport::Idle));
    assert_eq!(idle.activity(), Activity::Idle);
}

#[test]
fn sequences_are_counted_per_source() {
    let state = run(
        start(),
        &[screen(9, ScreenReport::Working), osc(1, StatusState::Idle)],
    );
    assert_eq!(state.activity(), Activity::Idle);
    assert_eq!(state.source(), Some(Source::Osc7501));
}

#[test]
fn a_screen_rule_turn_end_is_unconfirmed_never_completed() {
    let working = run(start(), &[screen(1, ScreenReport::Working)]);
    let ended = apply(working, screen(2, ScreenReport::TurnEnded));
    assert_eq!(ended.activity(), Activity::Idle);
    assert_eq!(ended.result(), Some(TurnResult::Unconfirmed));
    assert_eq!(ended.source(), Some(Source::Screen));
    assert!(!ended.is_unseen(0));

    // Working to Idle without a result is a turn end with no evidence.
    let idle = apply(working, screen(2, ScreenReport::Idle));
    assert_eq!(idle.result(), Some(TurnResult::Unconfirmed));

    // A screen turn end after a Completed one does not keep Completed.
    let completed = run(
        start(),
        &[osc(1, StatusState::Working), osc(2, StatusState::Done)],
    );
    let cleared = run(
        completed,
        &[
            osc(3, StatusState::Clear),
            screen(1, ScreenReport::Working),
            screen(2, ScreenReport::TurnEnded),
        ],
    );
    assert_eq!(cleared.result(), Some(TurnResult::Unconfirmed));
}

#[test]
fn process_only_evidence_gives_unknown() {
    let launched = AgentState::launched(HostTime(0));
    assert_eq!(launched.activity(), Activity::Starting);
    let running = apply(launched, process(1, ProcessReport::Running));
    assert_eq!(running.activity(), Activity::Unknown);
    assert_eq!(running.result(), None);
    assert_eq!(running.source(), Some(Source::Process));

    let discovered = apply(start(), process(1, ProcessReport::Running));
    assert_eq!(discovered.activity(), Activity::Unknown);

    for report in [CLEAN, CRASHED] {
        let exited = apply(running, process(2, report));
        assert_eq!(exited.activity(), Activity::Unknown);
        // No turn was known to run, so its end says nothing about a result.
        assert_eq!(exited.result(), None);
    }
}

#[test]
fn a_live_process_is_not_working_and_changes_nothing_under_a_hook() {
    let idle = run(
        AgentState::launched(HostTime(0)),
        &[hook(1, HookReport::Idle)],
    );
    assert_eq!(apply(idle, process(1, ProcessReport::Running)), {
        let mut expected = idle;
        expected.last_seq[Source::Process.index()] = Some(1);
        expected
    });
}

#[test]
fn closing_a_tab_and_losing_a_connection_are_not_evidence() {
    // Every evidence type, listed without a wildcard: a new variant fails to
    // compile here and has to be checked against spec 2.2-R3. The
    // `compile_fail` examples on `Evidence` show the two names do not exist.
    let all = [
        hook(1, HookReport::Idle),
        osc(1, StatusState::Idle),
        screen(1, ScreenReport::Idle),
        weak(1),
        process(1, ProcessReport::Running),
    ];
    for evidence in all {
        let source = match evidence {
            Evidence::Hook(..) => Source::Hook,
            Evidence::Osc7501(..) => Source::Osc7501,
            Evidence::Screen(..) => Source::Screen,
            Evidence::Weak(..) => Source::Weak,
            Evidence::Process(..) => Source::Process,
        };
        assert_eq!(evidence.source(), source);
    }

    // A lost connection only marks the state stale.
    let working = run(start(), &[hook(1, HookReport::Working)]);
    let stale = working.mark_stale();
    assert!(stale.is_stale());
    assert_eq!(stale.activity(), Activity::Working);
    assert_eq!(stale.result(), None);
    assert_eq!(stale.changed_at(), working.changed_at());
    assert_eq!(stale.confirmed_at(), working.confirmed_at());
    // The next accepted report clears the mark.
    let fresh = apply(stale, hook(2, HookReport::Working));
    assert!(!fresh.is_stale());
}

#[test]
fn a_repeat_report_updates_confirmed_at_and_not_changed_at() {
    let first = run(
        start(),
        &[Evidence::Hook(
            Stamp {
                seq: 1,
                at: HostTime(100),
            },
            HookReport::Working,
        )],
    );
    let repeat = apply(
        first,
        Evidence::Hook(
            Stamp {
                seq: 2,
                at: HostTime(500),
            },
            HookReport::Working,
        ),
    );
    assert_eq!(repeat.changed_at(), HostTime(100));
    assert_eq!(repeat.confirmed_at(), HostTime(500));

    // A repeated turn end is a confirmation, not a new result.
    let done = run(
        start(),
        &[osc(1, StatusState::Working), osc(2, StatusState::Done)],
    );
    let again = apply(done, osc(3, StatusState::Done));
    assert_eq!(again.result_serial(), done.result_serial());
    assert_eq!(again.changed_at(), done.changed_at());
    assert_eq!(again.confirmed_at(), HostTime(30));
}

#[test]
fn times_never_go_back() {
    let late = run(
        start(),
        &[
            Evidence::Hook(
                Stamp {
                    seq: 1,
                    at: HostTime(100),
                },
                HookReport::Working,
            ),
            Evidence::Hook(
                Stamp {
                    seq: 2,
                    at: HostTime(40),
                },
                HookReport::Idle,
            ),
        ],
    );
    assert_eq!(late.activity(), Activity::Idle);
    assert_eq!(late.changed_at(), HostTime(100));
    assert_eq!(late.confirmed_at(), HostTime(100));
}

#[test]
fn cancelled_is_set_only_by_evidence_of_the_cancel() {
    let working = run(start(), &[hook(1, HookReport::Working)]);
    let needs = apply(working, hook(2, HookReport::NeedsInput(None)));

    for state in [working, needs] {
        let cancelled = apply(state, hook(3, HookReport::Cancelled));
        assert_eq!(cancelled.result(), Some(TurnResult::Cancelled));
        assert_eq!(cancelled.activity(), Activity::Idle);
    }

    // Everything else that ends a turn gives another result.
    let ends = [
        (hook(2, HookReport::Idle), TurnResult::Unconfirmed),
        (hook(2, HookReport::SessionEnded), TurnResult::Unconfirmed),
        (process(1, CRASHED), TurnResult::Interrupted),
        (process(1, CLEAN), TurnResult::Unconfirmed),
    ];
    for (evidence, result) in ends {
        assert_eq!(apply(working, evidence).result(), Some(result));
    }
}

/// ADR 0037, the cancel wait: Codex fires `Interrupt` on every Esc, and each
/// one sets Cancelled whether or not a turn is known to run.
#[test]
fn every_cancel_report_sets_cancelled_at_any_activity() {
    let completed = run(
        start(),
        &[
            hook(1, HookReport::Working),
            hook(2, HookReport::TurnEnded(Outcome::Completed)),
        ],
    );
    assert_eq!(completed.activity(), Activity::Idle);
    let starting = AgentState::launched(HostTime(0));
    let unknown = start();
    let working = run(start(), &[hook(1, HookReport::Working)]);
    let needs = apply(working, hook(2, HookReport::NeedsInput(None)));
    for state in [completed, starting, unknown, working, needs] {
        let esc = apply(state, hook(3, HookReport::Cancelled));
        assert_eq!(esc.result(), Some(TurnResult::Cancelled), "{state:?}");
        assert_eq!(esc.activity(), Activity::Idle, "{state:?}");
        assert_eq!(esc.result_serial(), state.result_serial() + 1);
    }
    // A second Esc repeats the result and is a confirmation.
    let esc = apply(completed, hook(3, HookReport::Cancelled));
    let again = apply(esc, hook(4, HookReport::Cancelled));
    assert_eq!(again.result_serial(), esc.result_serial());
}

#[test]
fn needs_input_without_a_kind_shows_no_kind() {
    let working = run(start(), &[hook(1, HookReport::Working)]);
    let plain = apply(working, hook(2, HookReport::NeedsInput(None)));
    assert_eq!(plain.activity(), Activity::NeedsInput);
    assert_eq!(plain.input_kind(), None);

    let blocked = run(
        start(),
        &[
            osc(1, StatusState::Working),
            osc(2, StatusState::Blocked(None)),
        ],
    );
    assert_eq!(blocked.input_kind(), None);

    // A kind given earlier in the same wait stays; a new wait starts empty.
    let permission = apply(
        working,
        hook(2, HookReport::NeedsInput(Some(InputKind::Permission))),
    );
    let repeat = apply(permission, hook(3, HookReport::NeedsInput(None)));
    assert_eq!(repeat.input_kind(), Some(InputKind::Permission));
    let question = apply(
        repeat,
        hook(4, HookReport::NeedsInput(Some(InputKind::Question))),
    );
    assert_eq!(question.input_kind(), Some(InputKind::Question));
    let next = run(
        question,
        &[
            hook(5, HookReport::Working),
            hook(6, HookReport::NeedsInput(None)),
        ],
    );
    assert_eq!(next.input_kind(), None);
    assert_eq!(
        apply(question, hook(5, HookReport::Working)).input_kind(),
        None
    );
}

#[test]
fn a_live_higher_source_wins_and_the_lower_report_is_kept_for_explain() {
    let needs = run(
        start(),
        &[
            hook(1, HookReport::Working),
            hook(2, HookReport::NeedsInput(Some(InputKind::Permission))),
        ],
    );
    // Claude Code after a denied permission: no hook, OSC 7501 says idle.
    let denied = apply(needs, osc(1, StatusState::Idle));
    assert_eq!(denied.activity(), Activity::NeedsInput);
    assert_eq!(denied.result(), None);
    assert_eq!(denied.outranked(), Some(osc(1, StatusState::Idle)));
    assert_eq!(denied.changed_at(), needs.changed_at());
    assert_eq!(denied.confirmed_at(), needs.confirmed_at());

    // Screen rules lose to the hook as well.
    let screened = apply(denied, screen(1, ScreenReport::Idle));
    assert_eq!(screened.activity(), Activity::NeedsInput);
    assert_eq!(screened.outranked(), Some(screen(1, ScreenReport::Idle)));

    // The next hook event ends the disagreement.
    let next = apply(screened, hook(3, HookReport::Working));
    assert_eq!(next.activity(), Activity::Working);
    assert_eq!(next.outranked(), None);

    // A lower report that agrees is no disagreement.
    let agrees = apply(next, osc(2, StatusState::Working));
    assert_eq!(agrees.outranked(), None);
    assert_eq!(agrees.source(), Some(Source::Hook));
}

#[test]
fn a_higher_source_takes_over_from_a_lower_one() {
    let state = run(
        start(),
        &[
            screen(1, ScreenReport::Working),
            osc(1, StatusState::Blocked(Some(InputKind::SignIn))),
            screen(2, ScreenReport::Idle),
        ],
    );
    assert_eq!(state.activity(), Activity::NeedsInput);
    assert_eq!(state.input_kind(), Some(InputKind::SignIn));
    assert_eq!(state.source(), Some(Source::Osc7501));
}

#[test]
fn the_process_exit_removes_hook_precedence() {
    let working = run(start(), &[hook(1, HookReport::Working)]);
    let exited = apply(working, process(1, CRASHED));
    assert!(exited.has_exited());
    assert_eq!(exited.activity(), Activity::Unknown);
    assert_eq!(exited.result(), Some(TurnResult::Interrupted));
    assert_eq!(exited.source(), Some(Source::Process));

    // The run is over: screen, weak and process reports change nothing.
    let after = run(
        exited,
        &[
            screen(1, ScreenReport::Working),
            weak(1),
            process(2, ProcessReport::Running),
        ],
    );
    assert_eq!(after.activity(), Activity::Unknown);
    assert_eq!(after.result(), Some(TurnResult::Interrupted));
    assert_eq!(after.changed_at(), exited.changed_at());

    // With a screen rule holding at the exit, the screen after it shows the
    // shell, not the agent: it settles nothing.
    let screened = run(
        start(),
        &[
            screen(1, ScreenReport::Working),
            process(1, CRASHED),
            screen(2, ScreenReport::TurnEnded),
            weak(1),
        ],
    );
    assert_eq!(screened.activity(), Activity::Unknown);
    assert_eq!(screened.result(), Some(TurnResult::Interrupted));
    // A late OSC 7501 clear from a source that never held settles nothing.
    let reset = apply(screened, osc(1, StatusState::Clear));
    assert_eq!(reset.result(), Some(TurnResult::Interrupted));

    // A repeated exit report confirms.
    let repeat = apply(exited, process(3, CRASHED));
    assert_eq!(repeat.changed_at(), exited.changed_at());
    assert_eq!(repeat.confirmed_at(), HostTime(30));
}

#[test]
fn a_hook_line_that_arrives_after_the_exit_settles_the_last_turn() {
    let working = run(start(), &[hook(1, HookReport::Working)]);
    let exited = apply(working, process(1, CRASHED));
    let serial = exited.result_serial();

    let stop = apply(exited, hook(2, HookReport::TurnEnded(Outcome::Completed)));
    assert_eq!(stop.activity(), Activity::Unknown);
    assert_eq!(stop.result(), Some(TurnResult::Completed));
    assert_eq!(stop.source(), Some(Source::Hook));
    assert_eq!(stop.result_serial(), serial + 1);
    assert!(stop.is_unseen(serial));

    // A late Working reopens the turn the exit then ended.
    let reopened = apply(stop, hook(3, HookReport::Working));
    assert_eq!(reopened.activity(), Activity::Unknown);
    assert_eq!(reopened.result(), Some(TurnResult::Interrupted));

    // A late cancel is Cancelled, also after the turn ended.
    let cancelled = apply(exited, hook(2, HookReport::Cancelled));
    assert_eq!(cancelled.result(), Some(TurnResult::Cancelled));
    let idle_esc = apply(stop, hook(3, HookReport::Cancelled));
    assert_eq!(idle_esc.result(), Some(TurnResult::Cancelled));

    // A late report from below the source that held the status is ignored.
    let late_osc = apply(exited, osc(1, StatusState::Done));
    assert_eq!(late_osc.result(), Some(TurnResult::Interrupted));
}

#[test]
fn a_late_hook_line_after_a_clean_exit_keeps_the_exit_rules() {
    let idle = run(start(), &[hook(1, HookReport::Idle)]);
    let exited = apply(idle, process(1, CLEAN));
    assert_eq!(exited.result(), None);
    // Both lines of a turn arrive after the exit, in order.
    let working = apply(exited, hook(2, HookReport::Working));
    assert_eq!(working.result(), Some(TurnResult::Unconfirmed));
    let failed = apply(working, hook(3, HookReport::TurnEnded(Outcome::Failed)));
    assert_eq!(failed.result(), Some(TurnResult::Failed));
    assert_eq!(failed.activity(), Activity::Unknown);
}

#[test]
fn clear_and_session_end_release_only_their_source() {
    let osc_working = run(start(), &[osc(1, StatusState::Working)]);
    let screen_lost = apply(osc_working, screen(1, ScreenReport::Idle));
    assert_eq!(screen_lost.activity(), Activity::Working);
    let cleared = apply(screen_lost, osc(2, StatusState::Clear));
    assert_eq!(cleared.activity(), Activity::Unknown);
    // The clear ended the turn that was running.
    assert_eq!(cleared.result(), Some(TurnResult::Unconfirmed));
    // The screen rule now holds.
    let screen_holds = apply(cleared, screen(2, ScreenReport::Working));
    assert_eq!(screen_holds.activity(), Activity::Working);

    // A clear from a source that never held the status changes nothing:
    // libghostty sends one on every full reset.
    let screen_only = run(start(), &[screen(1, ScreenReport::Working)]);
    let reset = apply(screen_only, osc(1, StatusState::Clear));
    assert_eq!(reset.activity(), Activity::Working);
    assert_eq!(reset.source(), Some(Source::Screen));
    assert_eq!(reset.outranked(), None);

    // OSC 7501 clear under a live hook releases OSC 7501 and nothing else.
    let hook_working = run(
        start(),
        &[osc(1, StatusState::Idle), hook(1, HookReport::Working)],
    );
    let quiet = apply(hook_working, osc(2, StatusState::Clear));
    assert_eq!(quiet.activity(), Activity::Working);
    assert_eq!(quiet.outranked(), None);
    assert_eq!(quiet.live & Source::Osc7501.bit(), 0);

    // A hook session end in a turn ends it Unconfirmed and releases the hook.
    let ended = apply(hook_working, hook(2, HookReport::SessionEnded));
    assert_eq!(ended.activity(), Activity::Unknown);
    assert_eq!(ended.result(), Some(TurnResult::Unconfirmed));
    // OSC 7501 is still live, so it now holds over a screen rule.
    let screened = apply(ended, screen(1, ScreenReport::Idle));
    assert_eq!(screened.activity(), Activity::Unknown);
    let next = apply(screened, osc(2, StatusState::Idle));
    assert_eq!(next.activity(), Activity::Idle);
}

#[test]
fn weak_evidence_only_suggests_needs_input() {
    let suggested = apply(start(), weak(1));
    assert_eq!(suggested.activity(), Activity::NeedsInput);
    assert_eq!(suggested.input_kind(), None);
    assert_eq!(suggested.source(), Some(Source::Weak));
    assert_eq!(suggested.result(), None);

    // It never takes precedence: any status source replaces it.
    let screened = apply(suggested, screen(1, ScreenReport::Working));
    assert_eq!(screened.activity(), Activity::Working);

    // And it never overrides one.
    for holder in [
        screen(1, ScreenReport::Working),
        osc(1, StatusState::Working),
        hook(1, HookReport::Working),
    ] {
        let held = apply(start(), holder);
        let belled = apply(held, weak(1));
        assert_eq!(belled.activity(), Activity::Working);
    }
}

#[test]
fn codex_osc_reports_without_done_end_a_turn_unconfirmed() {
    let state = run(
        AgentState::launched(HostTime(0)),
        &[
            osc(1, StatusState::Idle),
            osc(2, StatusState::Working),
            osc(3, StatusState::Blocked(Some(InputKind::Permission))),
            osc(4, StatusState::Working),
            osc(5, StatusState::Idle),
        ],
    );
    assert_eq!(state.activity(), Activity::Idle);
    assert_eq!(state.result(), Some(TurnResult::Unconfirmed));
}

#[test]
fn a_result_stays_unseen_until_the_device_saw_its_serial() {
    let done = run(
        start(),
        &[osc(1, StatusState::Working), osc(2, StatusState::Done)],
    );
    assert!(done.is_unseen(0));
    let seen = done.result_serial();
    assert!(!done.is_unseen(seen));
    // The next turn keeps the result while it runs, then ends anew.
    let working = apply(done, osc(3, StatusState::Working));
    assert_eq!(working.result(), Some(TurnResult::Completed));
    assert!(!working.is_unseen(seen));
    let failed = apply(working, osc(4, StatusState::Error));
    assert_eq!(failed.result(), Some(TurnResult::Failed));
    assert!(failed.is_unseen(seen));
    // A result with nothing behind it is never unseen.
    let cancelled = apply(working, hook(1, HookReport::Cancelled));
    assert!(!cancelled.is_unseen(seen));
}

#[test]
fn an_osc_clear_in_a_turn_ends_it_unconfirmed() {
    let state = run(
        start(),
        &[
            osc(1, StatusState::Working),
            osc(2, StatusState::Done),
            osc(3, StatusState::Working),
            osc(4, StatusState::Clear),
        ],
    );
    assert_eq!(state.activity(), Activity::Unknown);
    assert_eq!(state.result(), Some(TurnResult::Unconfirmed));
    let idle = apply(state, osc(5, StatusState::Idle));
    assert_eq!(idle.activity(), Activity::Idle);
    assert_eq!(idle.result(), Some(TurnResult::Unconfirmed));
    assert!(!idle.is_unseen(0));
}

#[test]
fn a_gap_mark_survives_reports_that_do_not_hold() {
    let working = run(start(), &[hook(1, HookReport::Working)]);
    let gap = working.mark_gap(Source::Hook);
    assert!(gap.is_stale());
    assert_eq!(gap.stale_source(), Some(Source::Hook));
    // A bell, a running process and an outranked screen report say nothing
    // of the lost hook line.
    let after = run(
        gap,
        &[
            weak(1),
            process(1, ProcessReport::Running),
            screen(1, ScreenReport::Idle),
        ],
    );
    assert!(after.is_stale());
    assert_eq!(after.stale_source(), Some(Source::Hook));
    // The next hook line ends it, also one that only confirms.
    let next = apply(after, hook(3, HookReport::Working));
    assert!(!next.is_stale());

    // With nothing live, a bell applies and still leaves the mark.
    let belled = apply(start().mark_gap(Source::Hook), weak(1));
    assert_eq!(belled.activity(), Activity::NeedsInput);
    assert!(belled.is_stale());
    // A lost connection ends at the next report that holds the status.
    let lost = working.mark_stale();
    assert_eq!(lost.stale_source(), None);
    assert!(apply(lost, weak(1)).is_stale());
    assert!(apply(lost, screen(1, ScreenReport::Working)).is_stale());
    assert!(apply(lost, osc(1, StatusState::Working)).is_stale());
    assert!(!apply(lost, hook(2, HookReport::Working)).is_stale());
}

/// Spec 2.2 and 2.5: the exit cause decides how a turn in progress ends.
#[test]
fn the_exit_cause_decides_how_a_running_turn_ends() {
    let working = run(start(), &[hook(1, HookReport::Working)]);
    let cases = [
        (ExitCause::ClosedByUser, TurnResult::Unconfirmed),
        (ExitCause::Exited { code: 0 }, TurnResult::Unconfirmed),
        (ExitCause::Exited { code: 1 }, TurnResult::Interrupted),
        (ExitCause::Exited { code: -1 }, TurnResult::Interrupted),
        (ExitCause::Signal { signal: 9 }, TurnResult::Interrupted),
        // Gone, and the host did not say how: no status is made up.
        (ExitCause::Unknown, TurnResult::Unconfirmed),
    ];
    for (cause, result) in cases {
        let exited = apply(working, process(1, ProcessReport::Exited(cause)));
        assert_eq!(exited.result(), Some(result), "{cause:?}");
        assert_eq!(exited.activity(), Activity::Unknown);
    }
    // Out of a turn, no cause changes the last result.
    let idle = run(start(), &[hook(1, HookReport::Idle)]);
    for (cause, _) in cases {
        let exited = apply(idle, process(1, ProcessReport::Exited(cause)));
        assert_eq!(exited.result(), None, "{cause:?}");
    }
}

#[test]
fn a_bell_does_not_beat_a_screen_rule_that_reported() {
    let ended = run(
        start(),
        &[
            hook(1, HookReport::Working),
            screen(1, ScreenReport::Working),
            hook(2, HookReport::SessionEnded),
        ],
    );
    assert_eq!(ended.activity(), Activity::Unknown);
    let belled = apply(ended, weak(1));
    assert_eq!(belled.activity(), Activity::Unknown);
    assert_eq!(belled.source(), Some(Source::Hook));
    // The screen rule holds now.
    let screened = apply(belled, screen(2, ScreenReport::Idle));
    assert_eq!(screened.activity(), Activity::Idle);
    assert_eq!(screened.source(), Some(Source::Screen));

    // With only a process seen, a bell may suggest Needs input.
    let running = run(
        AgentState::launched(HostTime(0)),
        &[process(1, ProcessReport::Running), weak(1)],
    );
    assert_eq!(running.activity(), Activity::NeedsInput);
    assert_eq!(running.input_kind(), None);
    assert_eq!(running.source(), Some(Source::Weak));
}

/// Every report a program in the pane can forge through the terminal stream
/// (OSC 7501 states and a bell), as the module's rule 8 lists them.
fn forged(seq: u64) -> Vec<Evidence> {
    vec![
        osc(seq, StatusState::Idle),
        osc(seq, StatusState::Working),
        osc(seq, StatusState::Done),
        osc(seq, StatusState::Error),
        osc(seq, StatusState::Clear),
        osc(seq, StatusState::Blocked(None)),
        weak(seq),
    ]
}

#[test]
fn a_prompt_the_screen_shows_stays_needs_input_whatever_the_stream_reports() {
    let prompt = ScreenReport::NeedsInput(Some(InputKind::Permission));
    for forgery in forged(1) {
        // The prompt is on screen first, the forged report comes after.
        let after_prompt = run(start(), &[screen(1, prompt), forgery]);
        assert_eq!(after_prompt.activity(), Activity::NeedsInput, "{forgery:?}");
        assert_eq!(
            after_prompt.input_kind(),
            Some(InputKind::Permission),
            "{forgery:?}"
        );
        // The forged report is already in when the prompt appears.
        let before_prompt = run(start(), &[forgery, screen(1, prompt)]);
        assert_eq!(
            before_prompt.activity(),
            Activity::NeedsInput,
            "{forgery:?}"
        );
        assert_eq!(
            before_prompt.input_kind(),
            Some(InputKind::Permission),
            "{forgery:?}"
        );
        // The same holds with the agent on a turn in progress.
        let turn = run(
            start(),
            &[osc(1, StatusState::Working), screen(1, prompt), forgery],
        );
        assert_eq!(turn.activity(), Activity::NeedsInput, "{forgery:?}");
    }
}

#[test]
fn the_override_ends_when_the_screen_stops_showing_the_prompt() {
    let prompt = ScreenReport::NeedsInput(Some(InputKind::Permission));
    for leaves in [
        ScreenReport::Idle,
        ScreenReport::Working,
        ScreenReport::TurnEnded,
    ] {
        let state = run(
            start(),
            &[
                screen(1, prompt),
                osc(1, StatusState::Idle),
                screen(2, leaves),
            ],
        );
        // The OSC holder's own status shows again.
        assert_eq!(state.activity(), Activity::Idle, "{leaves:?}");
        assert_eq!(state.input_kind(), None, "{leaves:?}");
    }
    // A stale report of the prompt (older sequence) does not bring it back.
    let gone = run(
        start(),
        &[
            screen(2, prompt),
            osc(1, StatusState::Idle),
            screen(3, ScreenReport::Idle),
            screen(2, prompt),
        ],
    );
    assert_eq!(gone.activity(), Activity::Idle);
    // The process exit ends it too.
    let exited = run(
        start(),
        &[
            screen(1, prompt),
            osc(1, StatusState::Idle),
            process(1, CLEAN),
        ],
    );
    assert_ne!(exited.activity(), Activity::NeedsInput);
}

#[test]
fn an_osc_report_with_no_prompt_on_screen_still_sets_the_status() {
    for (state, expected) in [
        (StatusState::Idle, Activity::Idle),
        (StatusState::Working, Activity::Working),
        (
            StatusState::Blocked(Some(InputKind::Permission)),
            Activity::NeedsInput,
        ),
    ] {
        let seen = run(start(), &[osc(1, state)]);
        assert_eq!(seen.activity(), expected, "{state:?}");
        // A screen that showed no prompt, or one that left, changes nothing.
        let quiet = run(start(), &[screen(1, ScreenReport::Working), osc(1, state)]);
        assert_eq!(quiet.activity(), expected, "{state:?}");
        let left = run(
            start(),
            &[
                screen(1, ScreenReport::NeedsInput(None)),
                screen(2, ScreenReport::Idle),
                osc(1, state),
            ],
        );
        assert_eq!(left.activity(), expected, "{state:?}");
    }
}

#[test]
fn a_live_hook_keeps_its_precedence_over_the_screen_prompt() {
    let prompt = ScreenReport::NeedsInput(Some(InputKind::Permission));
    // The hook says Working while the screen shows a prompt: the hook is not
    // stream evidence, so it holds (rule 2).
    let state = run(start(), &[hook(1, HookReport::Working), screen(1, prompt)]);
    assert_eq!(state.activity(), Activity::Working);
    let after_forgery = apply(state, osc(1, StatusState::Idle));
    assert_eq!(after_forgery.activity(), Activity::Working);
}

#[test]
fn a_lower_source_gives_the_kind_the_holder_did_not() {
    let needs = run(
        start(),
        &[
            hook(1, HookReport::Working),
            hook(2, HookReport::NeedsInput(None)),
        ],
    );
    let kind = apply(
        needs,
        osc(1, StatusState::Blocked(Some(InputKind::Permission))),
    );
    assert_eq!(kind.activity(), Activity::NeedsInput);
    assert_eq!(kind.input_kind(), Some(InputKind::Permission));
    assert_eq!(kind.outranked(), None);
    // The holder keeps the kind in the same wait.
    let repeat = apply(kind, hook(3, HookReport::NeedsInput(None)));
    assert_eq!(repeat.input_kind(), Some(InputKind::Permission));
    // A lower kind never replaces one the holder gave.
    let question = run(
        start(),
        &[
            hook(1, HookReport::Working),
            hook(2, HookReport::NeedsInput(Some(InputKind::Question))),
            osc(1, StatusState::Blocked(Some(InputKind::Permission))),
        ],
    );
    assert_eq!(question.input_kind(), Some(InputKind::Question));
    assert_eq!(
        question.outranked(),
        Some(osc(1, StatusState::Blocked(Some(InputKind::Permission))))
    );
}

#[test]
fn a_lower_source_that_comes_to_agree_ends_its_disagreement() {
    let needs = run(
        start(),
        &[
            hook(1, HookReport::Working),
            hook(2, HookReport::NeedsInput(Some(InputKind::Permission))),
            osc(1, StatusState::Idle),
        ],
    );
    assert_eq!(needs.outranked(), Some(osc(1, StatusState::Idle)));
    let agrees = apply(
        needs,
        osc(2, StatusState::Blocked(Some(InputKind::Permission))),
    );
    assert_eq!(agrees.outranked(), None);
    assert_eq!(agrees.source(), Some(Source::Hook));

    // Another source that agrees says nothing of the one that disagrees.
    let screened = apply(needs, screen(1, ScreenReport::NeedsInput(None)));
    assert_eq!(screened.outranked(), Some(osc(1, StatusState::Idle)));
    // A withdrawn record ends its disagreement.
    let cleared = apply(needs, osc(2, StatusState::Clear));
    assert_eq!(cleared.outranked(), None);
}

#[test]
fn a_turn_end_while_stale_is_a_new_result() {
    let done = run(
        start(),
        &[
            hook(1, HookReport::Working),
            hook(2, HookReport::TurnEnded(Outcome::Completed)),
        ],
    );
    let seen = done.result_serial();
    // The next turn's lines 3 and 4 are lost; line 5 ends it.
    let gap = done.mark_gap(Source::Hook);
    let next = apply(gap, hook(5, HookReport::TurnEnded(Outcome::Completed)));
    assert_eq!(next.result(), Some(TurnResult::Completed));
    assert_eq!(next.result_serial(), seen + 1);
    assert!(next.is_unseen(seen));
    assert!(!next.is_stale());
    // Fresh, the same line is a confirmation.
    let again = apply(next, hook(6, HookReport::TurnEnded(Outcome::Completed)));
    assert_eq!(again.result_serial(), next.result_serial());
}

/// `SplitMix64`: a seeded generator, so a failing trace can be replayed.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[usize::try_from(self.below(items.len() as u64)).unwrap_or(0)]
    }
}

const KINDS: [Option<InputKind>; 4] = [
    None,
    Some(InputKind::Permission),
    Some(InputKind::Question),
    Some(InputKind::SignIn),
];

/// A random piece of evidence at host time `at`. The sequence number is
/// usually the next one for its source and sometimes an old one.
fn random_evidence(rng: &mut Rng, seqs: &mut [u64; 5], at: HostTime) -> Evidence {
    let source = rng.pick(&Source::ALL);
    let counter = &mut seqs[source.index()];
    let seq = if rng.below(8) == 0 {
        rng.below(*counter + 1)
    } else {
        *counter += 1;
        *counter
    };
    let stamp = Stamp { seq, at };
    let kind = rng.pick(&KINDS);
    match source {
        Source::Hook => Evidence::Hook(
            stamp,
            rng.pick(&[
                HookReport::Idle,
                HookReport::Working,
                HookReport::NeedsInput(kind),
                HookReport::TurnEnded(Outcome::Completed),
                HookReport::TurnEnded(Outcome::Failed),
                HookReport::Cancelled,
                HookReport::SessionEnded,
            ]),
        ),
        Source::Osc7501 => Evidence::Osc7501(
            stamp,
            rng.pick(&[
                StatusState::Idle,
                StatusState::Working,
                StatusState::Blocked(kind),
                StatusState::Done,
                StatusState::Error,
                StatusState::Clear,
            ]),
        ),
        Source::Screen => Evidence::Screen(
            stamp,
            rng.pick(&[
                ScreenReport::Idle,
                ScreenReport::Working,
                ScreenReport::NeedsInput(kind),
                ScreenReport::TurnEnded,
            ]),
        ),
        Source::Weak => Evidence::Weak(stamp),
        Source::Process => Evidence::Process(
            stamp,
            // Exits are rarer than other reports, so most traces run long.
            if rng.below(6) == 0 {
                ProcessReport::Exited(rng.pick(&[
                    ExitCause::ClosedByUser,
                    ExitCause::Exited { code: 0 },
                    ExitCause::Exited { code: 2 },
                    ExitCause::Signal { signal: 9 },
                ]))
            } else {
                ProcessReport::Running
            },
        ),
    }
}

/// `evidence` with its host time replaced.
fn retimed(evidence: Evidence, at: HostTime) -> Evidence {
    let stamp = Stamp {
        seq: evidence.stamp().seq,
        at,
    };
    match evidence {
        Evidence::Hook(_, report) => Evidence::Hook(stamp, report),
        Evidence::Osc7501(_, state) => Evidence::Osc7501(stamp, state),
        Evidence::Screen(_, report) => Evidence::Screen(stamp, report),
        Evidence::Weak(_) => Evidence::Weak(stamp),
        Evidence::Process(_, report) => Evidence::Process(stamp, report),
    }
}

/// Everything of a state except its times.
fn layers(state: &AgentState) -> impl PartialEq + std::fmt::Debug {
    (
        state.view,
        state.result_serial,
        state.source,
        state.stale,
        state.live,
        state.last_seq,
        state.ended,
        state.outranked.map(|e| retimed(e, HostTime(0))),
    )
}

/// The results the evidence accepted so far can justify.
#[derive(Default)]
struct Seen(Vec<TurnResult>);

impl Seen {
    /// Notes `evidence` only when `apply` accepted its number, so a dropped
    /// report justifies nothing. Rank is not checked here: an outranked report
    /// still counts, which keeps the oracle an upper bound.
    fn note(&mut self, before: &AgentState, after: &AgentState, evidence: Evidence) {
        let index = evidence.source().index();
        if before.last_seq[index] == after.last_seq[index] {
            return;
        }
        let result = match evidence {
            Evidence::Hook(_, HookReport::Cancelled) => TurnResult::Cancelled,
            Evidence::Hook(_, HookReport::TurnEnded(Outcome::Completed))
            | Evidence::Osc7501(_, StatusState::Done) => TurnResult::Completed,
            Evidence::Hook(_, HookReport::TurnEnded(Outcome::Failed))
            | Evidence::Osc7501(_, StatusState::Error) => TurnResult::Failed,
            Evidence::Process(_, ProcessReport::Exited(cause))
                if cause.turn_result() == TurnResult::Interrupted =>
            {
                TurnResult::Interrupted
            }
            _ => return,
        };
        self.0.push(result);
    }

    fn allows(&self, result: Option<TurnResult>) -> bool {
        match result {
            Some(TurnResult::Unconfirmed) | None => true,
            Some(result) => self.0.contains(&result),
        }
    }
}

fn check_invariants(state: &AgentState, before: &AgentState, seen: &Seen) {
    assert!(state.input_kind().is_none() || state.activity() == Activity::NeedsInput);
    assert!(state.changed_at() <= state.confirmed_at());
    assert!(state.changed_at() >= before.changed_at());
    assert!(state.confirmed_at() >= before.confirmed_at());
    assert!(state.result_serial() >= before.result_serial());
    assert!(
        seen.allows(state.result()),
        "{:?} without its evidence",
        state.result()
    );
    if state.source() == Some(Source::Weak) {
        assert_eq!(state.activity(), Activity::NeedsInput);
    }
    if state.has_exited() {
        assert_eq!(state.activity(), Activity::Unknown);
    }
}

/// Spec 2.1, ADR 0037: no clock tick, no silence and no host time changes a
/// status. Each trace mixes evidence with clock ticks. A tick only moves the
/// clock, and the trace is applied again with every host time replaced by a
/// random one: the two runs must agree on everything but the times.
#[test]
fn clock_ticks_alone_never_change_a_status() {
    let mut rng = Rng(0x7a75_6d69_6e75_7321);
    for _ in 0..10_000 {
        let initial = if rng.below(2) == 0 {
            AgentState::launched(HostTime(0))
        } else {
            AgentState::discovered(HostTime(0))
        };
        let mut seqs = [0_u64; 5];
        let mut clock = 0_u64;
        let mut ticked = initial;
        let mut shuffled = initial;
        let mut seen = Seen::default();
        let steps = rng.below(40);
        for _ in 0..steps {
            if rng.below(3) == 0 {
                // A tick only moves the clock: the state has no input for it.
                clock += 1 + rng.below(3_600_000);
                continue;
            }
            let evidence = random_evidence(&mut rng, &mut seqs, HostTime(clock));
            let before = ticked;
            ticked = apply(ticked, evidence);
            seen.note(&before, &ticked, evidence);
            check_invariants(&ticked, &before, &seen);
            shuffled = apply(
                shuffled,
                retimed(evidence, HostTime(rng.below(u64::MAX / 2))),
            );
            assert_eq!(
                layers(&ticked),
                layers(&shuffled),
                "host time decided a status"
            );
        }
    }
}

/// States a bell can suggest Needs input in: no evidence yet, a launch, and
/// a finished turn whose source withdrew. Each with the bell applied.
fn belled_states() -> Vec<(AgentState, AgentState)> {
    let done = run(
        start(),
        &[
            osc(1, StatusState::Working),
            osc(2, StatusState::Done),
            osc(3, StatusState::Clear),
        ],
    );
    [start(), AgentState::launched(HostTime(0)), done]
        .into_iter()
        .map(|before| {
            let belled = apply(before, weak(1));
            assert_eq!(belled.activity(), Activity::NeedsInput);
            assert_eq!(belled.source(), Some(Source::Weak));
            (before, belled)
        })
        .collect()
}

/// Issue #149: weak evidence can only suggest Needs input, so an exit after
/// a bell ends no turn.
#[test]
fn a_bell_then_an_exit_ends_no_turn() {
    for (before, belled) in belled_states() {
        for exit in [
            CRASHED,
            ProcessReport::Exited(ExitCause::Signal { signal: 9 }),
        ] {
            let exited = apply(belled, process(2, exit));
            assert_eq!(exited.activity(), Activity::Unknown);
            assert_eq!(exited.result(), before.result(), "a bell then {exit:?}");
            assert_eq!(exited.result_serial(), before.result_serial());
            // A late hook line sees no turn the bell started either.
            let late = apply(exited, hook(1, HookReport::SessionEnded));
            assert_eq!(late.result(), before.result());
        }
    }
    // A second bell keeps the suggestion a suggestion.
    let twice = run(start(), &[weak(1), weak(2), process(3, CRASHED)]);
    assert_eq!(twice.result(), None);
}

#[test]
fn a_bell_then_idle_or_a_release_ends_no_turn() {
    for (before, belled) in belled_states() {
        for end in [
            screen(1, ScreenReport::Idle),
            osc(4, StatusState::Idle),
            hook(1, HookReport::Idle),
        ] {
            let idle = apply(belled, end);
            assert_eq!(idle.activity(), Activity::Idle);
            assert_eq!(idle.result(), before.result(), "a bell then {end:?}");
            assert_eq!(idle.result_serial(), before.result_serial());
        }
        let session = apply(belled, hook(1, HookReport::SessionEnded));
        assert_eq!(session.activity(), Activity::Unknown);
        assert_eq!(session.result(), before.result());
        assert_eq!(session.result_serial(), before.result_serial());
    }
}

#[test]
fn a_real_turn_with_a_bell_still_ends_interrupted() {
    // Evidence from a status source makes the suggested Needs input a turn.
    let confirmed = run(
        start(),
        &[
            weak(1),
            screen(1, ScreenReport::NeedsInput(None)),
            process(2, CRASHED),
        ],
    );
    assert_eq!(confirmed.result(), Some(TurnResult::Interrupted));

    let exited = run(
        start(),
        &[hook(1, HookReport::Working), weak(1), process(1, CRASHED)],
    );
    assert_eq!(exited.result(), Some(TurnResult::Interrupted));
    let idle = run(
        start(),
        &[
            hook(1, HookReport::Working),
            weak(1),
            hook(2, HookReport::Idle),
        ],
    );
    assert_eq!(idle.result(), Some(TurnResult::Unconfirmed));
}

#[test]
fn a_late_turn_end_while_stale_is_a_new_result() {
    let done = run(
        start(),
        &[
            hook(1, HookReport::Working),
            hook(2, HookReport::TurnEnded(Outcome::Completed)),
        ],
    );
    let seen = done.result_serial();
    // Line 3, the start of the next turn, is lost; the process exits; line 4
    // ends that turn after the exit.
    let exited = apply(done.mark_gap(Source::Hook), process(1, CLEAN));
    assert_eq!(exited.result(), Some(TurnResult::Completed));
    assert!(!exited.is_unseen(seen));
    let late = apply(exited, hook(4, HookReport::TurnEnded(Outcome::Completed)));
    assert_eq!(late.result(), Some(TurnResult::Completed));
    assert_eq!(late.result_serial(), seen + 1);
    assert!(late.is_unseen(seen));
    assert!(!late.is_stale());
    // Fresh, a repeat after the exit is a confirmation.
    let again = apply(late, hook(5, HookReport::TurnEnded(Outcome::Completed)));
    assert_eq!(again.result_serial(), late.result_serial());
}

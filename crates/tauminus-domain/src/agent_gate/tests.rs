// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;
use crate::agent_status::{
    Evidence, ExitCause, HookReport, HostTime, InputKind, ProcessReport, ScreenReport, Stamp,
};
use crate::osc_status::StatusState;

fn stamp(seq: u64) -> Stamp {
    Stamp {
        seq,
        at: HostTime(seq),
    }
}

fn after(state: AgentState, evidence: &[Evidence]) -> AgentState {
    evidence.iter().fold(state, |state, &e| state.apply(e))
}

fn idle_by_hook() -> AgentState {
    after(
        AgentState::launched(HostTime(0)),
        &[Evidence::Hook(stamp(1), HookReport::Idle)],
    )
}

#[test]
fn an_idle_or_working_agent_reported_by_hook_or_osc_requires_confirmation() {
    assert_eq!(check(&idle_by_hook()), Err(Refusal::Advisory));
    let working = idle_by_hook().apply(Evidence::Hook(stamp(2), HookReport::Working));
    assert_eq!(check(&working), Err(Refusal::Advisory));
    let osc = after(
        AgentState::launched(HostTime(0)),
        &[Evidence::Osc7501(stamp(1), StatusState::Idle)],
    );
    assert_eq!(check(&osc), Err(Refusal::Advisory));
}

/// The attack: a process with the launch key appends a Stop numbered
/// `u64::MAX`. The real permission request that comes after still lands and the
/// gate refuses the agent, as it would without the forged line.
#[test]
fn a_forged_hook_number_does_not_hide_a_permission_prompt_from_the_gate() {
    use crate::agent_status::Outcome;
    let idle = idle_by_hook();
    let forged = idle.apply(Evidence::Hook(
        stamp(u64::MAX),
        HookReport::TurnEnded(Outcome::Completed),
    ));
    assert_eq!(forged, idle, "the forged line changed nothing");
    let prompted = forged.apply(Evidence::Hook(
        stamp(2),
        HookReport::NeedsInput(Some(InputKind::Permission)),
    ));
    assert_eq!(check(&prompted), Err(Refusal::NeedsInput));
}

#[test]
fn needs_input_is_refused_from_every_source_and_named_before_staleness() {
    for evidence in [
        Evidence::Hook(
            stamp(2),
            HookReport::NeedsInput(Some(InputKind::Permission)),
        ),
        Evidence::Osc7501(stamp(2), StatusState::Blocked(None)),
        Evidence::Screen(stamp(2), ScreenReport::NeedsInput(None)),
    ] {
        // From a fresh launch: a lower source never overrides a live hook.
        let waiting = AgentState::launched(HostTime(0)).apply(evidence);
        assert_eq!(check(&waiting), Err(Refusal::NeedsInput));
        assert_eq!(check(&waiting.mark_stale()), Err(Refusal::NeedsInput));
    }
    // A bell only suggests it, and is refused all the same.
    let suggested = AgentState::launched(HostTime(0)).apply(Evidence::Weak(stamp(1)));
    assert_eq!(check(&suggested), Err(Refusal::NeedsInput));
}

#[test]
fn a_report_forged_in_the_pane_never_opens_the_gate_over_a_screen_prompt() {
    let prompt = Evidence::Screen(
        stamp(1),
        ScreenReport::NeedsInput(Some(InputKind::Permission)),
    );
    for forgery in [
        Evidence::Osc7501(stamp(1), StatusState::Idle),
        Evidence::Osc7501(stamp(1), StatusState::Working),
        Evidence::Osc7501(stamp(1), StatusState::Done),
        Evidence::Osc7501(stamp(1), StatusState::Clear),
    ] {
        for trace in [[prompt, forgery], [forgery, prompt]] {
            let state = after(AgentState::launched(HostTime(0)), &trace);
            assert_eq!(check(&state), Err(Refusal::NeedsInput), "{trace:?}");
        }
    }
    // With no prompt on screen, that report is still only advisory.
    let osc = after(
        AgentState::launched(HostTime(0)),
        &[Evidence::Osc7501(stamp(1), StatusState::Idle)],
    );
    assert_eq!(check(&osc), Err(Refusal::Advisory));
}

#[test]
fn unknown_starting_stale_and_inferred_have_distinct_reasons() {
    let starting = AgentState::launched(HostTime(0));
    let unknown = AgentState::discovered(HostTime(0));
    let stale = idle_by_hook().mark_stale();
    let gap = idle_by_hook().mark_gap(Source::Hook);
    let exited = idle_by_hook().apply(Evidence::Process(
        stamp(1),
        ProcessReport::Exited(ExitCause::Exited { code: 0 }),
    ));
    let screen =
        AgentState::launched(HostTime(0)).apply(Evidence::Screen(stamp(1), ScreenReport::Idle));
    assert_eq!(check(&starting), Err(Refusal::Starting));
    assert_eq!(check(&unknown), Err(Refusal::Unknown));
    assert_eq!(check(&exited), Err(Refusal::Unknown));
    assert_eq!(check(&stale), Err(Refusal::Stale));
    assert_eq!(check(&gap), Err(Refusal::Stale));
    assert_eq!(check(&screen), Err(Refusal::Inferred));
    let reasons = [
        Refusal::NeedsInput,
        Refusal::Stale,
        Refusal::Starting,
        Refusal::Unknown,
        Refusal::Inferred,
        Refusal::Busy,
        Refusal::Gone,
        Refusal::Changed,
        Refusal::Failed,
        Refusal::SecretPrompt,
        Refusal::SoftwareFlow,
        Refusal::Transferring,
        Refusal::Retargeted,
        Refusal::PromptMoved,
    ]
    .map(Refusal::reason);
    for (i, a) in reasons.iter().enumerate() {
        for b in &reasons[i + 1..] {
            assert_ne!(a, b);
        }
    }
}

#[test]
fn a_running_process_alone_is_no_reason_to_send() {
    let running = AgentState::launched(HostTime(0))
        .apply(Evidence::Process(stamp(1), ProcessReport::Running));
    assert_eq!(check(&running), Err(Refusal::Unknown));
}
